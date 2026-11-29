//! The remote screen: decoding the pictures of a session, and translating
//! what the user does in the window into input for the remote device.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::time::{Duration, Instant};

use eframe::egui::{self, ColorImage, Key, Modifiers, PointerButton, Pos2, Rect};
use tokio::sync::mpsc::UnboundedSender;
use tsremote_codec::H264Decoder;
use tsremote_ipc::VideoFrameMsg;
use tsremote_protocol::input::{InputEvent, MAX_TEXT_EVENT_BYTES, button};

/// What the window shows of the remote screen.
pub struct Screen {
    /// Session the pictures belong to.
    pub local_id: u64,
    /// The newest picture, until the window takes it for drawing.
    pub image: Option<ColorImage>,
    pub width: u32,
    pub height: u32,
    /// Pictures and bytes received so far.
    pub pictures: u64,
    pub bytes: u64,
    /// Last picture published for drawing, for detecting a stalled stream.
    pub last_frame_at: Instant,
    pub error: Option<String>,
}

pub type SharedScreen = Arc<Mutex<Option<Screen>>>;

pub fn lock_screen(screen: &SharedScreen) -> MutexGuard<'_, Option<Screen>> {
    screen
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Work for the decoding thread.
#[derive(Debug)]
pub enum Job {
    Picture(u64, VideoFrameMsg),
    /// A dependent picture was dropped: resume only from an independent one.
    Recover(u64),
    /// Nothing is viewed any more.
    Reset,
}

const MAX_PENDING_PICTURES: usize = 12;
const MAX_PENDING_SPAN_US: u64 = 120_000;
const BACKLOG_REPAINT_INTERVAL: Duration = Duration::from_millis(33);

fn should_present(backlog: bool, since_last: Option<Duration>) -> bool {
    !backlog || since_last.is_none_or(|elapsed| elapsed >= BACKLOG_REPAINT_INTERVAL)
}

#[derive(Default)]
struct DecodeQueue {
    jobs: VecDeque<Job>,
    waiting_for_keyframe: Option<u64>,
}

impl DecodeQueue {
    fn push(&mut self, job: Job) {
        let Job::Picture(local_id, frame) = job else {
            self.jobs.clear();
            self.waiting_for_keyframe = None;
            self.jobs.push_back(job);
            return;
        };
        if self.waiting_for_keyframe.is_some_and(|id| id != local_id) {
            self.jobs.clear();
            self.waiting_for_keyframe = None;
        }
        let stale = self
            .jobs
            .iter()
            .find_map(|job| match job {
                Job::Picture(id, old) if *id == local_id => {
                    Some(frame.timestamp_us.saturating_sub(old.timestamp_us) > MAX_PENDING_SPAN_US)
                }
                _ => None,
            })
            .unwrap_or(false);
        if self.jobs.len() >= MAX_PENDING_PICTURES || stale {
            // H.264 P-frames depend on earlier pictures. Dropping only an
            // old picture would corrupt the rest, so discard that chain and
            // explicitly ask the sender for an IDR.
            self.jobs.clear();
            self.jobs.push_back(Job::Recover(local_id));
            self.waiting_for_keyframe = Some(local_id);
        }
        if self.waiting_for_keyframe == Some(local_id) {
            if !frame.keyframe {
                return;
            }
            self.waiting_for_keyframe = None;
        }
        self.jobs.push_back(Job::Picture(local_id, frame));
    }
}

/// A bounded, non-blocking decoder inbox. Sending a picture never blocks the
/// async service reader, and a slow decoder cannot accumulate an old movie.
#[derive(Clone)]
pub struct DecoderSender {
    queue: Arc<Mutex<DecodeQueue>>,
    wake: mpsc::SyncSender<()>,
}

struct DecoderReceiver {
    queue: Arc<Mutex<DecodeQueue>>,
    wake: mpsc::Receiver<()>,
}

fn decoder_inbox() -> (DecoderSender, DecoderReceiver) {
    let queue = Arc::new(Mutex::new(DecodeQueue::default()));
    let (wake, receiver) = mpsc::sync_channel(1);
    (
        DecoderSender {
            queue: queue.clone(),
            wake,
        },
        DecoderReceiver {
            queue,
            wake: receiver,
        },
    )
}

impl DecoderSender {
    pub fn send(&self, job: Job) -> Result<(), mpsc::SendError<Job>> {
        let mut queue = self.queue.lock().unwrap_or_else(|p| p.into_inner());
        // Signal while holding the queue lock: a woken receiver cannot look
        // for the picture before it has been put in the queue. One pending
        // wake is enough, regardless of how many pictures arrive.
        if matches!(
            self.wake.try_send(()),
            Err(mpsc::TrySendError::Disconnected(()))
        ) {
            return Err(mpsc::SendError(job));
        }
        queue.push(job);
        Ok(())
    }
}

impl DecoderReceiver {
    fn recv(&self) -> Option<Job> {
        loop {
            if let Some(job) = self
                .queue
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .jobs
                .pop_front()
            {
                return Some(job);
            }
            self.wake.recv().ok()?;
        }
    }

    fn has_picture(&self) -> bool {
        self.queue
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .jobs
            .iter()
            .any(|job| matches!(job, Job::Picture(..)))
    }
}

/// What the decoding thread needs from the service connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeNote {
    /// The pictures of this session cannot be decoded until a key frame
    /// arrives.
    NeedKeyframe(u64),
}

/// Starts the decoding thread. It ends when the returned sender is dropped.
pub fn spawn_decoder(
    screen: SharedScreen,
    repaint: Arc<dyn Fn() + Send + Sync>,
    notes: UnboundedSender<DecodeNote>,
) -> DecoderSender {
    let (jobs, receiver) = decoder_inbox();
    std::thread::Builder::new()
        .name("tsremote-decode".into())
        .spawn(move || decode_loop(&receiver, &screen, &*repaint, &notes))
        .expect("cannot start the decoding thread");
    jobs
}

fn decode_loop(
    jobs: &DecoderReceiver,
    screen: &SharedScreen,
    repaint: &(dyn Fn() + Send + Sync),
    notes: &UnboundedSender<DecodeNote>,
) {
    // The decoder must stay on this thread.
    let mut decoder: Option<(u64, (u16, u16), H264Decoder)> = None;
    let mut waiting_for_keyframe = true;
    let mut requested_keyframe = false;
    let mut last_image: Option<Instant> = None;
    let mut rgba = Vec::new();
    while let Some(job) = jobs.recv() {
        let (local_id, frame) = match job {
            Job::Reset => {
                decoder = None;
                waiting_for_keyframe = true;
                requested_keyframe = false;
                last_image = None;
                *lock_screen(screen) = None;
                repaint();
                continue;
            }
            Job::Recover(local_id) => {
                // An IDR resets H.264 references itself. Recreating a Media
                // Foundation transform on every scheduling hiccup is expensive
                // and can cause another overflow before recovery completes.
                waiting_for_keyframe = true;
                requested_keyframe = true;
                let _ = notes.send(DecodeNote::NeedKeyframe(local_id));
                continue;
            }
            Job::Picture(local_id, frame) => (local_id, frame),
        };

        {
            let mut slot = lock_screen(screen);
            if slot.as_ref().is_none_or(|s| s.local_id != local_id) {
                *slot = Some(Screen {
                    local_id,
                    image: None,
                    width: 0,
                    height: 0,
                    pictures: 0,
                    bytes: 0,
                    last_frame_at: Instant::now(),
                    error: None,
                });
            }
        }
        let size = (frame.width, frame.height);
        let decoder_recreated = decoder
            .as_ref()
            .is_none_or(|(id, previous_size, _)| *id != local_id || *previous_size != size);
        if decoder_recreated {
            waiting_for_keyframe = true;
            match H264Decoder::new() {
                Ok(new) => decoder = Some((local_id, size, new)),
                Err(e) => {
                    if let Some(slot) = lock_screen(screen).as_mut() {
                        slot.error = Some(e.to_string());
                    }
                    repaint();
                    continue;
                }
            }
        }
        if waiting_for_keyframe && !frame.keyframe {
            if !requested_keyframe {
                let _ = notes.send(DecodeNote::NeedKeyframe(local_id));
                requested_keyframe = true;
            }
            continue;
        }
        let Some((_, _, active)) = decoder.as_mut() else {
            continue;
        };
        match active.decode(&frame.data, frame.timestamp_us) {
            Ok(decoded) => {
                waiting_for_keyframe = false;
                requested_keyframe = false;
                // Converting is the expensive part. When newer pictures are
                // already waiting, this one would be replaced at once.
                // Even under sustained load publish periodically: waiting
                // until the queue becomes empty can freeze the view forever.
                // Always publish the first decoded picture after creating a
                // decoder. A resolution change can leave newer pictures in
                // the inbox, but hiding this keyframe would leave the UI
                // reporting the previous size until another frame arrives.
                let show = decoder_recreated
                    || should_present(jobs.has_picture(), last_image.map(|at| at.elapsed()));
                let image = match decoded.last() {
                    Some(picture) if show => {
                        let width = u32::from(frame.width).min(picture.coded_width);
                        let height = u32::from(frame.height).min(picture.coded_height);
                        picture.to_rgba(width, height, &mut rgba);
                        // Every pixel is opaque, so there is nothing to multiply.
                        Some(ColorImage::from_rgba_premultiplied(
                            [width as usize, height as usize],
                            &rgba,
                        ))
                    }
                    _ => None,
                };
                if let Some(slot) = lock_screen(screen).as_mut() {
                    slot.pictures += 1;
                    slot.bytes += frame.data.len() as u64;
                    slot.error = None;
                    if let Some(image) = image {
                        slot.width = image.size[0] as u32;
                        slot.height = image.size[1] as u32;
                        slot.image = Some(image);
                        let now = Instant::now();
                        slot.last_frame_at = now;
                        last_image = Some(now);
                    }
                }
                repaint();
            }
            Err(e) => {
                // Start again from the next key frame.
                decoder = None;
                waiting_for_keyframe = true;
                requested_keyframe = true;
                if let Some(slot) = lock_screen(screen).as_mut() {
                    slot.error = Some(e.to_string());
                }
                let _ = notes.send(DecodeNote::NeedKeyframe(local_id));
                repaint();
            }
        }
    }
}

/// Bit rate and frame rate measured over the last interval.
pub struct RateMeter {
    since: Instant,
    pictures: u64,
    bytes: u64,
    pub fps: f32,
    pub kbps: f32,
}

impl Default for RateMeter {
    fn default() -> Self {
        Self {
            since: Instant::now(),
            pictures: 0,
            bytes: 0,
            fps: 0.0,
            kbps: 0.0,
        }
    }
}

impl RateMeter {
    /// Feeds the running totals; the rates are refreshed once per second.
    pub fn update(&mut self, pictures: u64, bytes: u64) {
        let elapsed = self.since.elapsed().as_secs_f32();
        if pictures < self.pictures || bytes < self.bytes {
            // Another session.
            *self = Self::default();
            self.pictures = pictures;
            self.bytes = bytes;
        } else if elapsed >= 1.0 {
            self.fps = (pictures - self.pictures) as f32 / elapsed;
            self.kbps = (bytes - self.bytes) as f32 * 8.0 / 1000.0 / elapsed;
            self.since = Instant::now();
            self.pictures = pictures;
            self.bytes = bytes;
        }
    }
}

// ---------------------------------------------------------------------------
// Sound
// ---------------------------------------------------------------------------

/// Work for the thread that plays the sound of the remote device.
#[derive(Debug)]
pub enum SoundJob {
    /// One AAC frame.
    Frame(Vec<u8>),
    /// Nothing is listened to any more.
    Reset,
}

/// Sound that waits to be played is limited to this (samples per channel,
/// a quarter of a second): what arrives beyond it is dropped, so the sound
/// never falls behind the picture.
const MAX_QUEUED_SOUND: usize = tsremote_audio::SAMPLE_RATE as usize / 4;
/// Silence put in front of sound that starts on an empty queue, so that
/// frames arriving a little unevenly do not cause crackling.
const SOUND_CUSHION: usize = tsremote_audio::SAMPLE_RATE as usize / 25;
/// The output device is released after this long without sound.
const SOUND_IDLE: std::time::Duration = std::time::Duration::from_secs(5);
const SOUND_POLL: Duration = Duration::from_millis(10);

/// A separate player per viewer, with a bounded queue and synchronous stop
/// gate. Reset invalidates queued and in-flight frames before any remote RPC.
#[derive(Clone)]
pub struct SoundPlayback {
    frames: mpsc::SyncSender<(u64, Vec<u8>)>,
    epoch: Arc<AtomicU64>,
    enabled: Arc<AtomicBool>,
    #[cfg(test)]
    released: Arc<AtomicU64>,
}

impl SoundPlayback {
    #[cfg(test)]
    pub(crate) fn enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }
    pub fn set_enabled(&self, enabled: bool) {
        if enabled {
            self.enabled.store(true, Ordering::SeqCst);
        } else {
            self.reset();
        }
    }

    pub fn reset(&self) {
        if self.enabled.swap(false, Ordering::SeqCst) {
            self.epoch.fetch_add(1, Ordering::SeqCst);
        }
    }

    pub fn send(&self, job: SoundJob) -> Result<(), mpsc::SendError<SoundJob>> {
        match job {
            SoundJob::Reset => self.reset(),
            SoundJob::Frame(data) => {
                let epoch = self.epoch.load(Ordering::SeqCst);
                if self.enabled.load(Ordering::SeqCst) {
                    match self.frames.try_send((epoch, data)) {
                        Ok(()) | Err(mpsc::TrySendError::Full(_)) => {}
                        Err(mpsc::TrySendError::Disconnected((_, data))) => {
                            return Err(mpsc::SendError(SoundJob::Frame(data)));
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

/// Starts the thread that decodes and plays the remote sound. It ends when
/// the returned sender is dropped.
pub fn spawn_sound(volume: Arc<AtomicU32>) -> SoundPlayback {
    let (jobs, receiver) = mpsc::sync_channel(8);
    let epoch = Arc::new(AtomicU64::new(0));
    let enabled = Arc::new(AtomicBool::new(false));
    let released = Arc::new(AtomicU64::new(0));
    let (worker_epoch, worker_enabled, worker_released) =
        (epoch.clone(), enabled.clone(), released.clone());
    std::thread::Builder::new()
        .name("tsremote-sound".into())
        .spawn(move || {
            sound_loop(
                &receiver,
                &volume,
                &worker_epoch,
                &worker_enabled,
                &worker_released,
            )
        })
        .expect("cannot start the sound thread");
    SoundPlayback {
        frames: jobs,
        epoch,
        enabled,
        #[cfg(test)]
        released,
    }
}

pub(crate) fn normalized_volume(volume: f32) -> f32 {
    if volume.is_finite() {
        volume.clamp(0.0, 1.0)
    } else {
        1.0
    }
}

fn apply_volume(pcm: &mut [i16], volume: f32) {
    let volume = normalized_volume(volume);
    if volume == 1.0 {
        return;
    }
    for sample in pcm {
        *sample = (f32::from(*sample) * volume).round() as i16;
    }
}

fn sound_loop(
    jobs: &mpsc::Receiver<(u64, Vec<u8>)>,
    volume: &AtomicU32,
    epoch: &AtomicU64,
    enabled: &AtomicBool,
    released: &AtomicU64,
) {
    use tsremote_audio::{CHANNELS, Player};
    use tsremote_codec::aac::AacDecoder;

    // Decoder and player must stay on this thread.
    let mut decoder: Option<AacDecoder> = None;
    let mut player: Option<Player> = None;
    // When opening the output device failed, for not trying on every frame.
    let mut failed_at: Option<Instant> = None;
    let mut playing_epoch = epoch.load(Ordering::SeqCst);
    let mut last_frame = Instant::now();
    loop {
        let current_epoch = epoch.load(Ordering::SeqCst);
        if current_epoch != playing_epoch
            || !enabled.load(Ordering::SeqCst)
            || last_frame.elapsed() > SOUND_IDLE
        {
            decoder = None;
            player = None;
            failed_at = None;
            playing_epoch = current_epoch;
            released.store(current_epoch, Ordering::SeqCst);
        }
        let data = match jobs.recv_timeout(SOUND_POLL) {
            Ok((frame_epoch, data))
                if frame_epoch == playing_epoch && enabled.load(Ordering::SeqCst) =>
            {
                data
            }
            Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                drop(decoder);
                drop(player);
                released.store(epoch.load(Ordering::SeqCst), Ordering::SeqCst);
                return;
            }
        };
        last_frame = Instant::now();
        if decoder.is_none() {
            decoder = AacDecoder::new().ok();
        }
        let Some(active) = decoder.as_mut() else {
            continue;
        };
        let mut pcm = match active.decode(&data) {
            Ok(pcm) => pcm,
            Err(_) => {
                // Start again with the next frame.
                decoder = None;
                continue;
            }
        };
        if pcm.is_empty() {
            continue;
        }
        if epoch.load(Ordering::SeqCst) != playing_epoch || !enabled.load(Ordering::SeqCst) {
            continue;
        }
        apply_volume(&mut pcm, f32::from_bits(volume.load(Ordering::Relaxed)));
        if player.is_none() && failed_at.is_none_or(|at| at.elapsed() > SOUND_IDLE) {
            player = Player::new().ok();
            failed_at = player.is_none().then(Instant::now);
        }
        let Some(output) = player.as_mut() else {
            continue;
        };
        if epoch.load(Ordering::SeqCst) != playing_epoch || !enabled.load(Ordering::SeqCst) {
            continue;
        }
        let queued = output.queued();
        if queued > MAX_QUEUED_SOUND {
            continue;
        }
        if queued == 0 {
            let _ = output.write(&vec![0i16; SOUND_CUSHION * CHANNELS]);
        }
        if output.write(&pcm).is_err() {
            // The device went away (unplugged, changed): open it again.
            player = None;
        }
    }
}

// ---------------------------------------------------------------------------
// Keyboard and mouse
// ---------------------------------------------------------------------------

const VK_LSHIFT: u16 = 0xA0;
const VK_RSHIFT: u16 = 0xA1;
const VK_LCONTROL: u16 = 0xA2;
const VK_RCONTROL: u16 = 0xA3;
const VK_LMENU: u16 = 0xA4;
const VK_RMENU: u16 = 0xA5;
pub const VK_LWIN: u16 = 0x5B;
pub const VK_TAB: u16 = 0x09;
pub const VK_ESCAPE: u16 = 0x1B;
pub const VK_F4: u16 = 0x73;
pub const VK_SNAPSHOT: u16 = 0x2C;
pub const VK_CONTROL_L: u16 = VK_LCONTROL;
pub const VK_SHIFT_L: u16 = VK_LSHIFT;
pub const VK_ALT_L: u16 = VK_LMENU;

/// Windows virtual-key code of a key, as far as there is one.
///
/// Characters that need Shift on a US keyboard map to the key that carries
/// them there; the Shift state is sent separately.
pub fn virtual_key(key: Key) -> Option<u16> {
    use Key::*;
    let vk = match key {
        ArrowDown => 0x28,
        ArrowLeft => 0x25,
        ArrowRight => 0x27,
        ArrowUp => 0x26,
        Escape => 0x1B,
        Tab => 0x09,
        Backspace => 0x08,
        Enter => 0x0D,
        Space => 0x20,
        Insert => 0x2D,
        Delete => 0x2E,
        Home => 0x24,
        End => 0x23,
        PageUp => 0x21,
        PageDown => 0x22,
        Semicolon | Colon => 0xBA,
        Equals | Plus => 0xBB,
        Comma => 0xBC,
        Minus => 0xBD,
        Period => 0xBE,
        Slash | Questionmark => 0xBF,
        Backtick => 0xC0,
        OpenBracket | OpenCurlyBracket => 0xDB,
        Backslash | Pipe => 0xDC,
        CloseBracket | CloseCurlyBracket => 0xDD,
        Quote => 0xDE,
        IntlBackslash => 0xE2,
        Exclamationmark => 0x31,
        Num0 => 0x30,
        Num1 => 0x31,
        Num2 => 0x32,
        Num3 => 0x33,
        Num4 => 0x34,
        Num5 => 0x35,
        Num6 => 0x36,
        Num7 => 0x37,
        Num8 => 0x38,
        Num9 => 0x39,
        A => 0x41,
        B => 0x42,
        C => 0x43,
        D => 0x44,
        E => 0x45,
        F => 0x46,
        G => 0x47,
        H => 0x48,
        I => 0x49,
        J => 0x4A,
        K => 0x4B,
        L => 0x4C,
        M => 0x4D,
        N => 0x4E,
        O => 0x4F,
        P => 0x50,
        Q => 0x51,
        R => 0x52,
        S => 0x53,
        T => 0x54,
        U => 0x55,
        V => 0x56,
        W => 0x57,
        X => 0x58,
        Y => 0x59,
        Z => 0x5A,
        F1 => 0x70,
        F2 => 0x71,
        F3 => 0x72,
        F4 => 0x73,
        F5 => 0x74,
        F6 => 0x75,
        F7 => 0x76,
        F8 => 0x77,
        F9 => 0x78,
        F10 => 0x79,
        F11 => 0x7A,
        F12 => 0x7B,
        F13 => 0x7C,
        F14 => 0x7D,
        F15 => 0x7E,
        F16 => 0x7F,
        F17 => 0x80,
        F18 => 0x81,
        F19 => 0x82,
        F20 => 0x83,
        F21 => 0x84,
        F22 => 0x85,
        F23 => 0x86,
        F24 => 0x87,
        ShiftLeft => VK_LSHIFT,
        ShiftRight => VK_RSHIFT,
        ControlLeft => VK_LCONTROL,
        ControlRight => VK_RCONTROL,
        AltLeft => VK_LMENU,
        AltRight => VK_RMENU,
        SuperLeft => 0x5B,
        SuperRight => 0x5C,
        Menu => 0x5D,
        CapsLock => 0x14,
        NumLock => 0x90,
        ScrollLock => 0x91,
        PrintScreen => 0x2C,
        Pause => 0x13,
        BrowserBack => 0xA6,
        BrowserForward => 0xA7,
        BrowserRefresh => 0xA8,
        BrowserStop => 0xA9,
        BrowserSearch => 0xAA,
        BrowserFavorites => 0xAB,
        BrowserHome => 0xAC,
        AudioVolumeMute => 0xAD,
        AudioVolumeDown => 0xAE,
        AudioVolumeUp => 0xAF,
        MediaTrackNext => 0xB0,
        MediaTrackPrevious => 0xB1,
        MediaStop => 0xB2,
        MediaPlayPause => 0xB3,
        _ => return None,
    };
    Some(vk)
}

fn is_modifier(vk: u16) -> bool {
    (VK_LSHIFT..=VK_RMENU).contains(&vk)
}

fn ascii_key(character: char) -> Option<u16> {
    Some(match character {
        'a'..='z' | 'A'..='Z' => character.to_ascii_uppercase() as u16,
        '0'..='9' => character as u16,
        ' ' => 0x20,
        '!' => 0x31,
        '@' => 0x32,
        '#' => 0x33,
        '$' => 0x34,
        '%' => 0x35,
        '^' => 0x36,
        '&' => 0x37,
        '*' => 0x38,
        '(' => 0x39,
        ')' => 0x30,
        ';' | ':' => 0xba,
        '=' | '+' => 0xbb,
        ',' | '<' => 0xbc,
        '-' | '_' => 0xbd,
        '.' | '>' => 0xbe,
        '/' | '?' => 0xbf,
        '`' | '~' => 0xc0,
        '[' | '{' => 0xdb,
        '\\' | '|' => 0xdc,
        ']' | '}' => 0xdd,
        '\'' | '"' => 0xde,
        _ => return None,
    })
}

/// The local pointer that looks like the pointer of the remote device.
pub fn cursor_icon(kind: u8) -> egui::CursorIcon {
    use egui::CursorIcon;
    use tsremote_protocol::input::cursor;
    match kind {
        cursor::TEXT => CursorIcon::Text,
        cursor::HAND => CursorIcon::PointingHand,
        cursor::SIZE_WE => CursorIcon::ResizeHorizontal,
        cursor::SIZE_NS => CursorIcon::ResizeVertical,
        cursor::SIZE_NWSE => CursorIcon::ResizeNwSe,
        cursor::SIZE_NESW => CursorIcon::ResizeNeSw,
        cursor::MOVE => CursorIcon::Move,
        cursor::WAIT => CursorIcon::Wait,
        cursor::PROGRESS => CursorIcon::Progress,
        cursor::CROSS => CursorIcon::Crosshair,
        cursor::NOT_ALLOWED => CursorIcon::NotAllowed,
        cursor::HELP => CursorIcon::Help,
        // Hidden there (a video, a game): still shown here, or the user
        // would not know where the pointer is. Unknown shapes: the arrow.
        _ => CursorIcon::Default,
    }
}

/// Events that press and release a key combination, e.g. Alt+Tab.
pub fn chord(keys: &[u16]) -> Vec<InputEvent> {
    keys.iter()
        .map(|&vk| InputEvent::Key { vk, down: true })
        .chain(
            keys.iter()
                .rev()
                .map(|&vk| InputEvent::Key { vk, down: false }),
        )
        .collect()
}

/// Translates the window's events into input for the remote device and
/// remembers what is held down there, so that nothing stays pressed when the
/// window loses the keyboard.
#[derive(Default)]
pub struct InputMapper {
    keys: Vec<u16>,
    buttons: Vec<u8>,
    pointer: Option<Pos2>,
}

impl InputMapper {
    fn press(&mut self, vk: u16, out: &mut Vec<InputEvent>) {
        if !self.keys.contains(&vk) {
            self.keys.push(vk);
        }
        // Repeated presses are how Windows repeats a held key.
        out.push(InputEvent::Key { vk, down: true });
    }

    fn release(&mut self, vk: u16, out: &mut Vec<InputEvent>) {
        if let Some(index) = self.keys.iter().position(|k| *k == vk) {
            self.keys.remove(index);
            out.push(InputEvent::Key { vk, down: false });
        }
    }

    /// Makes the remote Ctrl, Shift and Alt state match the local one. The
    /// keys themselves normally arrive as events of their own; this covers
    /// keys pressed before the window had the keyboard.
    fn sync_modifiers(&mut self, modifiers: Modifiers, out: &mut Vec<InputEvent>) {
        for (wanted, left, right) in [
            (modifiers.ctrl, VK_LCONTROL, VK_RCONTROL),
            (modifiers.shift, VK_LSHIFT, VK_RSHIFT),
            (modifiers.alt, VK_LMENU, VK_RMENU),
        ] {
            let held = self.keys.contains(&left) || self.keys.contains(&right);
            if wanted && !held {
                self.press(left, out);
            } else if !wanted && held {
                self.release(left, out);
                self.release(right, out);
            }
        }
    }

    fn move_to(pos: Pos2, rect: Rect, out: &mut Vec<InputEvent>) {
        let scale = |value: f32, start: f32, size: f32| {
            (((value - start) / size.max(1.0)).clamp(0.0, 1.0) * 65535.0).round() as u16
        };
        let event = InputEvent::MouseMove {
            x: scale(pos.x, rect.left(), rect.width()),
            y: scale(pos.y, rect.top(), rect.height()),
        };
        // Only the latest position matters.
        match out.last_mut() {
            Some(last @ InputEvent::MouseMove { .. }) => *last = event,
            _ => out.push(event),
        }
    }

    /// Translates the events of one frame. `rect` is where the remote
    /// picture is drawn.
    pub fn translate(&mut self, events: &[egui::Event], rect: Rect) -> Vec<InputEvent> {
        self.translate_with_native_keyboard(events, rect, false)
    }

    /// Keeps injected/software keyboard input working while physical keys
    /// are captured by the native hook. Its modifier stream is authoritative:
    /// window snapshots can still contain stale Ctrl/Shift/Alt values from
    /// before capture, and must never synthesize additional remote modifiers.
    pub fn translate_with_native_keyboard(
        &mut self,
        events: &[egui::Event],
        rect: Rect,
        native_keyboard: bool,
    ) -> Vec<InputEvent> {
        let mut out = Vec::new();
        let mut text_keys = VecDeque::new();
        for event in events {
            match event {
                egui::Event::PointerMoved(pos) => {
                    self.pointer = Some(*pos);
                    // A drag that leaves the picture continues along its edge.
                    if rect.contains(*pos) || !self.buttons.is_empty() {
                        Self::move_to(*pos, rect, &mut out);
                    }
                }
                egui::Event::PointerGone => self.pointer = None,
                egui::Event::PointerButton {
                    pos,
                    button: which,
                    pressed,
                    modifiers,
                } => {
                    let which = match which {
                        PointerButton::Primary => button::LEFT,
                        PointerButton::Secondary => button::RIGHT,
                        PointerButton::Middle => button::MIDDLE,
                        _ => continue,
                    };
                    if *pressed {
                        if !rect.contains(*pos) {
                            continue;
                        }
                        if !native_keyboard {
                            self.sync_modifiers(*modifiers, &mut out);
                        }
                        Self::move_to(*pos, rect, &mut out);
                        if !self.buttons.contains(&which) {
                            self.buttons.push(which);
                        }
                        out.push(InputEvent::MouseButton {
                            button: which,
                            down: true,
                        });
                    } else if let Some(index) = self.buttons.iter().position(|b| *b == which) {
                        self.buttons.remove(index);
                        Self::move_to(*pos, rect, &mut out);
                        out.push(InputEvent::MouseButton {
                            button: which,
                            down: false,
                        });
                    }
                }
                egui::Event::MouseWheel { unit, delta, .. } => {
                    if !self.pointer.is_some_and(|pos| rect.contains(pos)) {
                        continue;
                    }
                    // 120 units are one notch of the wheel.
                    let per_unit = match unit {
                        egui::MouseWheelUnit::Line => 120.0,
                        egui::MouseWheelUnit::Point => 120.0 / 40.0,
                        egui::MouseWheelUnit::Page => 120.0 * 5.0,
                    };
                    let units = |value: f32| (value * per_unit).clamp(-3000.0, 3000.0) as i16;
                    // The window reports "content moves right" as positive.
                    let (dx, dy) = (units(-delta.x), units(delta.y));
                    if dx != 0 || dy != 0 {
                        out.push(InputEvent::MouseWheel { dx, dy });
                    }
                }
                egui::Event::Key {
                    key,
                    pressed,
                    modifiers,
                    ..
                } => {
                    let Some(vk) = virtual_key(*key) else {
                        continue;
                    };
                    if *pressed {
                        if !native_keyboard && !is_modifier(vk) {
                            self.sync_modifiers(*modifiers, &mut out);
                        }
                        self.press(vk, &mut out);
                        if matches!(vk, 0x20 | 0x30..=0x39 | 0x41..=0x5a | 0xba..=0xc0 | 0xdb..=0xde | 0xe2)
                            && !modifiers.ctrl
                            && !modifiers.alt
                            && !modifiers.mac_cmd
                        {
                            text_keys.push_back(vk);
                        }
                    } else {
                        self.release(vk, &mut out);
                    }
                }
                // The window turns Ctrl+C, Ctrl+X and Ctrl+V into these and
                // swallows the key press (the release still arrives).
                egui::Event::Copy => self.shortcut(0x43, &mut out),
                egui::Event::Cut => self.shortcut(0x58, &mut out),
                egui::Event::Paste(_) | egui::Event::PasteImage(_) => {
                    self.shortcut(0x56, &mut out);
                }
                egui::Event::ModifiersChanged(modifiers) => {
                    if !native_keyboard {
                        self.sync_modifiers(*modifiers, &mut out);
                    }
                }
                egui::Event::Text(text) => {
                    let mut remaining = String::new();
                    for character in text.chars() {
                        if ascii_key(character).is_some_and(|vk| text_keys.front() == Some(&vk)) {
                            // A normal key and its text message represent
                            // the same character. Text-only sources (IME,
                            // virtual keyboards, Unicode injection) have no
                            // such key and must still be forwarded.
                            text_keys.pop_front();
                        } else {
                            text_keys.clear();
                            remaining.push(character);
                        }
                    }
                    Self::text(&remaining, &mut out);
                }
                egui::Event::Ime(egui::ImeEvent::Commit(text)) => Self::text(text, &mut out),
                egui::Event::WindowFocused(false) => out.extend(self.release_all()),
                _ => {}
            }
        }
        out
    }

    fn shortcut(&mut self, vk: u16, out: &mut Vec<InputEvent>) {
        if !self.keys.contains(&VK_LCONTROL) && !self.keys.contains(&VK_RCONTROL) {
            self.press(VK_LCONTROL, out);
        }
        if !self.keys.contains(&vk) {
            self.press(vk, out);
        }
    }

    fn text(text: &str, out: &mut Vec<InputEvent>) {
        let mut chunk = String::new();
        for c in text.chars().filter(|c| !c.is_control()) {
            if chunk.len() + c.len_utf8() > MAX_TEXT_EVENT_BYTES {
                out.push(InputEvent::Text {
                    text: std::mem::take(&mut chunk),
                });
            }
            chunk.push(c);
        }
        if !chunk.is_empty() {
            out.push(InputEvent::Text { text: chunk });
        }
    }

    /// Whether anything is held down on the remote device.
    pub fn holds_anything(&self) -> bool {
        !self.keys.is_empty() || !self.buttons.is_empty()
    }

    /// Releases everything that is held down on the remote device.
    pub fn release_all(&mut self) -> Vec<InputEvent> {
        let mut out: Vec<InputEvent> = self
            .buttons
            .drain(..)
            .map(|button| InputEvent::MouseButton {
                button,
                down: false,
            })
            .collect();
        out.extend(
            self.keys
                .drain(..)
                .rev()
                .map(|vk| InputEvent::Key { vk, down: false }),
        );
        out
    }
}

#[cfg(test)]
mod tests {
    use eframe::egui::{pos2, vec2};

    use super::*;

    #[test]
    fn playback_reset_closes_the_gate_and_releases_output_without_draining_the_backlog() {
        let sound = spawn_sound(Arc::new(AtomicU32::new(0.0_f32.to_bits())));
        sound.set_enabled(true);
        for _ in 0..10_000 {
            let _ = sound.send(SoundJob::Frame(vec![0; 64]));
        }
        sound.reset();
        assert!(!sound.enabled());
        let expected = sound.epoch.load(Ordering::SeqCst);
        // A late packet cannot reopen playback after an explicit exit.
        sound.send(SoundJob::Frame(vec![1; 64])).unwrap();
        assert!(!sound.enabled());
        let started = Instant::now();
        while sound.released.load(Ordering::SeqCst) < expected {
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "the output device was not released after reset"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn playback_volume_scales_pcm_without_changing_sign_or_clipping() {
        let source = [i16::MIN, -1000, 0, 1000, i16::MAX];
        let mut samples = source;
        apply_volume(&mut samples, 0.5);
        assert_eq!(samples, [-16384, -500, 0, 500, 16384]);
        apply_volume(&mut samples, 0.0);
        assert_eq!(samples, [0; 5]);
        samples = source;
        apply_volume(&mut samples, 2.0);
        assert_eq!(samples, source);
        apply_volume(&mut samples, f32::NAN);
        assert_eq!(samples, source);
    }

    fn queued_picture(timestamp_us: u64, keyframe: bool) -> Job {
        Job::Picture(
            7,
            VideoFrameMsg {
                width: 128,
                height: 96,
                timestamp_us,
                keyframe,
                data: vec![0; 16],
            },
        )
    }

    #[test]
    fn a_slow_decoder_drops_a_whole_chain_and_requests_an_independent_picture() {
        let (sender, receiver) = decoder_inbox();
        for timestamp in 0..10_000 {
            sender.send(queued_picture(timestamp, false)).unwrap();
        }
        {
            let queue = sender.queue.lock().unwrap();
            assert_eq!(queue.jobs.len(), 1, "the backlog must remain bounded");
            assert_eq!(queue.waiting_for_keyframe, Some(7));
        }
        assert!(matches!(receiver.recv(), Some(Job::Recover(7))));
        sender.send(queued_picture(10_000, true)).unwrap();
        sender.send(queued_picture(10_001, false)).unwrap();
        assert!(matches!(
            receiver.recv(),
            Some(Job::Picture(
                7,
                VideoFrameMsg {
                    keyframe: true,
                    timestamp_us: 10_000,
                    ..
                }
            ))
        ));
        assert!(matches!(
            receiver.recv(),
            Some(Job::Picture(
                7,
                VideoFrameMsg {
                    keyframe: false,
                    timestamp_us: 10_001,
                    ..
                }
            ))
        ));
        drop(receiver);
        assert!(sender.send(Job::Reset).is_err());
    }

    #[test]
    fn refreshing_discards_pictures_waiting_for_the_old_decoder() {
        let (sender, receiver) = decoder_inbox();
        sender.send(queued_picture(1, true)).unwrap();
        sender.send(queued_picture(2, false)).unwrap();
        sender.send(Job::Reset).unwrap();
        sender.send(queued_picture(3, true)).unwrap();
        assert!(matches!(receiver.recv(), Some(Job::Reset)));
        assert!(matches!(
            receiver.recv(),
            Some(Job::Picture(
                7,
                VideoFrameMsg {
                    timestamp_us: 3,
                    ..
                }
            ))
        ));
        drop(sender);
        assert!(receiver.recv().is_none());
    }

    #[test]
    fn decoder_catches_up_after_a_scheduling_pause_even_below_the_frame_limit() {
        let (sender, receiver) = decoder_inbox();
        sender.send(queued_picture(0, true)).unwrap();
        sender.send(queued_picture(120_001, false)).unwrap();
        assert!(matches!(receiver.recv(), Some(Job::Recover(7))));
        sender.send(queued_picture(120_002, true)).unwrap();
        assert!(matches!(
            receiver.recv(),
            Some(Job::Picture(7, VideoFrameMsg { keyframe: true, .. }))
        ));
    }

    #[test]
    fn a_continuous_backlog_still_presents_pictures() {
        assert!(should_present(true, None));
        assert!(!should_present(true, Some(Duration::from_millis(16))));
        assert!(should_present(true, Some(Duration::from_millis(33))));
        assert!(should_present(false, Some(Duration::ZERO)));
    }

    #[test]
    fn decoding_recovers_in_place_after_a_dropped_prediction_chain() {
        use tsremote_codec::{CodecError, EncoderConfig, H264Encoder};

        let (width, height) = (128u32, 96u32);
        let mut encoder = match H264Encoder::new(EncoderConfig {
            width,
            height,
            fps: 30,
            bitrate: 1_000_000,
        }) {
            Ok(encoder) => encoder,
            Err(CodecError::Unavailable(reason))
                if std::env::var_os("TSREMOTE_REQUIRE_CODEC").is_none() =>
            {
                eprintln!("skipped: {reason}");
                return;
            }
            Err(error) => panic!("the H.264 codec is required: {error}"),
        };
        let screen = SharedScreen::default();
        let (notes, mut received) = tokio::sync::mpsc::unbounded_channel();
        let sender = spawn_decoder(screen.clone(), Arc::new(|| {}), notes);
        let mut nv12 = vec![128; (width * height * 3 / 2) as usize];
        let send = |frames: Vec<tsremote_codec::EncodedFrame>| {
            for frame in frames {
                sender
                    .send(Job::Picture(
                        7,
                        VideoFrameMsg {
                            width: width as u16,
                            height: height as u16,
                            timestamp_us: frame.timestamp_us,
                            keyframe: frame.keyframe,
                            data: frame.data,
                        },
                    ))
                    .unwrap();
            }
        };
        let wait_for = |wanted| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let state = lock_screen(&screen);
                if state
                    .as_ref()
                    .is_some_and(|state| state.pictures >= wanted && state.image.is_some())
                {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "decoder did not reach {wanted} pictures with an image; state={:?}",
                    state.as_ref().map(|state| (
                        state.pictures,
                        state.image.is_some(),
                        state.error.as_deref()
                    ))
                );
                drop(state);
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        nv12[..(width * height) as usize].fill(60);
        // The capture worker sends two warmup pictures after every IDR. MF
        // may accept the IDR before publishing its first decoded picture, so
        // waiting after only that packet does not model the real stream.
        let mut initial = Vec::new();
        for step in 0..3 {
            initial.extend(encoder.encode(&nv12, step * 33_333, step == 0).unwrap());
        }
        assert!(initial.first().is_some_and(|frame| frame.keyframe));
        let initial_pictures = initial.len() as u64;
        send(initial);
        wait_for(initial_pictures);
        // Advance the encoder without delivering those dependent pictures.
        for step in 3..8 {
            let _ = encoder.encode(&nv12, step * 33_333, false).unwrap();
        }
        sender.send(Job::Recover(7)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while received.try_recv().is_err() {
            assert!(Instant::now() < deadline, "no recovery IDR request");
            std::thread::sleep(Duration::from_millis(5));
        }
        // A P-frame from the old chain must be ignored. A same-size IDR then
        // reuses the decoder and replaces the old dark picture with white.
        let dependent = encoder.encode(&nv12, 8 * 33_333, false).unwrap();
        assert!(!dependent.is_empty());
        assert!(dependent.iter().all(|frame| !frame.keyframe));
        send(dependent);
        nv12[..(width * height) as usize].fill(235);
        let mut recovery = Vec::new();
        for step in 9..12 {
            recovery.extend(encoder.encode(&nv12, step * 33_333, step == 9).unwrap());
        }
        assert!(
            recovery.first().is_some_and(|frame| frame.keyframe),
            "{} did not emit the requested recovery IDR: {:?}",
            encoder.implementation(),
            recovery
                .iter()
                .map(|frame| (frame.timestamp_us, frame.keyframe, frame.data.len()))
                .collect::<Vec<_>>()
        );
        let recovered_pictures = recovery.len() as u64;
        send(recovery);
        wait_for(initial_pictures + recovered_pictures);
        let state = lock_screen(&screen);
        let state = state.as_ref().unwrap();
        assert_eq!(
            state.pictures,
            initial_pictures + recovered_pictures,
            "dependent frame crossed the recovery barrier"
        );
        let image = state.image.as_ref().unwrap();
        assert!(
            image
                .pixels
                .iter()
                .all(|pixel| pixel.r() >= 245 && pixel.g() >= 245 && pixel.b() >= 245)
        );
        assert!(state.error.is_none());
    }

    #[test]
    fn decoding_recovers_from_a_missing_keyframe_and_a_resolution_change() {
        use tsremote_codec::{CodecError, EncoderConfig, H264Encoder};

        let make_encoder = |width, height| {
            H264Encoder::new(EncoderConfig {
                width,
                height,
                fps: 30,
                bitrate: 1_000_000,
            })
        };
        let mut encoder = match make_encoder(128, 96) {
            Ok(encoder) => encoder,
            Err(CodecError::Unavailable(reason))
                if std::env::var_os("TSREMOTE_REQUIRE_CODEC").is_none() =>
            {
                eprintln!("skipped: {reason}");
                return;
            }
            Err(error) => panic!("the H.264 codec is required: {error}"),
        };
        let screen = SharedScreen::default();
        let (notes, mut received) = tokio::sync::mpsc::unbounded_channel();
        let sender = spawn_decoder(screen.clone(), Arc::new(|| {}), notes);
        sender.send(queued_picture(0, false)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(note) = received.try_recv() {
                assert_eq!(note, DecodeNote::NeedKeyframe(7));
                break;
            }
            assert!(Instant::now() < deadline, "no keyframe recovery request");
            std::thread::sleep(Duration::from_millis(5));
        }

        for (index, (width, height)) in [(128u32, 96u32), (256, 144), (128, 96)]
            .into_iter()
            .enumerate()
        {
            if encoder.config().width != width {
                encoder = make_encoder(width, height).unwrap();
            }
            let mut nv12 = vec![128; (width * height * 3 / 2) as usize];
            nv12[..(width * height) as usize].fill(100);
            // Mirror capture's IDR plus two warmup pictures here too: an MF
            // transform can need another input before its first output.
            let mut encoded = Vec::new();
            for step in 0..3 {
                encoded.extend(
                    encoder
                        .encode(&nv12, (index as u64 * 3 + step + 1) * 33_333, step == 0)
                        .unwrap(),
                );
            }
            assert!(encoded.iter().any(|frame| frame.keyframe));
            for frame in encoded {
                sender
                    .send(Job::Picture(
                        7,
                        VideoFrameMsg {
                            width: width as u16,
                            height: height as u16,
                            timestamp_us: frame.timestamp_us,
                            keyframe: frame.keyframe,
                            data: frame.data,
                        },
                    ))
                    .unwrap();
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let state = lock_screen(&screen);
                let shown = state
                    .as_ref()
                    .is_some_and(|s| s.width == width && s.height == height && s.image.is_some());
                if shown {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "no {width}x{height} picture after resize; decoder state: {:?}",
                    state.as_ref().map(|s| (
                        s.width,
                        s.height,
                        s.pictures,
                        s.bytes,
                        s.error.as_deref()
                    ))
                );
                drop(state);
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    fn rect() -> Rect {
        Rect::from_min_size(pos2(100.0, 50.0), vec2(800.0, 450.0))
    }

    fn key(key: Key, pressed: bool, modifiers: Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers,
        }
    }

    #[test]
    fn every_event_the_mapper_produces_is_valid() {
        let mut mapper = InputMapper::default();
        let events = [
            egui::Event::PointerMoved(pos2(500.0, 275.0)),
            egui::Event::PointerButton {
                pos: pos2(500.0, 275.0),
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::SHIFT,
            },
            key(Key::A, true, Modifiers::SHIFT),
            egui::Event::Text("A".into()),
            egui::Event::Text("你好".into()),
            egui::Event::Copy,
        ];
        let out = mapper.translate(&events, rect());
        assert!(!out.is_empty());
        assert!(out.iter().all(InputEvent::is_valid), "{out:?}");
        assert!(mapper.release_all().iter().all(InputEvent::is_valid));
    }

    #[test]
    fn pointer_positions_are_relative_to_the_picture() {
        let mut mapper = InputMapper::default();
        let out = mapper.translate(&[egui::Event::PointerMoved(pos2(100.0, 50.0))], rect());
        assert_eq!(out, [InputEvent::MouseMove { x: 0, y: 0 }]);
        let out = mapper.translate(&[egui::Event::PointerMoved(pos2(500.0, 275.0))], rect());
        assert_eq!(out, [InputEvent::MouseMove { x: 32768, y: 32768 }]);
        // Outside the picture nothing is sent ...
        let out = mapper.translate(&[egui::Event::PointerMoved(pos2(10.0, 10.0))], rect());
        assert!(out.is_empty());
        // ... and a click there is not a click on the remote device.
        let click = egui::Event::PointerButton {
            pos: pos2(10.0, 10.0),
            button: PointerButton::Primary,
            pressed: true,
            modifiers: Modifiers::NONE,
        };
        assert!(mapper.translate(&[click], rect()).is_empty());
        assert!(!mapper.holds_anything());
    }

    #[test]
    fn only_the_latest_pointer_position_is_sent() {
        let mut mapper = InputMapper::default();
        let moves = [
            egui::Event::PointerMoved(pos2(200.0, 100.0)),
            egui::Event::PointerMoved(pos2(300.0, 100.0)),
            egui::Event::PointerMoved(pos2(900.0, 500.0)),
        ];
        let out = mapper.translate(&moves, rect());
        assert_eq!(out, [InputEvent::MouseMove { x: 65535, y: 65535 }]);
    }

    #[test]
    fn a_drag_continues_outside_the_picture_and_ends_there() {
        let mut mapper = InputMapper::default();
        let events = [
            egui::Event::PointerButton {
                pos: pos2(500.0, 275.0),
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
            egui::Event::PointerMoved(pos2(2000.0, 275.0)),
            egui::Event::PointerButton {
                pos: pos2(2000.0, 275.0),
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            },
        ];
        let out = mapper.translate(&events, rect());
        assert_eq!(
            out,
            [
                InputEvent::MouseMove { x: 32768, y: 32768 },
                InputEvent::MouseButton {
                    button: button::LEFT,
                    down: true
                },
                InputEvent::MouseMove { x: 65535, y: 32768 },
                InputEvent::MouseButton {
                    button: button::LEFT,
                    down: false
                },
            ]
        );
        assert!(!mapper.holds_anything());
    }

    #[test]
    fn keys_carry_their_modifiers() {
        let mut mapper = InputMapper::default();
        // Shift was pressed before the window had the keyboard: the key event
        // says so, and the remote device is told first.
        let out = mapper.translate(&[key(Key::A, true, Modifiers::SHIFT)], rect());
        assert_eq!(
            out,
            [
                InputEvent::Key {
                    vk: VK_LSHIFT,
                    down: true
                },
                InputEvent::Key {
                    vk: 0x41,
                    down: true
                },
            ]
        );
        let out = mapper.translate(
            &[
                key(Key::A, false, Modifiers::SHIFT),
                egui::Event::ModifiersChanged(Modifiers::NONE),
            ],
            rect(),
        );
        assert_eq!(
            out,
            [
                InputEvent::Key {
                    vk: 0x41,
                    down: false
                },
                InputEvent::Key {
                    vk: VK_LSHIFT,
                    down: false
                },
            ]
        );
        assert!(!mapper.holds_anything());
    }

    #[test]
    fn modifier_keys_are_not_pressed_twice() {
        let mut mapper = InputMapper::default();
        let events = [
            key(Key::ControlLeft, true, Modifiers::NONE),
            egui::Event::ModifiersChanged(Modifiers::CTRL),
            key(Key::S, true, Modifiers::CTRL),
        ];
        let out = mapper.translate(&events, rect());
        assert_eq!(
            out,
            [
                InputEvent::Key {
                    vk: VK_LCONTROL,
                    down: true
                },
                InputEvent::Key {
                    vk: 0x53,
                    down: true
                },
            ]
        );
    }

    #[test]
    fn clipboard_shortcuts_reach_the_remote_device_as_keys() {
        let mut mapper = InputMapper::default();
        let out = mapper.translate(
            &[
                key(Key::ControlLeft, true, Modifiers::NONE),
                egui::Event::Copy,
                key(Key::C, false, Modifiers::CTRL),
            ],
            rect(),
        );
        assert_eq!(
            out,
            [
                InputEvent::Key {
                    vk: VK_LCONTROL,
                    down: true
                },
                InputEvent::Key {
                    vk: 0x43,
                    down: true
                },
                InputEvent::Key {
                    vk: 0x43,
                    down: false
                },
            ]
        );

        let mut repeated = InputMapper::default();
        let out = repeated.translate(
            &[
                key(Key::ControlLeft, true, Modifiers::NONE),
                key(Key::V, true, Modifiers::CTRL),
                egui::Event::Paste("copied".into()),
            ],
            rect(),
        );
        assert_eq!(
            out,
            [
                InputEvent::Key {
                    vk: VK_LCONTROL,
                    down: true
                },
                InputEvent::Key {
                    vk: 0x56,
                    down: true
                },
            ]
        );
    }

    #[test]
    fn text_only_input_is_forwarded_and_normal_keys_are_not_typed_twice() {
        let mut mapper = InputMapper::default();
        assert_eq!(
            mapper.translate(&[egui::Event::Text("a".into())], rect()),
            [InputEvent::Text { text: "a".into() }]
        );
        let out = mapper.translate(
            &[
                key(Key::A, true, Modifiers::NONE),
                egui::Event::Text("a".into()),
                key(Key::A, false, Modifiers::NONE),
            ],
            rect(),
        );
        assert_eq!(
            out,
            [
                InputEvent::Key {
                    vk: 0x41,
                    down: true
                },
                InputEvent::Key {
                    vk: 0x41,
                    down: false
                },
            ]
        );
        let out = mapper.translate(
            &[
                key(Key::A, true, Modifiers::NONE),
                egui::Event::Text("abc".into()),
                key(Key::A, false, Modifiers::NONE),
            ],
            rect(),
        );
        assert_eq!(
            out,
            [
                InputEvent::Key {
                    vk: 0x41,
                    down: true
                },
                InputEvent::Text { text: "bc".into() },
                InputEvent::Key {
                    vk: 0x41,
                    down: false
                },
            ]
        );
        let out = mapper.translate(&[egui::Event::Text("é".into())], rect());
        assert_eq!(out, [InputEvent::Text { text: "é".into() }]);
        // Long text is split into events of the permitted size.
        let long = "字".repeat(200);
        let out = mapper.translate(&[egui::Event::Text(long)], rect());
        assert!(out.len() > 1);
        assert!(out.iter().all(InputEvent::is_valid));
    }

    #[test]
    fn native_capture_keeps_unicode_and_software_keyboard_input_without_stale_modifiers() {
        let mut mapper = InputMapper::default();
        let events = [
            // A stale window snapshot must not create another remote Shift.
            egui::Event::ModifiersChanged(Modifiers::SHIFT),
            key(Key::A, true, Modifiers::SHIFT),
            egui::Event::Text("A".into()),
            key(Key::A, false, Modifiers::SHIFT),
            // Unicode injection and software keyboard commits remain usable.
            egui::Event::Text("中文".into()),
            egui::Event::Ime(egui::ImeEvent::Commit("输入".into())),
        ];
        assert_eq!(
            mapper.translate_with_native_keyboard(&events, rect(), true),
            [
                InputEvent::Key {
                    vk: 0x41,
                    down: true
                },
                InputEvent::Key {
                    vk: 0x41,
                    down: false
                },
                InputEvent::Text {
                    text: "中文".into()
                },
                InputEvent::Text {
                    text: "输入".into()
                },
            ]
        );
        assert!(!mapper.holds_anything());
        assert!(mapper.release_all().is_empty());
    }

    #[test]
    fn native_capture_pointer_click_does_not_duplicate_hook_modifier_ownership() {
        let mut mapper = InputMapper::default();
        let event = egui::Event::PointerButton {
            pos: rect().center(),
            button: PointerButton::Primary,
            pressed: true,
            modifiers: Modifiers::CTRL | Modifiers::SHIFT,
        };
        let out = mapper.translate_with_native_keyboard(&[event], rect(), true);
        assert_eq!(
            out,
            [
                InputEvent::MouseMove { x: 32768, y: 32768 },
                InputEvent::MouseButton {
                    button: button::LEFT,
                    down: true
                },
            ]
        );
        assert_eq!(
            mapper.release_all(),
            [InputEvent::MouseButton {
                button: button::LEFT,
                down: false
            }]
        );
    }

    #[test]
    fn nothing_stays_pressed_when_the_window_loses_the_keyboard() {
        let mut mapper = InputMapper::default();
        mapper.translate(
            &[
                key(Key::AltLeft, true, Modifiers::NONE),
                key(Key::Tab, true, Modifiers::ALT),
                egui::Event::PointerButton {
                    pos: pos2(500.0, 275.0),
                    button: PointerButton::Secondary,
                    pressed: true,
                    modifiers: Modifiers::ALT,
                },
            ],
            rect(),
        );
        assert!(mapper.holds_anything());
        let out = mapper.translate(&[egui::Event::WindowFocused(false)], rect());
        assert_eq!(
            out,
            [
                InputEvent::MouseButton {
                    button: button::RIGHT,
                    down: false
                },
                InputEvent::Key {
                    vk: VK_TAB,
                    down: false
                },
                InputEvent::Key {
                    vk: VK_LMENU,
                    down: false
                },
            ]
        );
        assert!(!mapper.holds_anything());
        // A release of a key that is not held is not sent.
        assert!(
            mapper
                .translate(&[key(Key::Tab, false, Modifiers::NONE)], rect())
                .is_empty()
        );
    }

    #[test]
    fn the_wheel_scrolls_only_over_the_picture() {
        let mut mapper = InputMapper::default();
        let wheel = egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: vec2(0.0, -2.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: Modifiers::NONE,
        };
        assert!(
            mapper
                .translate(std::slice::from_ref(&wheel), rect())
                .is_empty()
        );
        let out = mapper.translate(
            &[egui::Event::PointerMoved(pos2(500.0, 275.0)), wheel],
            rect(),
        );
        assert_eq!(out[1], InputEvent::MouseWheel { dx: 0, dy: -240 });
    }

    #[test]
    fn remote_pointer_shapes_have_a_local_pointer() {
        use tsremote_protocol::input::cursor;
        assert_eq!(cursor_icon(cursor::ARROW), egui::CursorIcon::Default);
        assert_eq!(cursor_icon(cursor::TEXT), egui::CursorIcon::Text);
        assert_eq!(cursor_icon(cursor::SIZE_NWSE), egui::CursorIcon::ResizeNwSe);
        // Never hidden and never a panic, whatever the remote device sends.
        for kind in 0..=255u8 {
            assert_ne!(cursor_icon(kind), egui::CursorIcon::None);
        }
    }

    #[test]
    fn key_combinations_release_in_reverse_order() {
        assert_eq!(
            chord(&[VK_ALT_L, VK_TAB]),
            [
                InputEvent::Key {
                    vk: VK_LMENU,
                    down: true
                },
                InputEvent::Key {
                    vk: VK_TAB,
                    down: true
                },
                InputEvent::Key {
                    vk: VK_TAB,
                    down: false
                },
                InputEvent::Key {
                    vk: VK_LMENU,
                    down: false
                },
            ]
        );
    }

    #[test]
    fn the_rate_meter_follows_the_totals() {
        let mut meter = RateMeter::default();
        // Within the first second there is nothing to report yet.
        meter.update(10, 1000);
        assert_eq!(meter.fps, 0.0);
        // The rates cover everything since the last report.
        meter.since = Instant::now() - std::time::Duration::from_secs(2);
        meter.update(60, 500_000);
        assert!((meter.fps - 30.0).abs() < 1.0, "{}", meter.fps);
        assert!((meter.kbps - 2000.0).abs() < 60.0, "{}", meter.kbps);
        // A new session starts counting again.
        meter.update(1, 10);
        assert_eq!(meter.fps, 0.0);
    }
}
