//! The GUI's connection to the TS Remote service.
//!
//! A background thread owns the control-pipe client. The user interface
//! reads a shared [`Model`] and sends [`Command`]s; it never blocks on the
//! service.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tsremote_core::paths::control_pipe_name;
use tsremote_core::timeutil::{format_unix_local, unix_now_secs};
use tsremote_ipc::ControlClient;
use tsremote_ipc::client::ClientError;
use tsremote_ipc::control::{
    AgentView, DeviceView, Event, ListenerView, PairingStarted, Request, Response, SessionView,
    StatusInfo, TrustedView,
};
use tsremote_protocol::input::{InputEvent, MAX_EVENTS};
use tsremote_protocol::message::{
    DesktopConfigure, DesktopMode, DesktopState, DisplayDesc, HostDevicesConfigure,
    HostDevicesState, HostDisplayConfigure, HostDisplayState, MicrophoneCommand, MicrophoneState,
    SecurityState,
};
use tsremote_session::{Direction, FailureKind, SessionEvent, SessionInfo, SessionState};

use crate::remote::{self, DecodeNote, Job, SharedScreen, SoundJob};
use crate::transfers::{self, Transfers};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(60);
const RETRY_INTERVAL: Duration = Duration::from_secs(2);
const REFRESH_INTERVAL: Duration = Duration::from_secs(1);
/// Every n-th refresh also reloads status, devices and paired devices.
const FULL_REFRESH_EVERY: u32 = 3;
const MAX_LOG_LINES: usize = 500;
const STALLED_SCREEN: Duration = Duration::from_secs(8);
const VIEW_RESUME_WINDOW: Duration = Duration::from_secs(60);
const VIEW_RESUME_INTERVAL: Duration = Duration::from_secs(3);
const VIEW_RESUME_RPC: Duration = Duration::from_secs(8);
const VIDEO_STOP_GRACE: Duration = Duration::from_secs(2);
const KEYFRAME_RECOVERY_INTERVAL: Duration = Duration::from_millis(250);

/// Something the user asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Refresh,
    /// Discard a broken decoder and request an independent picture.
    RefreshVideo {
        local_id: u64,
    },
    /// Decoder recovery keeps its IDR gate; do not clear it again.
    RequestKeyframe {
        local_id: u64,
    },
    /// Internal: restore only the view intent that was interrupted.
    ResumeView {
        generation: u64,
    },
    Connect {
        target: String,
        pairing_code: Option<String>,
    },
    Disconnect {
        local_id: u64,
    },
    /// Connect to a paired device and show its screen.
    Control {
        target: String,
        quality: Quality,
    },
    /// Show the remote screen of a session, or change the picture settings.
    StartVideo {
        local_id: u64,
        quality: Quality,
    },
    StopVideo {
        local_id: u64,
    },
    /// Keyboard and mouse events for the remote device.
    Input {
        local_id: u64,
        events: Vec<InputEvent>,
    },
    /// Text copied on this device, for the clipboard of the remote device.
    Clipboard {
        local_id: u64,
        text: String,
    },
    /// Show another display of the device being viewed.
    // Multi-display switching is temporarily hidden in the UI; retain its tested transport.
    #[allow(dead_code)]
    SelectDisplay {
        local_id: u64,
        display: u8,
    },
    ConfigureDesktop {
        local_id: u64,
        display: u8,
        mode: Option<DesktopMode>,
        restore_mode: bool,
        prevent_sleep: bool,
    },
    ConfigureSecurity {
        local_id: u64,
        lock_on_end: bool,
    },
    ConfigureHostDevices {
        local_id: u64,
        request: HostDevicesConfigure,
    },
    ConfigureHostDisplay {
        local_id: u64,
        request: HostDisplayConfigure,
    },
    InstallVirtualDisplay {
        local_id: u64,
    },
    /// Hear (or no longer hear) the sound of the device being viewed.
    SetAudio {
        local_id: u64,
        enabled: bool,
    },
    ConfigureMicrophone {
        local_id: u64,
        command: MicrophoneCommand,
    },
    MicrophoneFrame {
        local_id: u64,
        data: Vec<u8>,
    },
    SendText {
        local_id: u64,
        text: String,
    },
    Ping {
        target: String,
    },
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "Legacy loopback compatibility, exercised by isolated integration tests"
        )
    )]
    StartPairing,
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "Legacy loopback compatibility, exercised by isolated integration tests"
        )
    )]
    CancelPairing,
    /// Start the service as a background process of the current user.
    StartUserService,
    /// The local user explicitly requests a UAC-confirmed administrator daemon.
    StartElevatedUserService,
    /// Stop a service that runs for the current user only.
    StopUserService,
    /// Install the Windows service (asks for administrator rights).
    InstallService {
        firewall: bool,
    },
    /// Remove the Windows service (asks for administrator rights).
    UninstallService,
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "Legacy identity revocation remains covered by compatibility tests"
        )
    )]
    Revoke {
        device: String,
    },
    SetIncomingAllowed {
        device: String,
        allowed: bool,
    },
}

/// Picture settings asked of the remote device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quality {
    /// Largest picture width; 0 keeps the size of the remote display.
    pub max_width: u16,
    pub fps: u8,
    pub bitrate_kbps: u32,
}

impl Quality {
    /// The choices offered in the window.
    pub const PRESETS: [(&'static str, Quality); 5] = [
        (
            "自动（高清）",
            Quality {
                max_width: 1920,
                fps: 60,
                bitrate_kbps: 8000,
            },
        ),
        (
            "原画 · 3.75 MB/s",
            Quality {
                max_width: 0,
                fps: 60,
                bitrate_kbps: 30_000,
            },
        ),
        (
            "超清 · 1.75 MB/s",
            Quality {
                max_width: 2560,
                fps: 60,
                bitrate_kbps: 14_000,
            },
        ),
        (
            "高清 · 1 MB/s",
            Quality {
                max_width: 1920,
                fps: 60,
                bitrate_kbps: 8000,
            },
        ),
        (
            "流畅 · 0.35 MB/s",
            Quality {
                max_width: 1280,
                fps: 60,
                bitrate_kbps: 2800,
            },
        ),
    ];
    /// Index of the preset used unless the user chooses another.
    pub const DEFAULT_PRESET: usize = 0;

    pub fn bitrate_mb_per_sec(self) -> f64 {
        f64::from(self.bitrate_kbps) / 8000.0
    }

    pub fn with_bitrate_mb_per_sec(mut self, megabytes: f64) -> Self {
        use tsremote_protocol::message::VideoRequest;
        self.bitrate_kbps = if megabytes.is_finite() {
            (megabytes * 8000.0).round().clamp(
                f64::from(VideoRequest::MIN_BITRATE_KBPS),
                f64::from(VideoRequest::MAX_BITRATE_KBPS),
            ) as u32
        } else {
            self.bitrate_kbps
        };
        self
    }

    fn request(self, local_id: u64, display: u8) -> Request {
        Request::StartVideo {
            local_id,
            display,
            max_width: self.max_width,
            fps: self.fps,
            bitrate_kbps: self.bitrate_kbps,
        }
    }
}

/// The remote screen being shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Viewing {
    pub local_id: u64,
    pub peer: String,
    pub quality: Quality,
    /// The display asked for.
    pub wanted_display: u8,
    /// What the remote device reported: its displays, the one it shares
    /// and the shape of its mouse pointer.
    pub displays: Vec<DisplayDesc>,
    pub display: u8,
    pub cursor: u8,
    /// A recovered view carries its restored sound choice across a new local
    /// session id; a normal view still uses the user's default sound setting.
    pub restored_audio: Option<bool>,
}

/// Numbers about the remote screen being shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenInfo {
    pub local_id: u64,
    pub width: u32,
    pub height: u32,
    pub pictures: u64,
    pub bytes: u64,
    pub error: Option<String>,
    pub frame_age: Duration,
}

/// Outcome of the most recent command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub ok: bool,
    pub text: String,
}

#[derive(Debug, Clone)]
struct ViewResume {
    target: String,
    peer_device_id: tsremote_core::DeviceId,
    viewing: Viewing,
    audio: bool,
    deadline: Instant,
    next_attempt: Instant,
    in_flight: bool,
    generation: u64,
}

impl ViewResume {
    fn claim(&mut self, now: Instant) -> bool {
        if self.in_flight || now >= self.deadline || now < self.next_attempt {
            return false;
        }
        self.in_flight = true;
        self.next_attempt = now + VIEW_RESUME_INTERVAL;
        true
    }

    fn timeout(&self, now: Instant) -> Option<Duration> {
        self.deadline
            .checked_duration_since(now)
            .filter(|remaining| !remaining.is_zero())
            .map(|remaining| remaining.min(VIEW_RESUME_RPC))
    }
}

/// Everything the user interface shows.
#[derive(Default)]
pub struct Model {
    pub connected: bool,
    /// Why the service cannot be reached, when it cannot.
    pub connection_error: Option<String>,
    pub status: Option<StatusInfo>,
    pub devices: Vec<DeviceView>,
    pub devices_error: Option<String>,
    pub sessions: Vec<SessionView>,
    pub trusted: Vec<TrustedView>,
    /// Pairing code obtained by this window, with the time it expires.
    pub pairing: Option<(PairingStarted, Instant)>,
    /// The session whose remote screen is shown.
    pub viewing: Option<Viewing>,
    /// Confirmed host display settings, scoped to the viewed session.
    pub desktop_state: Option<(u64, DesktopState)>,
    pub desktop_states: HashMap<(u64, u8), DesktopState>,
    pub host_display_state: Option<(u64, HostDisplayState)>,
    host_display_transition: Option<u64>,
    pub security_state: Option<(u64, SecurityState)>,
    pub host_devices_state: Option<(u64, HostDevicesState)>,
    pub virtual_display_installing: Option<u64>,
    virtual_display_install_started: Option<Instant>,
    /// A virtual-monitor add/remove/mode change is running in the background.
    /// It reports the same result message as the driver installation.
    pub host_display_pending: Option<(u64, Instant, String)>,
    pub microphone_state: Option<(u64, MicrophoneState)>,
    desktop_target: Option<(u64, u8)>,
    /// Text copied on the remote device that the window has not put on
    /// the local clipboard yet.
    pub remote_clipboard: Option<String>,
    /// Commands currently in progress.
    pub busy: Vec<String>,
    pub notice: Option<Notice>,
    pub input_warning: Option<String>,
    /// A warning from the device whose screen this window is controlling.
    pub remote_input_warning: Option<String>,
    pub auto_recover: bool,
    pub log: VecDeque<String>,
    view_resume: Option<ViewResume>,
    view_generation: u64,
    audio_enabled: bool,
    view_connection: Option<(u64, u32, Option<u64>)>,
    video_stopped_at: Option<Instant>,
    cleanup_view: Option<u64>,
}

impl Model {
    fn log(&mut self, text: impl AsRef<str>) {
        let now = format_unix_local(unix_now_secs());
        self.log
            .push_back(format!("{}  {}", &now[11..], text.as_ref()));
        while self.log.len() > MAX_LOG_LINES {
            self.log.pop_front();
        }
    }

    fn disconnected(&mut self, reason: String) {
        self.view_generation = self.view_generation.wrapping_add(1);
        if self.connected {
            self.log("lost the connection to the TS Remote service");
        }
        self.expire_view_resume(Instant::now());
        self.remember_view(None, Instant::now());
        if let Some(resume) = &mut self.view_resume {
            resume.in_flight = false;
        }
        self.connected = false;
        self.connection_error = Some(reason);
        self.status = None;
        self.devices.clear();
        self.sessions.clear();
        self.trusted.clear();
        self.pairing = None;
        // A restarted daemon can reuse numeric local ids. Keep only the
        // identity-bound resume intent while its pipe is disconnected, so
        // keyboard events cannot reach a different newly created session.
        self.viewing = None;
        self.desktop_state = None;
        self.desktop_states.clear();
        self.host_display_state = None;
        self.host_display_transition = None;
        self.security_state = None;
        self.host_devices_state = None;
        self.virtual_display_installing = None;
        self.virtual_display_install_started = None;
        self.host_display_pending = None;
        self.microphone_state = None;
        self.desktop_target = None;
        self.view_connection = None;
        self.remote_clipboard = None;
        self.input_warning = None;
        self.remote_input_warning = None;
        self.video_stopped_at = None;
        self.cleanup_view = None;
        self.busy.clear();
    }

    fn cancel_view_resume(&mut self) {
        self.desktop_states.clear();
        self.host_display_state = None;
        self.host_display_transition = None;
        self.virtual_display_installing = None;
        self.virtual_display_install_started = None;
        self.host_display_pending = None;
        self.host_devices_state = None;
        self.microphone_state = None;
        self.view_generation = self.view_generation.wrapping_add(1);
        self.view_resume = None;
        self.remote_input_warning = None;
        self.video_stopped_at = None;
    }

    fn desktop_report(&mut self, local_id: u64, state: &DesktopState) {
        if self.desktop_target.is_some_and(|(id, _)| id == local_id) {
            self.desktop_states
                .insert((local_id, state.display), state.clone());
        }
        if self.desktop_target == Some((local_id, state.display)) {
            self.desktop_state = Some((local_id, state.clone()));
        }
    }

    fn host_display_report(&mut self, local_id: u64, state: &HostDisplayState) {
        if !self.security_view_active(local_id) {
            return;
        }
        let was_only_virtual = self
            .host_display_state
            .as_ref()
            .is_some_and(|(id, old)| *id == local_id && old.only_virtual);
        if state.only_virtual != was_only_virtual {
            self.host_display_transition = Some(local_id);
        }
        let display = if state.only_virtual {
            state
                .targets
                .iter()
                .find(|target| target.active && target.is_virtual)
                .and_then(|target| target.index)
        } else {
            None
        };
        if let Some(display) = display {
            if let Some(viewing) = self.viewing.as_mut().filter(|v| v.local_id == local_id) {
                viewing.wanted_display = display;
            }
            self.desktop_target = Some((local_id, display));
            self.desktop_state = self
                .desktop_states
                .get(&(local_id, display))
                .cloned()
                .map(|state| (local_id, state));
        }
        self.host_display_state = Some((local_id, state.clone()));
    }

    fn screen_report(&mut self, local_id: u64, info: &tsremote_protocol::message::ScreenInfo) {
        if let Some(viewing) = self.viewing.as_mut().filter(|v| v.local_id == local_id) {
            viewing.displays = info.displays.clone();
            viewing.display = info.display;
            viewing.cursor = info.cursor;
            if self.host_display_transition == Some(local_id) {
                viewing.wanted_display = info.display;
                self.desktop_target = Some((local_id, info.display));
                self.desktop_state = self
                    .desktop_states
                    .get(&(local_id, info.display))
                    .cloned()
                    .map(|state| (local_id, state));
                self.host_display_transition = None;
            }
        }
    }

    fn security_view_active(&self, local_id: u64) -> bool {
        self.connected
            && self.desktop_target.is_some_and(|(id, _)| id == local_id)
            && self.video_stopped_at.is_none()
            && self.sessions.iter().any(|view| {
                view.session.local_id == local_id
                    && view.session.direction == Direction::Outgoing
                    && view.session.state.is_active()
            })
    }

    fn security_report(&mut self, local_id: u64, state: SecurityState) {
        // Initial agent reports can beat the StartVideo RPC reply, but a
        // retained view intent alone must not revive a disconnected policy.
        if self.security_view_active(local_id) {
            self.security_state = Some((local_id, state));
        }
    }

    /// Records only the currently requested, already authenticated view. No
    /// other devices are discovered, paired or connected by recovery.
    fn remember_view(&mut self, session: Option<&SessionInfo>, now: Instant) {
        if !self.auto_recover || self.view_resume.is_some() {
            return;
        }
        let Some(viewing) = self.viewing.clone() else {
            return;
        };
        let session = session.or_else(|| {
            self.sessions
                .iter()
                .find(|session| session.session.local_id == viewing.local_id)
                .map(|session| &session.session)
        });
        let Some(session) = session.filter(|session| session.direction == Direction::Outgoing)
        else {
            return;
        };
        let target = if self
            .status
            .as_ref()
            .is_some_and(|status| status.bind == "loopback")
        {
            session.remote_addr.map(|address| address.to_string())
        } else {
            session
                .tailscale_node_id
                .clone()
                .or_else(|| Some(session.peer_device_id.to_hex()))
        };
        let Some(target) = target else { return };
        let peer_device_id = session.peer_device_id;
        self.view_generation = self.view_generation.wrapping_add(1);
        self.view_resume = Some(ViewResume {
            target,
            peer_device_id,
            viewing,
            audio: self.audio_enabled,
            deadline: now + VIEW_RESUME_WINDOW,
            next_attempt: now,
            in_flight: false,
            generation: self.view_generation,
        });
        self.log("The viewed device is restarting; restoring this view for up to 60 seconds.");
    }

    fn resume_current(&self, generation: u64) -> bool {
        self.auto_recover
            && self.view_resume.as_ref().is_some_and(|resume| {
                resume.generation == generation && Instant::now() < resume.deadline
            })
    }

    fn expire_view_resume(&mut self, now: Instant) {
        if self
            .view_resume
            .as_ref()
            .is_some_and(|resume| now >= resume.deadline)
        {
            self.cancel_view_resume();
            self.viewing = None;
            self.security_state = None;
            self.desktop_target = None;
            self.view_connection = None;
            self.log("Automatic view recovery ended after 60 seconds; reconnect manually when the device is ready.");
        }
    }

    fn session_updated(&mut self, session: &SessionInfo, now: Instant) -> bool {
        // Recovery must not reuse an Active entry after the event stream has
        // already told us that its transport closed. The next status poll can
        // still be in flight when the first recovery attempt is dispatched.
        if let Some(known) = self
            .sessions
            .iter_mut()
            .find(|known| known.session.local_id == session.local_id)
        {
            known.session = session.clone();
        }
        if !self
            .viewing
            .as_ref()
            .is_some_and(|viewing| viewing.local_id == session.local_id)
        {
            return false;
        }
        match &session.state {
            SessionState::Closed { reason } => {
                self.microphone_state = None;
                self.security_state = None;
                self.host_devices_state = None;
                self.desktop_target = None;
                if reason.kind == FailureKind::ShuttingDown {
                    self.remember_view(Some(session), now);
                } else {
                    self.cancel_view_resume();
                }
                if self.view_resume.is_none() {
                    self.viewing = None;
                }
                self.remote_input_warning = None;
                self.video_stopped_at = None;
                false
            }
            SessionState::Reconnecting { .. } | SessionState::AwaitingPeer { .. } => {
                self.microphone_state = None;
                // The session manager owns its reconnect loop. Keep the picture
                // intent, then ask for a new prediction chain when Active returns.
                self.video_stopped_at = None;
                self.security_state = None;
                self.host_devices_state = None;
                false
            }
            SessionState::Active => {
                let connection = (
                    session.local_id,
                    session.reconnects,
                    session.connected_at_unix,
                );
                let changed = self
                    .view_connection
                    .is_some_and(|previous| previous != connection);
                self.view_connection = Some(connection);
                if changed {
                    self.view_generation = self.view_generation.wrapping_add(1);
                    self.microphone_state = None;
                    self.video_stopped_at = None;
                    self.security_state = None;
                    self.host_devices_state = None;
                }
                self.auto_recover && changed
            }
            _ => false,
        }
    }

    fn input_notice(&mut self, local_id: u64, message: &str) -> bool {
        let blocked = message.strip_prefix("[input-blocked]");
        let ready = message.strip_prefix("[input-ready]");
        if blocked.is_none() && ready.is_none() {
            return false;
        }
        if self
            .viewing
            .as_ref()
            .is_some_and(|viewing| viewing.local_id == local_id)
        {
            self.remote_input_warning = blocked.map(|reason| {
                let reason = reason.trim();
                if reason.is_empty() {
                    "Windows is blocking remote input on the controlled computer.".to_owned()
                } else {
                    reason.to_owned()
                }
            });
        }
        true
    }
}

type Shared = Arc<Mutex<Model>>;
type Repaint = Arc<dyn Fn() + Send + Sync>;

/// Stamp input at the UI boundary, before it can wait in either queue.
struct QueuedCommand {
    command: Command,
    generation: u64,
}

#[derive(Clone, Copy)]
struct InputStamp {
    local_id: u64,
    generation: u64,
}

type InputTask = Arc<tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>;
type Jobs = remote::DecoderSender;

/// A slow status poll must never pile up or pause input/event handling.
struct RefreshLease(Arc<AtomicBool>);

impl RefreshLease {
    fn acquire(busy: &Arc<AtomicBool>) -> Option<Self> {
        busy.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self(busy.clone()))
    }
}

impl Drop for RefreshLease {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[derive(Default)]
struct RecoveryWatch {
    session: Option<u64>,
    started: Option<Instant>,
    requested: Option<Instant>,
}

/// Coalesce repeated loss notices without losing the last recovery request.
/// The generation prevents a delayed timer from reviving a closed/reopened view.
#[derive(Default)]
struct KeyframeRecovery {
    last_sent: Option<((u64, u64), Instant)>,
    pending: Option<((u64, u64), Instant)>,
}

impl KeyframeRecovery {
    fn current_view(model: &Model) -> Option<(u64, u64)> {
        model.desktop_target.and_then(|(local_id, _)| {
            model
                .security_view_active(local_id)
                .then_some((local_id, model.view_generation))
        })
    }

    fn note(&mut self, local_id: u64, active: Option<(u64, u64)>, now: Instant) {
        let Some(view) = active.filter(|(id, _)| *id == local_id) else {
            return;
        };
        let due = self
            .last_sent
            .filter(|(last, _)| *last == view)
            .map_or(now, |(_, sent)| {
                (sent + KEYFRAME_RECOVERY_INTERVAL).max(now)
            });
        // Further notes must not push the deadline into the future forever.
        if self.pending.is_none_or(|(pending, _)| pending != view) {
            self.pending = Some((view, due));
        }
    }

    fn deadline(&self) -> Option<Instant> {
        self.pending.map(|(_, due)| due)
    }

    fn take_due(&mut self, active: Option<(u64, u64)>, now: Instant) -> Option<u64> {
        let (view, due) = self.pending?;
        if active != Some(view) {
            self.pending = None;
            return None;
        }
        if now < due {
            return None;
        }
        self.pending = None;
        self.last_sent = Some((view, now));
        Some(view.0)
    }
}

async fn wait_for_keyframe_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
        None => std::future::pending().await,
    }
}

impl RecoveryWatch {
    fn needs_refresh(
        &mut self,
        session: Option<u64>,
        frame: Option<Instant>,
        now: Instant,
    ) -> bool {
        if self.session != session {
            self.session = session;
            self.started = Some(now);
            self.requested = None;
            return false;
        }
        if session.is_none() {
            return false;
        }
        let last = frame.or(self.started).unwrap_or(now);
        if now.saturating_duration_since(last) < STALLED_SCREEN
            || self
                .requested
                .is_some_and(|at| now.saturating_duration_since(at) < STALLED_SCREEN)
        {
            return false;
        }
        self.requested = Some(now);
        true
    }
}

fn lock(model: &Shared) -> MutexGuard<'_, Model> {
    model
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Handle used by the user interface.
#[derive(Clone)]
pub struct Backend {
    model: Shared,
    screen: SharedScreen,
    commands: mpsc::UnboundedSender<QueuedCommand>,
    transfers: Transfers,
    volume: Arc<AtomicU32>,
    playback: remote::SoundPlayback,
}

impl Drop for Backend {
    fn drop(&mut self) {
        if self.commands.strong_count() == 1 {
            let mut model = lock(&self.model);
            model.audio_enabled = false;
            self.playback.reset();
        }
    }
}

impl Backend {
    #[cfg(test)]
    pub(crate) fn for_ui_test(model: Model) -> (Self, impl FnMut() -> Option<Command>) {
        let model = Arc::new(Mutex::new(model));
        let (commands, mut receiver) = mpsc::unbounded_channel::<QueuedCommand>();
        let screen = SharedScreen::default();
        let (transfers, _) = Transfers::new(Arc::new(|| {}));
        let volume = Arc::new(AtomicU32::new(1.0_f32.to_bits()));
        let playback = remote::spawn_sound(volume.clone());
        (
            Self {
                model,
                screen,
                commands,
                transfers,
                volume,
                playback,
            },
            move || receiver.try_recv().ok().map(|queued| queued.command),
        )
    }

    /// Starts the background thread. `repaint` is called whenever the model
    /// changed.
    pub fn spawn(instance: Option<String>, repaint: impl Fn() + Send + Sync + 'static) -> Self {
        let model: Shared = Arc::new(Mutex::new(Model {
            auto_recover: true,
            ..Model::default()
        }));
        let (commands, receiver) = mpsc::unbounded_channel();
        let (thread_model, repaint): (Shared, Repaint) = (model.clone(), Arc::new(repaint));
        let screen = SharedScreen::default();
        let thread_screen = screen.clone();
        let (transfers, file_jobs) = Transfers::new(repaint.clone());
        let thread_transfers = transfers.clone();
        let volume = Arc::new(AtomicU32::new(1.0_f32.to_bits()));
        let playback = remote::spawn_sound(volume.clone());
        let thread_playback = playback.clone();
        std::thread::Builder::new()
            .name("tsremote-gui-backend".into())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build();
                match runtime {
                    Ok(runtime) => runtime.block_on(run(
                        thread_model,
                        thread_screen,
                        repaint,
                        receiver,
                        instance,
                        (thread_transfers, file_jobs),
                        thread_playback,
                    )),
                    Err(e) => lock(&thread_model).connection_error = Some(e.to_string()),
                }
            })
            .expect("cannot start the backend thread");
        Self {
            model,
            screen,
            commands,
            transfers,
            volume,
            playback,
        }
    }

    /// Reads the model.
    pub fn read<T>(&self, f: impl FnOnce(&Model) -> T) -> T {
        f(&lock(&self.model))
    }

    pub fn send(&self, command: Command) {
        {
            let mut model = lock(&self.model);
            match &command {
                Command::StopVideo { local_id } | Command::Disconnect { local_id } => {
                    if model
                        .viewing
                        .as_ref()
                        .is_some_and(|viewing| viewing.local_id == *local_id)
                        || model
                            .view_resume
                            .as_ref()
                            .is_some_and(|resume| resume.viewing.local_id == *local_id)
                        || model.cleanup_view == Some(*local_id)
                    {
                        model.cancel_view_resume();
                        model.viewing = None;
                        model.desktop_target = None;
                        model.desktop_state = None;
                        model.security_state = None;
                        model.view_connection = None;
                    }
                }
                Command::StopUserService => {
                    model.cancel_view_resume();
                    model.viewing = None;
                    model.security_state = None;
                    model.desktop_target = None;
                    model.view_connection = None;
                }
                Command::Revoke { device } => {
                    let viewed_device = model
                        .viewing
                        .as_ref()
                        .and_then(|viewing| {
                            model
                                .sessions
                                .iter()
                                .find(|session| session.session.local_id == viewing.local_id)
                        })
                        .map(|session| session.session.peer_device_id);
                    if viewed_device.is_some_and(|id| id.to_hex() == *device)
                        || model
                            .view_resume
                            .as_ref()
                            .is_some_and(|resume| resume.peer_device_id.to_hex() == *device)
                    {
                        model.cancel_view_resume();
                        model.viewing = None;
                        model.view_connection = None;
                        model.security_state = None;
                        model.desktop_target = None;
                    }
                }
                Command::Control { .. } => {
                    model.cancel_view_resume();
                }
                Command::StartVideo { local_id, .. } => {
                    if model.view_resume.is_some() {
                        model.cancel_view_resume();
                    } else if !model
                        .viewing
                        .as_ref()
                        .is_some_and(|view| view.local_id == *local_id)
                    {
                        model.view_generation = model.view_generation.wrapping_add(1);
                    }
                }
                Command::SetAudio { enabled, .. } => {
                    model.audio_enabled = *enabled;
                    if let Some(resume) = &mut model.view_resume {
                        resume.audio = *enabled;
                    }
                }
                Command::ConfigureMicrophone { command, .. } => {
                    if !matches!(command, MicrophoneCommand::ListOutputs)
                        && let Some((_, state)) = &mut model.microphone_state
                    {
                        state.active_output = None;
                        state.error = None;
                    }
                    if matches!(command, MicrophoneCommand::Start { .. }) {
                        model.audio_enabled = false;
                        if let Some(resume) = &mut model.view_resume {
                            resume.audio = false;
                        }
                    }
                }
                _ => {}
            }
            let listening = !matches!(&command, Command::Control { .. })
                && model.viewing.as_ref().is_some_and(|view| {
                    model.audio_enabled && model.security_view_active(view.local_id)
                });
            self.playback.set_enabled(listening);
            // Keep stamping and enqueueing under the same lock as StopVideo's
            // synchronous invalidation; a delayed old command keeps its epoch.
            let generation = model.view_generation;
            let _ = self.commands.send(QueuedCommand {
                command,
                generation,
            });
        }
    }

    pub fn set_auto_recover(&self, enabled: bool) {
        let mut model = lock(&self.model);
        model.auto_recover = enabled;
        if !enabled {
            if model.view_resume.is_some() {
                model.viewing = None;
                model.security_state = None;
                model.desktop_target = None;
            }
            model.cancel_view_resume();
        }
    }

    /// Changes only this viewer's playback level, never the remote device volume.
    pub fn set_volume(&self, volume: f32) {
        let volume = remote::normalized_volume(volume);
        self.volume.store(volume.to_bits(), Ordering::Relaxed);
    }

    /// Takes the newest picture of the remote screen, if there is one that
    /// was not taken before.
    pub fn take_picture(&self) -> Option<(u64, eframe::egui::ColorImage)> {
        let mut screen = remote::lock_screen(&self.screen);
        let screen = screen.as_mut()?;
        Some((screen.local_id, screen.image.take()?))
    }

    /// Takes text that was copied on the remote device.
    pub fn take_remote_clipboard(&self) -> Option<String> {
        lock(&self.model).remote_clipboard.take()
    }

    pub fn screen_info(&self) -> Option<ScreenInfo> {
        remote::lock_screen(&self.screen)
            .as_ref()
            .map(|screen| ScreenInfo {
                local_id: screen.local_id,
                width: screen.width,
                height: screen.height,
                pictures: screen.pictures,
                bytes: screen.bytes,
                error: screen.error.clone(),
                frame_age: screen.last_frame_at.elapsed(),
            })
    }

    /// Files being sent to other devices.
    pub fn transfers(&self) -> &Transfers {
        &self.transfers
    }

    /// Shows a message in the status line of the window.
    pub fn notify(&self, ok: bool, text: impl Into<String>) {
        let text = text.into();
        lock(&self.model).log(&text);
        lock(&self.model).notice = Some(Notice { ok, text });
    }

    pub fn clear_notice(&self) {
        lock(&self.model).notice = None;
    }
}

fn describe_event(event: &Event, states: &mut HashMap<u64, String>) -> Option<String> {
    match event {
        Event::Session(SessionEvent::Updated { session }) => {
            let key = format!("{}|{}", session.state.name(), session.reconnects);
            if states.get(&session.local_id) == Some(&key) {
                return None;
            }
            states.insert(session.local_id, key);
            if session.state.is_closed() {
                states.remove(&session.local_id);
            }
            let detail = match &session.state {
                tsremote_session::SessionState::Closed { reason } => format!("closed - {reason}"),
                other => other.name().to_owned(),
            };
            let peer = if session.peer_name.is_empty() {
                "?"
            } else {
                &session.peer_name
            };
            Some(format!(
                "session {} with {peer}: {detail}",
                session.local_id
            ))
        }
        Event::Session(SessionEvent::Text {
            peer_name, text, ..
        }) => Some(format!("message from {peer_name}: {text}")),
        Event::Session(SessionEvent::Paired {
            name, direction, ..
        }) => Some(match direction {
            Direction::Incoming => format!("paired: {name} may now connect to this device"),
            Direction::Outgoing => format!("paired: this device may now connect to {name}"),
        }),
        Event::Session(SessionEvent::Rejected { remote, reason, .. }) => {
            Some(format!("rejected a connection from {remote}: {reason}"))
        }
        Event::Session(SessionEvent::Notice { local_id, message }) => {
            Some(format!("session {local_id}: {message}"))
        }
        // Shown by the code that follows the remote screen.
        Event::Session(SessionEvent::VideoStopped { .. }) => None,
        // Never sent to the window: they concern the desktop agent only.
        Event::Session(
            SessionEvent::VideoRequested { .. }
            | SessionEvent::Input { .. }
            | SessionEvent::AudioRequested { .. }
            | SessionEvent::MicrophoneConfigure { .. }
            | SessionEvent::MicrophoneState { .. }
            | SessionEvent::MicrophoneFrame { .. }
            | SessionEvent::ScreenInfo { .. }
            | SessionEvent::DesktopState { .. }
            | SessionEvent::DesktopConfigure { .. }
            | SessionEvent::SecurityConfigure { .. }
            | SessionEvent::SecurityState { .. }
            | SessionEvent::HostDevicesConfigure { .. }
            | SessionEvent::HostDevicesState { .. }
            | SessionEvent::HostDisplayConfigure { .. }
            | SessionEvent::HostDisplayState { .. }
            | SessionEvent::VirtualDisplayInstall { .. }
            | SessionEvent::VirtualDisplayInstallResult { .. }
            | SessionEvent::Clipboard { .. },
        ) => None,
        Event::PathChanged {
            peer_name,
            old,
            new,
            ..
        } => Some(format!(
            "Tailscale path to {peer_name} changed: {old} -> {new}"
        )),
        Event::Listener(ListenerView::Listening { addr }) => Some(format!("listening on {addr}")),
        Event::Listener(ListenerView::Waiting { reason }) => {
            Some(format!("not listening: {reason}"))
        }
        Event::Listener(ListenerView::Starting) => None,
        Event::Agent(AgentView::Connected { user, .. }) => {
            Some(format!("desktop agent connected (user {user})"))
        }
        Event::Agent(AgentView::Failed { reason }) => Some(format!("desktop agent: {reason}")),
        Event::Agent(_) => None,
        Event::InputStatus { blocked, reason } => Some(if *blocked {
            reason
                .clone()
                .unwrap_or_else(|| "Windows is blocking remote input.".to_owned())
        } else {
            "Windows accepts remote input again.".to_owned()
        }),
        Event::TrustChanged => Some("the list of paired devices changed".to_owned()),
        Event::PairingChanged { active } => Some(format!(
            "pairing mode {}",
            if *active { "enabled" } else { "ended" }
        )),
    }
}

/// Carries out a command that does not go through the service. Returns the
/// command back when it is not a local one.
fn run_local(
    model: &Shared,
    repaint: &Repaint,
    instance: &Option<String>,
    command: Command,
) -> Option<Command> {
    type Job = Box<dyn FnOnce() -> Result<String, String> + Send>;
    let (label, job): (&str, Job) = match command {
        Command::StartUserService => {
            let instance = instance.clone();
            (
                "Starting TS Remote...",
                Box::new(move || crate::local::start_user_service(instance.as_deref())),
            )
        }
        Command::StartElevatedUserService => {
            let instance = instance.clone();
            (
                "Waiting for local administrator approval...",
                Box::new(move || crate::local::start_elevated_user_service(instance.as_deref())),
            )
        }
        Command::InstallService { firewall } => (
            "Waiting for administrator approval...",
            Box::new(move || crate::local::install_service(firewall)),
        ),
        Command::UninstallService => (
            "Waiting for administrator approval...",
            Box::new(crate::local::uninstall_service),
        ),
        other => return Some(other),
    };
    let label = label.to_owned();
    lock(model).busy.push(label.clone());
    repaint();
    let (model, repaint) = (model.clone(), repaint.clone());
    // The UAC prompt blocks, so this must not run on the runtime thread.
    std::thread::spawn(move || {
        let result = job();
        let mut guard = lock(&model);
        guard.busy.retain(|b| *b != label);
        let notice = match result {
            Ok(text) => Notice { ok: true, text },
            Err(text) => Notice { ok: false, text },
        };
        guard.log(format!(
            "{} {}",
            if notice.ok { "ok:" } else { "failed:" },
            notice.text
        ));
        guard.notice = Some(notice);
        drop(guard);
        repaint();
    });
    None
}

async fn refresh(client: &ControlClient, model: &Shared, full: bool) -> Result<(), ClientError> {
    refresh_with_cache(client, model, full, false).await
}

async fn refresh_with_cache(
    client: &ControlClient,
    model: &Shared,
    full: bool,
    force_devices: bool,
) -> Result<(), ClientError> {
    if let Response::Sessions(sessions) =
        client.call(Request::ListSessions, REQUEST_TIMEOUT).await?
    {
        let mut model = lock(model);
        model.sessions = sessions;
        if model
            .host_devices_state
            .as_ref()
            .is_some_and(|(id, _)| !model.security_view_active(*id))
        {
            model.host_devices_state = None;
        }
        if model
            .security_state
            .is_some_and(|(id, _)| !model.security_view_active(id))
        {
            model.security_state = None;
        }
    }
    if !full {
        return Ok(());
    }
    if let Response::Status(status) = client.call(Request::GetStatus, REQUEST_TIMEOUT).await? {
        let mut model = lock(model);
        if status.pairing.is_none() {
            model.pairing = None;
        }
        model.status = Some(*status);
    }
    if let Response::Trusted(trusted) = client.call(Request::ListTrusted, REQUEST_TIMEOUT).await? {
        lock(model).trusted = trusted;
    }
    match client
        .call(
            Request::ListDevices {
                refresh: force_devices,
            },
            REQUEST_TIMEOUT,
        )
        .await
    {
        Ok(Response::Devices(devices)) => {
            let mut model = lock(model);
            model.devices = devices;
            model.devices_error = None;
        }
        Ok(_) => {}
        // Tailscale being unavailable is a state to show, not a lost service.
        Err(ClientError::Service(e)) => {
            let mut model = lock(model);
            model.devices.clear();
            model.devices_error = Some(e.message);
        }
        Err(e) => return Err(e),
    }
    Ok(())
}

/// Records the outcome of a command.
fn report(model: &Shared, label: &str, result: Result<String, String>) {
    let mut model = lock(model);
    model.busy.retain(|b| b != label);
    let notice = match result {
        Ok(text) => Notice { ok: true, text },
        Err(text) => Notice { ok: false, text },
    };
    model.log(format!(
        "{} {}",
        if notice.ok { "ok:" } else { "failed:" },
        notice.text
    ));
    model.notice = Some(notice);
}

/// Asks the remote device of a session for its screen (or for other picture
/// settings when it is shown already).
async fn view(
    client: &ControlClient,
    model: &Shared,
    repaint: &Repaint,
    jobs: &Jobs,
    local_id: u64,
    quality: Quality,
    display: Option<u8>,
) {
    let label = "Asking for the remote screen...".to_owned();
    let previous = {
        let mut model = lock(model);
        model.busy.push(label.clone());
        model.viewing.clone()
    };
    repaint();
    // One remote screen at a time.
    if let Some(previous) = previous.as_ref().filter(|v| v.local_id != local_id) {
        let stop = Request::StopVideo {
            local_id: previous.local_id,
        };
        let _ = client.call(stop, REQUEST_TIMEOUT).await;
        lock(model).viewing = None;
        let _ = jobs.send(Job::Reset);
    }
    // The display that is shown already, unless another one was chosen.
    let shown = previous.as_ref().filter(|v| v.local_id == local_id);
    let wanted_display = display.unwrap_or_else(|| shown.map_or(0, |v| v.wanted_display));
    if shown.is_none_or(|v| v.wanted_display != wanted_display) {
        lock(model).desktop_state = None;
    }
    if shown.is_none() {
        lock(model).security_state = None;
        lock(model).host_devices_state = None;
        lock(model).microphone_state = None;
    }
    {
        let mut model = lock(model);
        model.desktop_target = Some((local_id, wanted_display));
        model.video_stopped_at = None;
    }
    // A changed source size starts a new H.264 prediction chain.
    if shown.is_none_or(|v| v.quality != quality || v.wanted_display != wanted_display) {
        let _ = jobs.send(Job::Reset);
    }
    let result = client
        .call(quality.request(local_id, wanted_display), REQUEST_TIMEOUT)
        .await;
    let result = match result {
        Ok(_) => {
            let mut model = lock(model);
            let peer = model
                .sessions
                .iter()
                .find(|s| s.session.local_id == local_id)
                .map(|s| s.session.peer_name.clone())
                .unwrap_or_default();
            // What the remote device said about its screen stays known.
            let known = model.viewing.take().filter(|v| v.local_id == local_id);
            let (displays, display, cursor) =
                known.map_or((Vec::new(), 0, 0), |v| (v.displays, v.display, v.cursor));
            model.viewing = Some(Viewing {
                local_id,
                peer: peer.clone(),
                quality,
                wanted_display,
                displays,
                display,
                cursor,
                restored_audio: None,
            });
            model.view_connection = model
                .sessions
                .iter()
                .find(|session| session.session.local_id == local_id)
                .map(|session| {
                    (
                        local_id,
                        session.session.reconnects,
                        session.session.connected_at_unix,
                    )
                });
            if previous
                .as_ref()
                .is_none_or(|viewing| viewing.local_id != local_id)
            {
                model.remote_input_warning = None;
            }
            model.video_stopped_at = None;
            model.cleanup_view = Some(local_id);
            Ok(format!("Showing the screen of {peer}."))
        }
        Err(e) => {
            let mut model = lock(model);
            model.desktop_target = shown.map(|view| (view.local_id, view.wanted_display));
            if shown.is_none() {
                model.security_state = None;
                model.host_devices_state = None;
            }
            Err(remote_permission_error(&e))
        }
    };
    report(model, &label, result);
    repaint();
}

/// The active session this device opened to `target` (a device name, node
/// id or address), if there is one.
fn existing_session(model: &Model, target: &str) -> Option<u64> {
    let outgoing = |local_id: u64| {
        model.sessions.iter().any(|s| {
            s.session.local_id == local_id
                && s.session.direction == Direction::Outgoing
                && s.session.state.is_active()
        })
    };
    let by_device = model
        .devices
        .iter()
        .filter(|view| {
            let d = &view.device;
            d.stable_id == target
                || d.name.eq_ignore_ascii_case(target)
                || d.dns_name.eq_ignore_ascii_case(target)
                || d.preferred_address()
                    .is_some_and(|a| a.to_string() == target)
        })
        .filter_map(|view| view.session_local_id)
        .find(|id| outgoing(*id));
    by_device.or_else(|| {
        model
            .sessions
            .iter()
            .filter(|s| outgoing(s.session.local_id))
            .find(|s| {
                s.session.peer_name.eq_ignore_ascii_case(target)
                    || s.session.peer_device_id.to_hex() == target
                    || s.session.tailscale_node_id.as_deref() == Some(target)
                    || s.session
                        .remote_addr
                        .is_some_and(|a| a.to_string() == target)
            })
            .map(|s| s.session.local_id)
    })
}

/// Connects to a device and shows its screen.
async fn control(
    client: &ControlClient,
    model: &Shared,
    repaint: &Repaint,
    jobs: &Jobs,
    target: String,
    quality: Quality,
) {
    // A session this device already opened to that device is used as it is.
    let _ = refresh(client, model, true).await;
    let existing = existing_session(&lock(model), &target);
    if let Some(local_id) = existing {
        view(client, model, repaint, jobs, local_id, quality, None).await;
        return;
    }
    let label = format!("Connecting to {target}...");
    lock(model).busy.push(label.clone());
    repaint();
    let connect = Request::Connect {
        target,
        pairing_code: None,
    };
    match client.call(connect, CONNECT_TIMEOUT).await {
        Ok(Response::Session(session)) => {
            {
                let mut model = lock(model);
                model.busy.retain(|b| *b != label);
                model
                    .sessions
                    .retain(|s| s.session.local_id != session.session.local_id);
                model.sessions.push((*session).clone());
            }
            view(
                client,
                model,
                repaint,
                jobs,
                session.session.local_id,
                quality,
                None,
            )
            .await;
        }
        Ok(_) => report(
            model,
            &label,
            Err("unexpected answer from the service".into()),
        ),
        Err(e) => report(model, &label, Err(remote_permission_error(&e))),
    }
    repaint();
}

async fn stop_viewing(
    client: &ControlClient,
    model: &Shared,
    repaint: &Repaint,
    jobs: &Jobs,
    local_id: u64,
) {
    let result = client
        .call(Request::StopVideo { local_id }, REQUEST_TIMEOUT)
        .await;
    let stopped = result.is_ok();
    {
        let mut model = lock(model);
        model.cancel_view_resume();
        if model
            .viewing
            .as_ref()
            .is_some_and(|v| v.local_id == local_id)
        {
            model.viewing = None;
        }
        model.view_connection = None;
        model.desktop_target = None;
        model.desktop_state = None;
        model.security_state = None;
        model.host_devices_state = None;
        if stopped && model.cleanup_view == Some(local_id) {
            model.cleanup_view = None;
        }
    }
    if let Err(error) = result {
        report(
            model,
            "停止远控",
            Err(format!(
                "停止请求未获确认，被控端可能仍保持临时显示模式。请在“会话”中断开该连接后核对恢复情况：{error}"
            )),
        );
    }
    let _ = jobs.send(Job::Reset);
    repaint();
}

fn remote_permission_error(error: &ClientError) -> String {
    if matches!(error, ClientError::Service(error) if error.kind == "permission_denied") {
        format!(
            "被控端尚未允许这台电脑远控。请在被控端“设备授权”中为本机开启“允许控制本机”，然后重新连接。两端都需要支持 Tailscale 直接授权的后台版本。\n原始错误：{error}"
        )
    } else {
        error.to_string()
    }
}

fn resume_error_is_terminal(error: &ClientError) -> bool {
    match error {
        ClientError::Timeout(_)
        | ClientError::Disconnected
        | ClientError::Connect(_)
        | ClientError::ServiceNotRunning(_) => false,
        ClientError::Service(error) => !matches!(
            error.kind.as_str(),
            "network"
                | "timeout"
                | "shutting_down"
                | "already_connected"
                | "tailscale_unavailable"
                | "device_not_found"
                | "device_offline"
                | "busy"
        ),
        _ => true,
    }
}

/// Restores a single interrupted view, using only its already chosen target.
/// Each RPC shares the original recovery deadline and no pairing is attempted.
async fn resume_view(
    client: &ControlClient,
    model: &Shared,
    repaint: &Repaint,
    jobs: &Jobs,
    generation: u64,
) {
    let wanted = {
        let model = lock(model);
        if !model.resume_current(generation) {
            return;
        }
        model.view_resume.clone().expect("checked above")
    };
    let attempt = async {
        let existing = {
            let model = lock(model);
            existing_session(&model, &wanted.target).filter(|local_id| {
                model.sessions.iter().any(|session| {
                    session.session.local_id == *local_id
                        && session.session.peer_device_id == wanted.peer_device_id
                })
            })
        };
        let (local_id, created) = if let Some(local_id) = existing {
            (local_id, false)
        } else {
            let timeout = wanted
                .timeout(Instant::now())
                .ok_or(ClientError::Timeout(VIEW_RESUME_WINDOW))?;
            let response = client
                .call(
                    Request::Connect {
                        target: wanted.target.clone(),
                        pairing_code: None,
                    },
                    timeout,
                )
                .await?;
            let Response::Session(session) = response else {
                return Err(ClientError::Unexpected(
                    "unexpected response during view recovery".to_owned(),
                ));
            };
            let local_id = session.session.local_id;
            if session.session.peer_device_id != wanted.peer_device_id
                || session.session.direction != Direction::Outgoing
            {
                // A Tailscale node can host more than one paired TS Remote
                // identity. Never start its screen until it is the identity
                // whose interrupted view the user selected.
                let _ = client
                    .call(Request::Disconnect { local_id }, VIEW_RESUME_RPC)
                    .await;
                return Err(ClientError::Unexpected(
                    "the recovered connection belongs to a different device".to_owned(),
                ));
            }
            {
                let mut model = lock(model);
                model
                    .sessions
                    .retain(|known| known.session.local_id != local_id);
                model.sessions.push(*session);
            }
            (local_id, true)
        };
        if !lock(model).resume_current(generation) {
            if created {
                let _ = client
                    .call(Request::Disconnect { local_id }, VIEW_RESUME_RPC)
                    .await;
            }
            return Ok(None);
        }
        let _ = jobs.send(Job::Reset);
        let timeout = wanted
            .timeout(Instant::now())
            .ok_or(ClientError::Timeout(VIEW_RESUME_WINDOW))?;
        {
            let mut model = lock(model);
            model.desktop_state = None;
            model.security_state = None;
            model.host_devices_state = None;
            model.desktop_target = Some((local_id, wanted.viewing.wanted_display));
        }
        client
            .call(
                wanted
                    .viewing
                    .quality
                    .request(local_id, wanted.viewing.wanted_display),
                timeout,
            )
            .await?;
        Ok::<_, ClientError>(Some(local_id))
    }
    .await;
    let local_id = match attempt {
        Ok(Some(local_id)) => local_id,
        Ok(None) => return,
        Err(error) => {
            let mut model = lock(model);
            if !model.resume_current(generation) {
                model.expire_view_resume(Instant::now());
                return;
            }
            if resume_error_is_terminal(&error) {
                model.cancel_view_resume();
                model.viewing = None;
                model.view_connection = None;
                model.notice = Some(Notice {
                    ok: false,
                    text: format!("View recovery stopped: {}", remote_permission_error(&error)),
                });
            } else if let Some(resume) = &mut model.view_resume {
                resume.in_flight = false;
                resume.next_attempt = Instant::now() + VIEW_RESUME_INTERVAL;
            }
            model.log(format!("View recovery: {error}"));
            drop(model);
            repaint();
            return;
        }
    };
    // The user can change sound or cancel while either RPC is in flight.
    // Compare the latest intent and commit under one lock: a successful
    // earlier check must never let a cancelled capture escape cleanup.
    let mut audio_result = None;
    loop {
        let next_audio = {
            let mut model = lock(model);
            if !model.resume_current(generation) {
                model.expire_view_resume(Instant::now());
                None
            } else {
                let enabled = model.view_resume.as_ref().expect("checked above").audio;
                if let Some((requested, restored)) = audio_result
                    && requested == enabled
                {
                    let mut viewing = wanted.viewing.clone();
                    viewing.local_id = local_id;
                    viewing.displays.clear();
                    viewing.restored_audio = Some(restored);
                    model.viewing = Some(viewing);
                    model.view_connection = model
                        .sessions
                        .iter()
                        .find(|session| session.session.local_id == local_id)
                        .map(|session| {
                            (
                                local_id,
                                session.session.reconnects,
                                session.session.connected_at_unix,
                            )
                        });
                    model.audio_enabled = restored;
                    model.view_resume = None;
                    model.video_stopped_at = None;
                    model.remote_input_warning = None;
                    model.cleanup_view = Some(local_id);
                    model.log("The interrupted remote view was restored.");
                    Some(None)
                } else {
                    Some(Some(enabled))
                }
            }
        };
        match next_audio {
            None => {
                let _ = client
                    .call(Request::StopVideo { local_id }, VIEW_RESUME_RPC)
                    .await;
                repaint();
                return;
            }
            Some(None) => {
                repaint();
                return;
            }
            Some(Some(enabled)) => {
                let result = if let Some(timeout) = wanted.timeout(Instant::now()) {
                    client
                        .call(Request::SetAudio { local_id, enabled }, timeout)
                        .await
                } else {
                    Err(ClientError::Timeout(VIEW_RESUME_WINDOW))
                };
                let restored = match result {
                    Ok(_) => enabled,
                    Err(error) => {
                        lock(model).log(format!(
                            "The picture recovered, but its sound setting could not be restored: {error}"
                        ));
                        false
                    }
                };
                audio_result = Some((enabled, restored));
            }
        }
    }
}

/// What the window sends to the device it controls.
enum Outgoing {
    Input(Vec<InputEvent>),
    Clipboard(String),
    /// Acknowledge only after all previously queued input reached the service.
    Barrier(tokio::sync::oneshot::Sender<()>),
}

impl InputStamp {
    fn current(self, model: &Model, release_only: bool) -> bool {
        let active = self.generation == model.view_generation
            && model
                .viewing
                .as_ref()
                .is_some_and(|view| view.local_id == self.local_id)
            && model.security_view_active(self.local_id);
        // Key/button releases queued just before StopVideo still have to
        // drain for another window sharing this remote stream. They cannot
        // cross the stop barrier or affect a subsequently reopened view.
        let cleaning_up = release_only
            && model.connected
            && model.viewing.is_none()
            && model.cleanup_view == Some(self.local_id);
        active || cleaning_up
    }
}

/// Sends keyboard and mouse events and copied text in the order they were
/// made: text copied here must be on the remote clipboard before the Ctrl+V
/// that follows it.
async fn forward_input(
    client: Arc<ControlClient>,
    model: Shared,
    mut queue: mpsc::UnboundedReceiver<(InputStamp, Outgoing)>,
) {
    while let Some((stamp, outgoing)) = queue.recv().await {
        // A session that just ended is not worth a message.
        match outgoing {
            Outgoing::Input(events) => {
                for chunk in events.chunks(MAX_EVENTS) {
                    let release_only = chunk.iter().all(|event| {
                        matches!(
                            event,
                            InputEvent::Key { down: false, .. }
                                | InputEvent::MouseButton { down: false, .. }
                        )
                    });
                    if !stamp.current(&lock(&model), release_only) {
                        continue;
                    }
                    let request = Request::Input {
                        local_id: stamp.local_id,
                        events: chunk.to_vec(),
                    };
                    let _ = client.call(request, REQUEST_TIMEOUT).await;
                }
            }
            Outgoing::Clipboard(text) => {
                if !stamp.current(&lock(&model), false) {
                    continue;
                }
                let request = Request::Clipboard {
                    local_id: stamp.local_id,
                    text,
                };
                let _ = client.call(request, REQUEST_TIMEOUT).await;
            }
            Outgoing::Barrier(done) => {
                let _ = done.send(());
            }
        }
    }
}

async fn cancel_input(task: &InputTask) {
    let task = task.lock().await.take();
    if let Some(task) = task {
        task.abort();
        let _ = task.await;
    }
}

/// A timed-out barrier must cancel and join the old sender before any stop
/// or reopen can run. ControlClient has no detached request writer: dropping
/// its call also cancels a pending write (and poisons a partial pipe write).
async fn flush_input(
    input: &mpsc::UnboundedSender<(InputStamp, Outgoing)>,
    task: &InputTask,
    timeout: Duration,
) -> bool {
    let (done, waited) = tokio::sync::oneshot::channel();
    let stamp = InputStamp {
        local_id: 0,
        generation: 0,
    };
    if input.send((stamp, Outgoing::Barrier(done))).is_ok()
        && matches!(tokio::time::timeout(timeout, waited).await, Ok(Ok(())))
    {
        return true;
    }
    cancel_input(task).await;
    false
}

/// Voice has its own short, bounded queue: a slow pipe never delays key
/// releases and never builds a backlog of microphone recordings.
async fn forward_microphone(
    client: Arc<ControlClient>,
    model: Arc<Mutex<Model>>,
    mut frames: mpsc::Receiver<(u64, Vec<u8>)>,
) {
    while let Some((local_id, data)) = frames.recv().await {
        let active = {
            let model = lock(&model);
            model.security_view_active(local_id)
                && model
                    .microphone_state
                    .as_ref()
                    .is_some_and(|(id, state)| *id == local_id && state.active_output.is_some())
        };
        if active
            && !data.is_empty()
            && data.len() <= tsremote_protocol::limits::MAX_DATAGRAM_PAYLOAD
        {
            let _ = client
                .call(
                    Request::MicrophoneFrame { local_id, data },
                    Duration::from_secs(1),
                )
                .await;
        }
    }
}

/// Lets queued key releases reach the service before asking it to stop the
/// capture. The deadline also covers an unresponsive request already in flight.
async fn drain_and_stop_view(
    client: &ControlClient,
    input: &mpsc::UnboundedSender<(InputStamp, Outgoing)>,
    task: &InputTask,
    local_id: Option<u64>,
) {
    flush_input(input, task, Duration::from_millis(500)).await;
    if let Some(local_id) = local_id {
        let _ = client
            .call(Request::StopVideo { local_id }, Duration::from_millis(1500))
            .await;
    }
}

async fn execute(
    client: Arc<ControlClient>,
    model: Shared,
    repaint: Repaint,
    jobs: Jobs,
    command: Command,
) {
    let command = match command {
        Command::ResumeView { generation } => {
            resume_view(&client, &model, &repaint, &jobs, generation).await;
            return;
        }
        Command::Control { target, quality } => {
            control(&client, &model, &repaint, &jobs, target, quality).await;
            return;
        }
        Command::StartVideo { local_id, quality } => {
            view(&client, &model, &repaint, &jobs, local_id, quality, None).await;
            return;
        }
        Command::SelectDisplay { local_id, display } => {
            let quality = lock(&model)
                .viewing
                .as_ref()
                .filter(|v| v.local_id == local_id)
                .map(|v| v.quality);
            if let Some(quality) = quality {
                view(
                    &client,
                    &model,
                    &repaint,
                    &jobs,
                    local_id,
                    quality,
                    Some(display),
                )
                .await;
            }
            return;
        }
        Command::StopVideo { local_id } => {
            stop_viewing(&client, &model, &repaint, &jobs, local_id).await;
            return;
        }
        Command::RefreshVideo { local_id } => {
            let wanted = lock(&model)
                .viewing
                .clone()
                .filter(|v| v.local_id == local_id);
            if let Some(wanted) = wanted {
                let label = "Refreshing the remote picture...".to_owned();
                lock(&model).busy.push(label.clone());
                repaint();
                let _ = jobs.send(Job::Reset);
                let result = client
                    .call(
                        wanted.quality.request(local_id, wanted.wanted_display),
                        REQUEST_TIMEOUT,
                    )
                    .await
                    .map(|_| "Fresh picture requested; the session stays connected.".to_owned())
                    .map_err(|e| e.to_string());
                report(&model, &label, result);
                repaint();
            }
            return;
        }
        Command::RequestKeyframe { local_id } => {
            let wanted = {
                let model = lock(&model);
                model.viewing.clone().filter(|view| {
                    view.local_id == local_id && model.security_view_active(local_id)
                })
            };
            if let Some(wanted) = wanted {
                // The decoder already dropped its dependency chain. Keep
                // its wait-for-IDR latch intact while the round trip runs.
                if let Err(error) = client
                    .call(
                        wanted.quality.request(local_id, wanted.wanted_display),
                        REQUEST_TIMEOUT,
                    )
                    .await
                {
                    lock(&model).log(format!("key frame request failed: {error}"));
                }
            }
            return;
        }
        Command::SetAudio { local_id, enabled } => {
            // A refusal arrives as a notice from the remote device.
            let request = Request::SetAudio { local_id, enabled };
            let _ = client.call(request, REQUEST_TIMEOUT).await;
            return;
        }
        Command::ConfigureMicrophone { local_id, command } => {
            if !lock(&model).security_view_active(local_id) {
                return;
            }
            let starting = matches!(command, MicrophoneCommand::Start { .. });
            if starting {
                lock(&model).audio_enabled = false;
                lock(&model).microphone_state = None;
            }
            if let Err(error) = client
                .call(
                    Request::ConfigureMicrophone { local_id, command },
                    REQUEST_TIMEOUT,
                )
                .await
            {
                lock(&model).microphone_state = Some((
                    local_id,
                    MicrophoneState {
                        error: Some(format!("麦克风设置失败：{error}")),
                        ..Default::default()
                    },
                ));
                repaint();
            }
            return;
        }
        Command::ConfigureHostDevices { local_id, request } => {
            let label = "正在请求被控端设备设置…";
            if !lock(&model).security_view_active(local_id) {
                report(
                    &model,
                    label,
                    Err("远控已停止或正在重连，未发送设备设置。".into()),
                );
                repaint();
                return;
            }
            lock(&model).busy.push(label.into());
            let result = client
                .call(
                    Request::ConfigureHostDevices { local_id, request },
                    REQUEST_TIMEOUT,
                )
                .await
                .map(|_| "设备设置已发送，等待被控端确认。".into())
                .map_err(|error| format!("被控端未接受设备设置：{error}"));
            report(&model, label, result);
            repaint();
            return;
        }
        Command::ConfigureHostDisplay { local_id, request } => {
            let label = "正在更改被控端显示屏…";
            if !lock(&model).security_view_active(local_id) {
                return;
            }
            // Adding or removing a virtual monitor changes a device on the
            // controlled computer and reports its own result, exactly like the
            // driver installation does.
            let device_change = match &request.action {
                tsremote_protocol::message::HostDisplayAction::AddVirtual => {
                    Some("正在被控端新增虚拟屏，Windows 会短暂重启显示设备…")
                }
                tsremote_protocol::message::HostDisplayAction::RemoveVirtual { .. } => {
                    Some("正在被控端删除虚拟屏，Windows 会短暂重启显示设备…")
                }
                tsremote_protocol::message::HostDisplayAction::EnsureVirtualMode {
                    width,
                    height,
                } => Some(if *width > 0 && *height > 0 {
                    "正在为被控端虚拟屏添加该分辨率…"
                } else {
                    "正在调整被控端虚拟屏…"
                }),
                _ => None,
            };
            {
                let mut state = lock(&model);
                state.busy.push(label.into());
                if let Some(text) = device_change {
                    state.host_display_pending = Some((local_id, Instant::now(), text.to_owned()));
                    state.notice = Some(Notice {
                        ok: true,
                        text: text.to_owned(),
                    });
                }
            }
            let result = client
                .call(
                    Request::ConfigureHostDisplay { local_id, request },
                    REQUEST_TIMEOUT,
                )
                .await
                .map(|_| "已发送显示屏设置，等待被控端确认。".into())
                .map_err(|error| format!("被控端显示屏设置失败：{error}"));
            if result.is_err() && device_change.is_some() {
                lock(&model).host_display_pending = None;
            }
            report(&model, label, result);
            repaint();
            return;
        }
        Command::InstallVirtualDisplay { local_id } => {
            let label = "正在被控端安装虚拟显示驱动…";
            {
                let mut model = lock(&model);
                if !model.security_view_active(local_id) {
                    model.notice = Some(Notice {
                        ok: false,
                        text: "远控已停止，未向被控端发送安装请求。".into(),
                    });
                    drop(model);
                    repaint();
                    return;
                }
                if model.virtual_display_installing.is_some() {
                    return;
                }
                model.virtual_display_installing = Some(local_id);
                model.virtual_display_install_started = Some(Instant::now());
                model.notice = Some(Notice {
                    ok: true,
                    text: label.into(),
                });
            }
            repaint();
            if let Err(error) = client
                .call(Request::InstallVirtualDisplay { local_id }, REQUEST_TIMEOUT)
                .await
            {
                let mut model = lock(&model);
                model.virtual_display_installing = None;
                model.virtual_display_install_started = None;
                model.notice = Some(Notice {
                    ok: false,
                    text: format!("被控端未接受虚拟屏安装请求：{error}"),
                });
            }
            repaint();
            return;
        }
        Command::ConfigureSecurity {
            local_id,
            lock_on_end,
        } => {
            let label = "正在请求被控端安全设置…";
            if !lock(&model).security_view_active(local_id) {
                report(
                    &model,
                    label,
                    Err("远控已停止或正在重连，未发送安全设置；恢复后请重试。".into()),
                );
                repaint();
                return;
            }
            lock(&model).busy.push(label.to_owned());
            let result = client
                .call(
                    Request::ConfigureSecurity {
                        local_id,
                        lock_on_end,
                    },
                    REQUEST_TIMEOUT,
                )
                .await
                .map(|_| "安全设置已发送，等待被控端确认。".to_owned())
                .map_err(|error| format!("被控端未接受安全设置：{error}"));
            report(&model, label, result);
            repaint();
            return;
        }
        Command::ConfigureDesktop {
            local_id,
            display,
            mode,
            restore_mode,
            prevent_sleep,
        } => {
            let current_view = lock(&model).viewing.as_ref().is_some_and(|v| {
                v.local_id == local_id
                    && (v.wanted_display == display
                        || v.wanted_display
                            == tsremote_protocol::message::VideoRequest::ALL_DISPLAYS)
            });
            if !current_view {
                return;
            }
            let label = "正在请求被控端显示设置…";
            lock(&model).busy.push(label.to_owned());
            repaint();
            let result = client
                .call(
                    Request::ConfigureDesktop {
                        local_id,
                        request: DesktopConfigure {
                            display,
                            mode,
                            restore_mode,
                            prevent_sleep,
                        },
                    },
                    REQUEST_TIMEOUT,
                )
                .await
                .map(|_| "已发送显示设置请求，等待被控端读回实际模式。".to_owned())
                .map_err(|error| {
                    format!("无法更改被控端显示设置，请确认两端后台均为 0.2.5 或更新版本：{error}")
                });
            report(&model, label, result);
            repaint();
            return;
        }
        other => other,
    };
    let (label, request, timeout) = match &command {
        Command::Refresh => {
            let label = "Refreshing devices and sessions...";
            lock(&model).busy.push(label.to_owned());
            repaint();
            let result = refresh_with_cache(&client, &model, true, true)
                .await
                .map(|()| "Devices and sessions refreshed.".to_owned())
                .map_err(|e| e.to_string());
            report(&model, label, result);
            repaint();
            return;
        }
        Command::Connect {
            target,
            pairing_code,
        } => (
            format!("Connecting to {target}..."),
            Request::Connect {
                target: target.clone(),
                pairing_code: pairing_code.clone(),
            },
            CONNECT_TIMEOUT,
        ),
        Command::Disconnect { local_id } => (
            "Disconnecting...".to_owned(),
            Request::Disconnect {
                local_id: *local_id,
            },
            REQUEST_TIMEOUT,
        ),
        Command::SendText { local_id, text } => (
            "Sending...".to_owned(),
            Request::SendText {
                local_id: *local_id,
                text: text.clone(),
            },
            REQUEST_TIMEOUT,
        ),
        Command::Ping { target } => (
            format!("Measuring the connection to {target}..."),
            Request::Ping {
                target: target.clone(),
                count: 5,
            },
            CONNECT_TIMEOUT,
        ),
        Command::StopUserService => (
            "Stopping TS Remote...".to_owned(),
            Request::Shutdown,
            REQUEST_TIMEOUT,
        ),
        // Local commands are handled before they get here.
        Command::StartUserService
        | Command::StartElevatedUserService
        | Command::InstallService { .. }
        | Command::UninstallService
        | Command::Control { .. }
        | Command::StartVideo { .. }
        | Command::StopVideo { .. }
        | Command::RefreshVideo { .. }
        | Command::RequestKeyframe { .. }
        | Command::ResumeView { .. }
        | Command::Input { .. }
        | Command::SelectDisplay { .. }
        | Command::ConfigureDesktop { .. }
        | Command::ConfigureSecurity { .. }
        | Command::ConfigureHostDevices { .. }
        | Command::ConfigureHostDisplay { .. }
        | Command::InstallVirtualDisplay { .. }
        | Command::SetAudio { .. }
        | Command::ConfigureMicrophone { .. }
        | Command::MicrophoneFrame { .. }
        | Command::Clipboard { .. } => {
            return;
        }
        Command::StartPairing => (
            "Enabling pairing...".to_owned(),
            Request::StartPairing,
            REQUEST_TIMEOUT,
        ),
        Command::CancelPairing => (
            "Cancelling pairing...".to_owned(),
            Request::CancelPairing,
            REQUEST_TIMEOUT,
        ),
        Command::Revoke { device } => (
            format!("Revoking {device}..."),
            Request::Revoke {
                device: device.clone(),
            },
            REQUEST_TIMEOUT,
        ),
        Command::SetIncomingAllowed { device, allowed } => (
            "正在更新本机远控授权…".to_owned(),
            Request::SetIncomingAllowed {
                device: device.clone(),
                allowed: *allowed,
            },
            REQUEST_TIMEOUT,
        ),
    };
    lock(&model).busy.push(label.clone());
    repaint();
    let mut result = client.call(request, timeout).await;
    if result.is_ok()
        && let Command::SetIncomingAllowed {
            device,
            allowed: true,
        } = &command
    {
        // An older installed service understands this request but only adds
        // INCOMING_SESSION. Verify the stored grant before promising control.
        result = match client.call(Request::ListTrusted, REQUEST_TIMEOUT).await {
            Ok(Response::Trusted(trusted)) => {
                let mut granted = trusted.iter().any(|entry| {
                    entry.device_id.to_hex() == *device
                        && entry
                            .permissions
                            .contains(tsremote_protocol::Permissions::granted_by_pairing())
                });
                lock(&model).trusted = trusted;
                if !granted
                    && let Ok(Response::Devices(devices)) = client
                        .call(Request::ListDevices { refresh: true }, REQUEST_TIMEOUT)
                        .await
                {
                    granted = devices
                        .iter()
                        .any(|entry| entry.device.stable_id == *device && entry.incoming_allowed);
                    lock(&model).devices = devices;
                }
                if granted {
                    result
                } else {
                    Err(ClientError::Unexpected(
                        "后台尚未授予远控权限。请更新本机后台并重新允许该设备。".to_owned(),
                    ))
                }
            }
            Ok(_) => Err(ClientError::Unexpected(
                "无法确认远控授权，请刷新设备列表后重试。".to_owned(),
            )),
            Err(error) => Err(error),
        };
    }

    let notice = {
        let mut model = lock(&model);
        model.busy.retain(|b| *b != label);
        let notice = match result {
            Ok(Response::Session(view)) => Notice {
                ok: true,
                text: format!(
                    "Connected to {} (session {}).",
                    view.session.peer_name, view.session.local_id
                ),
            },
            Ok(Response::Pairing(started)) => {
                let expires = Instant::now() + Duration::from_secs(started.expires_in_secs);
                model.pairing = Some((started, expires));
                Notice {
                    ok: true,
                    text: "Pairing is enabled; read the code to the other device.".to_owned(),
                }
            }
            Ok(Response::Ping(result)) => Notice {
                ok: true,
                text: format!(
                    "{}: round trip avg {:.2} ms (min {:.2}, max {:.2}), {} of {} heartbeats answered, Tailscale path {}",
                    result.peer_name,
                    result.rtt.avg_micros.unwrap_or(0) as f64 / 1000.0,
                    result.rtt.min_micros.unwrap_or(0) as f64 / 1000.0,
                    result.rtt.max_micros.unwrap_or(0) as f64 / 1000.0,
                    result.heartbeats_acked,
                    result.heartbeats_sent,
                    result.path
                ),
            },
            Ok(Response::Revoked {
                name,
                sessions_closed,
                ..
            }) => Notice {
                ok: true,
                text: format!("Revoked {name}; {sessions_closed} session(s) closed."),
            },
            Ok(Response::TextSent { seq }) => Notice {
                ok: true,
                text: format!("Message #{seq} sent."),
            },
            Ok(_) => {
                if matches!(command, Command::CancelPairing) {
                    model.pairing = None;
                }
                Notice {
                    ok: true,
                    text: match command {
                        Command::SetIncomingAllowed { allowed: true, .. } => {
                            "已允许该设备查看和控制本机。请在控制端重新连接，使新权限生效。"
                                .to_owned()
                        }
                        Command::SetIncomingAllowed { allowed: false, .. } => {
                            "已禁止该设备远控本机。重新检测设备不会自动放行。".to_owned()
                        }
                        _ => "Done.".to_owned(),
                    },
                }
            }
            Err(e) => Notice {
                ok: false,
                text: remote_permission_error(&e),
            },
        };
        model.log(format!(
            "{} {}",
            if notice.ok { "ok:" } else { "failed:" },
            notice.text
        ));
        model.notice = Some(notice.clone());
        notice
    };
    if notice.ok {
        let _ = refresh(&client, &model, true).await;
    }
    repaint();
}

async fn run(
    model: Shared,
    screen: SharedScreen,
    repaint: Repaint,
    mut commands: mpsc::UnboundedReceiver<QueuedCommand>,
    instance: Option<String>,
    (transfers, file_jobs): (Transfers, mpsc::UnboundedReceiver<transfers::Job>),
    sound: remote::SoundPlayback,
) {
    let pipe = control_pipe_name(instance.as_deref());
    // Files are sent on connections of their own.
    tokio::spawn(transfers::worker(pipe.clone(), transfers, file_jobs));
    // Pictures are decoded on a thread of their own.
    let (notes_tx, mut notes) = mpsc::unbounded_channel();
    let watch_screen = screen.clone();
    let jobs = remote::spawn_decoder(screen, repaint.clone(), notes_tx);
    // Playback belongs to this window; its stop gate is shared with the UI.
    loop {
        // ---- connect -------------------------------------------------------
        let connected = async {
            let client = ControlClient::connect(&pipe, Duration::from_secs(3)).await?;
            let events = client.subscribe(REQUEST_TIMEOUT).await?;
            Ok::<_, ClientError>((Arc::new(client), events))
        }
        .await;
        let (client, mut events) = match connected {
            Ok(connected) => connected,
            Err(e) => {
                lock(&model).disconnected(e.to_string());
                repaint();
                // Commands issued while disconnected cannot be carried out.
                let retry = tokio::time::sleep(RETRY_INTERVAL);
                tokio::pin!(retry);
                loop {
                    tokio::select! {
                        () = &mut retry => break,
                        command = commands.recv() => match command.map(|queued| queued.command) {
                            None => return,
                            Some(Command::Refresh) => break,
                            Some(Command::Input { .. } | Command::Clipboard { .. } | Command::MicrophoneFrame { .. }) => {}
                            Some(command) => {
                                if run_local(&model, &repaint, &instance, command).is_some() {
                                    lock(&model).notice = Some(Notice {
                                        ok: false,
                                        text: "TS Remote is not running on this computer.".to_owned(),
                                    });
                                    repaint();
                                }
                            }
                        },
                    }
                }
                continue;
            }
        };
        {
            let mut model = lock(&model);
            model.connected = true;
            model.connection_error = None;
            model.log("connected to the TS Remote service");
        }
        if let Err(e) = refresh(&client, &model, true).await {
            lock(&model).disconnected(e.to_string());
            continue;
        }
        repaint();

        // Pictures of the remote screen go straight to the decoding thread.
        let video_task = client.take_video().await.map(|mut video| {
            let jobs = jobs.clone();
            let model = model.clone();
            tokio::spawn(async move {
                while let Some(delivery) = video.recv().await {
                    let (local_id, job) = match delivery {
                        tsremote_ipc::media::VideoDelivery::Picture(local_id, frame) => {
                            (local_id, Job::Picture(local_id, frame))
                        }
                        tsremote_ipc::media::VideoDelivery::Recover(local_id) => {
                            (local_id, Job::Recover(local_id))
                        }
                    };
                    // A control reply can overtake queued video. Hold the view
                    // intent lock through enqueueing so Stop/Disconnect cannot
                    // revive a decoder with pictures from the view just closed.
                    let model = lock(&model);
                    if !model.security_view_active(local_id) {
                        continue;
                    }
                    if jobs.send(job).is_err() {
                        break;
                    }
                }
            })
        });
        let sound_task = client.take_audio().await.map(|mut frames| {
            let (model, sound) = (model.clone(), sound.clone());
            tokio::spawn(async move {
                while let Some((local_id, _, data)) = frames.recv().await {
                    let model = lock(&model);
                    let viewed = model.audio_enabled
                        && model.security_view_active(local_id)
                        && model
                            .viewing
                            .as_ref()
                            .is_some_and(|view| view.local_id == local_id);
                    if !viewed {
                        sound.reset();
                        continue;
                    }
                    sound.set_enabled(true);
                    if sound.send(SoundJob::Frame(data)).is_err() {
                        break;
                    }
                }
            })
        });
        let clipboard_task = client.take_clipboard().await.map(|mut copied| {
            let (model, repaint) = (model.clone(), repaint.clone());
            tokio::spawn(async move {
                while let Some((local_id, text)) = copied.recv().await {
                    let mut model = lock(&model);
                    if model
                        .viewing
                        .as_ref()
                        .is_some_and(|v| v.local_id == local_id)
                    {
                        model.remote_clipboard = Some(text);
                        drop(model);
                        repaint();
                    }
                }
            })
        });
        let (input_tx, input_rx) = mpsc::unbounded_channel();
        let input_task: InputTask = Arc::new(tokio::sync::Mutex::new(Some(tokio::spawn(
            forward_input(client.clone(), model.clone(), input_rx),
        ))));
        let (microphone_tx, microphone_rx) = mpsc::channel(8);
        let microphone_task = tokio::spawn(forward_microphone(
            client.clone(),
            model.clone(),
            microphone_rx,
        ));
        // Video changes are ordered: an old quality request must never win
        // merely because it completed after a newer user selection.
        let (video_commands, mut video_receiver) = mpsc::unbounded_channel();
        let (video_client, video_model, video_repaint, video_jobs) =
            (client.clone(), model.clone(), repaint.clone(), jobs.clone());
        let ordered_input = input_tx.clone();
        let ordered_input_task = input_task.clone();
        let (poll_errors, mut failed_polls) = mpsc::unbounded_channel();
        let input_errors = poll_errors.clone();
        let video_control_task = tokio::spawn(async move {
            while let Some(command) = video_receiver.recv().await {
                if matches!(
                    command,
                    Command::StopVideo { .. }
                        | Command::SelectDisplay { .. }
                        | Command::ConfigureDesktop { .. }
                ) && !flush_input(&ordered_input, &ordered_input_task, Duration::from_secs(3))
                    .await
                {
                    let _ = input_errors.send(
                        "remote input did not drain; reconnecting before another view can start"
                            .to_owned(),
                    );
                    break;
                }
                execute(
                    video_client.clone(),
                    video_model.clone(),
                    video_repaint.clone(),
                    video_jobs.clone(),
                    command,
                )
                .await;
            }
        });
        let mut background = tokio::task::JoinSet::new();
        let refresh_busy = Arc::new(AtomicBool::new(false));
        let manual_refresh_busy = Arc::new(AtomicBool::new(false));
        let mut recovery = RecoveryWatch::default();
        let mut keyframes = KeyframeRecovery::default();
        let mut closing = false;

        // ---- serve ---------------------------------------------------------
        let mut ticker = tokio::time::interval(REFRESH_INTERVAL);
        let mut tick = 0u32;
        let mut states = HashMap::new();
        let reason = loop {
            let keyframe_deadline = keyframes.deadline();
            tokio::select! {
                event = events.recv() => match event {
                    None => break "the TS Remote service closed the connection".to_owned(),
                    Some(event) => {
                        if let Some(line) = describe_event(&event, &mut states) {
                            lock(&model).log(line);
                        }
                        if matches!(event, Event::PairingChanged { active: false }) {
                            lock(&model).pairing = None;
                        }
                        match &event {
                            Event::Session(SessionEvent::Updated { session }) => {
                                let mut model = lock(&model);
                                let was_viewed = model.viewing.as_ref().is_some_and(|viewing| viewing.local_id == session.local_id);
                                if model.session_updated(session, Instant::now()) {
                                    let _ = video_commands.send(Command::RefreshVideo { local_id: session.local_id });
                                    if model.audio_enabled {
                                        let _ = video_commands.send(Command::SetAudio { local_id: session.local_id, enabled: true });
                                    }
                                }
                                if was_viewed && session.state.is_closed() {
                                    let _ = jobs.send(Job::Reset);
                                }
                            }
                            Event::Session(SessionEvent::VideoStopped { local_id }) => {
                                let mut model = lock(&model);
                                if model.viewing.as_ref().is_some_and(|v| v.local_id == *local_id) {
                                    // Link teardown sends VideoStopped before its
                                    // following Reconnecting/Closed state. Wait for
                                    // that state before discarding the user's view.
                                    model.video_stopped_at = Some(Instant::now());
                                    model.security_state = None;
                                    model.host_devices_state = None;
                                    model.microphone_state = None;
                                    let _ = jobs.send(Job::Reset);
                                }
                            }
                            Event::Session(SessionEvent::ScreenInfo { local_id, info }) => {
                                lock(&model).screen_report(*local_id, info);
                            }
                            Event::Session(SessionEvent::DesktopState { local_id, state }) => {
                                // The first report can beat the StartVideo RPC reply.
                                lock(&model).desktop_report(*local_id, state);
                            }
                            Event::Session(SessionEvent::SecurityState { local_id, state }) => {
                                lock(&model).security_report(*local_id, *state);
                            }
                            Event::Session(SessionEvent::HostDevicesState { local_id, state }) => {
                                let mut model = lock(&model);
                                if model.security_view_active(*local_id) {
                                    model.host_devices_state = Some((*local_id, state.clone()));
                                }
                            }
                            Event::Session(SessionEvent::HostDisplayState { local_id, state }) => {
                                lock(&model).host_display_report(*local_id, state);
                            }
                            Event::Session(SessionEvent::VirtualDisplayInstallResult { local_id, result }) => {
                                let mut model = lock(&model);
                                let pending = model.host_display_pending.as_ref().is_some_and(|(id, _, _)| *id == *local_id);
                                if model.virtual_display_installing == Some(*local_id) || pending {
                                    model.virtual_display_installing = None;
                                    model.virtual_display_install_started = None;
                                    model.host_display_pending = None;
                                    model.notice = Some(Notice { ok: result.ok, text: format!("被控端虚拟屏：{}", result.reason) });
                                }
                            }
                            Event::Session(SessionEvent::MicrophoneState { local_id, state }) => {
                                let mut model = lock(&model);
                                if model.viewing.as_ref().is_some_and(|view| view.local_id == *local_id) {
                                    model.microphone_state = Some((*local_id, state.clone()));
                                }
                            }
                            Event::Session(SessionEvent::Notice { local_id, message }) => {
                                let mut model = lock(&model);
                                if !model.input_notice(*local_id, message) {
                                    model.notice = Some(Notice { ok: false, text: message.clone() });
                                }
                            }
                            Event::InputStatus { blocked, reason } => {
                                lock(&model).input_warning = if *blocked {
                                    Some(reason.clone().unwrap_or_else(|| "Windows is blocking input on this computer.".to_owned()))
                                } else { None };
                            }
                            _ => {}
                        }
                        let state = lock(&model);
                        if !state.viewing.as_ref().is_some_and(|view| state.audio_enabled && state.security_view_active(view.local_id)) { sound.reset(); }
                    }
                },
                _ = ticker.tick() => {
                    tick = tick.wrapping_add(1);
                    if !manual_refresh_busy.load(Ordering::Acquire)
                        && let Some(lease) = RefreshLease::acquire(&refresh_busy) {
                        let (client, model, repaint, errors) =
                            (client.clone(), model.clone(), repaint.clone(), poll_errors.clone());
                        let full = tick.is_multiple_of(FULL_REFRESH_EVERY);
                        background.spawn(async move {
                            let _lease = lease;
                            if let Err(error) = refresh(&client, &model, full).await {
                                let _ = errors.send(error.to_string());
                            }
                            repaint();
                        });
                    }
                    // Polls are a fallback when an event was missed during a
                    // pipe reconnection. Only a known Closed state ends a view.
                    let mut state = lock(&model);
                    if state.virtual_display_install_started.is_some_and(|at| at.elapsed() > Duration::from_secs(185)) {
                        state.virtual_display_install_started = None;
                        state.virtual_display_installing = None;
                        state.notice = Some(Notice { ok: false, text: "被控端尚未报告虚拟屏安装结果，请在被控端核对安装日志后重试。".into() });
                    }
                    if state.host_display_pending.as_ref().is_some_and(|(_, at, _)| at.elapsed() > Duration::from_secs(90)) {
                        state.host_display_pending = None;
                        state.notice = Some(Notice { ok: false, text: "被控端没有报告虚拟屏操作结果。请在被控端设备管理器检查虚拟显示设备，或在被控端运行解压目录里的 virtual-display-monitors.ps1 查看原因。".into() });
                    }
                    let session = state.viewing.as_ref().and_then(|viewing| {
                        state.sessions.iter().find(|session| session.session.local_id == viewing.local_id)
                            .map(|session| session.session.clone())
                    });
                    if let Some(session) = session {
                        if state.session_updated(&session, Instant::now()) {
                            let _ = video_commands.send(Command::RefreshVideo { local_id: session.local_id });
                            if state.audio_enabled {
                                let _ = video_commands.send(Command::SetAudio { local_id: session.local_id, enabled: true });
                            }
                        }
                        if state.video_stopped_at.is_some_and(|at| at.elapsed() >= VIDEO_STOP_GRACE)
                            && session.state.is_active() && state.view_resume.is_none()
                        {
                            state.cancel_view_resume();
                            state.viewing = None;
                            state.security_state = None;
                            state.desktop_target = None;
                            state.view_connection = None;
                            state.log("The remote device stopped sharing its screen.");
                            let _ = jobs.send(Job::Reset);
                        }
                    }
                    state.expire_view_resume(Instant::now());
                    if state.auto_recover && let Some(resume) = &mut state.view_resume
                        && resume.claim(Instant::now())
                    {
                        let _ = video_commands.send(Command::ResumeView { generation: resume.generation });
                    }
                    let viewed = state.viewing.as_ref().filter(|viewing| state.view_resume.is_none()
                        && state.sessions.iter().any(|session| session.session.local_id == viewing.local_id && session.session.state.is_active()))
                        .map(|v| v.local_id);
                    drop(state);
                    let last_frame = remote::lock_screen(&watch_screen).as_ref()
                        .filter(|screen| Some(screen.local_id) == viewed)
                        .map(|screen| screen.last_frame_at);
                    if lock(&model).auto_recover && recovery.needs_refresh(viewed, last_frame, Instant::now())
                        && let Some(local_id) = viewed
                    {
                        lock(&model).log("No new picture for 8 seconds; requesting a fresh independent frame.");
                        let _ = video_commands.send(Command::RefreshVideo { local_id });
                    }
                },
                Some(reason) = failed_polls.recv() => break reason,
                Some(result) = background.join_next(), if !background.is_empty() => {
                    if let Err(error) = result {
                        lock(&model).log(format!("background operation ended: {error}"));
                    }
                },
                Some(DecodeNote::NeedKeyframe(local_id)) = notes.recv() => {
                    let active = KeyframeRecovery::current_view(&lock(&model));
                    keyframes.note(local_id, active, Instant::now());
                    continue;
                },
                () = wait_for_keyframe_deadline(keyframe_deadline) => {
                    let active = KeyframeRecovery::current_view(&lock(&model));
                    if let Some(local_id) = keyframes.take_due(active, Instant::now()) {
                        // The serial worker resolves the latest quality/display
                        // when this runs, after earlier user changes have applied.
                        let _ = video_commands.send(Command::RequestKeyframe { local_id });
                    }
                    continue;
                },
                command = commands.recv() => match command {
                    None => {
                        closing = true;
                        break "window closed".to_owned();
                    },
                    Some(QueuedCommand { command: Command::Input { local_id, events }, generation }) => {
                        let _ = input_tx.send((InputStamp { local_id, generation }, Outgoing::Input(events)));
                        continue;
                    }
                    Some(QueuedCommand { command: Command::Clipboard { local_id, text }, generation }) => {
                        let _ = input_tx.send((InputStamp { local_id, generation }, Outgoing::Clipboard(text)));
                        continue;
                    }
                    Some(QueuedCommand { command: Command::MicrophoneFrame { local_id, data }, .. }) => {
                        let _ = microphone_tx.try_send((local_id, data));
                        continue;
                    }
                    Some(QueuedCommand { command: command @ (Command::StartVideo { .. } | Command::StopVideo { .. }
                        | Command::RefreshVideo { .. } | Command::RequestKeyframe { .. } | Command::SelectDisplay { .. }
                        | Command::Control { .. } | Command::SetAudio { .. } | Command::ConfigureMicrophone { .. } | Command::ConfigureDesktop { .. } | Command::ConfigureSecurity { .. } | Command::ConfigureHostDevices { .. } | Command::ConfigureHostDisplay { .. } | Command::InstallVirtualDisplay { .. }), .. }) => {
                        let _ = video_commands.send(command);
                    }
                    Some(QueuedCommand { command: Command::Refresh, .. }) => {
                        if let Some(local_id) = lock(&model).viewing.as_ref().map(|v| v.local_id) {
                            let _ = video_commands.send(Command::RefreshVideo { local_id });
                        }
                        if let Some(lease) = RefreshLease::acquire(&manual_refresh_busy) {
                            let (client, model, repaint, jobs) =
                                (client.clone(), model.clone(), repaint.clone(), jobs.clone());
                            background.spawn(async move {
                                let _lease = lease;
                                execute(client, model, repaint, jobs, Command::Refresh).await;
                            });
                        } else {
                            lock(&model).notice = Some(Notice {
                                ok: true, text: "Device refresh is already running; a fresh picture was requested.".to_owned(),
                            });
                        }
                    }
                    Some(QueuedCommand { command, .. }) => {
                        if let Some(command) = run_local(&model, &repaint, &instance, command) {
                            background.spawn(execute(
                                client.clone(),
                                model.clone(),
                                repaint.clone(),
                                jobs.clone(),
                                command,
                            ));
                        }
                    }
                },
            }
            repaint();
        };
        if let Some(task) = sound_task.as_ref() {
            task.abort();
        }
        sound.reset();
        if closing {
            let viewed = {
                let mut model = lock(&model);
                let viewed = model
                    .cleanup_view
                    .or_else(|| model.viewing.as_ref().map(|viewing| viewing.local_id));
                model.cancel_view_resume();
                viewed
            };
            // Prevent an older queued view request from restarting capture
            // after the final StopVideo. Server-side pipe teardown is a
            // second safety net if this connection is no longer writable.
            video_control_task.abort();
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                drain_and_stop_view(&client, &input_tx, &input_task, viewed),
            )
            .await;
            if let Some(local_id) = viewed {
                let _ = tokio::time::timeout(
                    Duration::from_millis(1500),
                    client.call(
                        Request::Disconnect { local_id },
                        Duration::from_millis(1500),
                    ),
                )
                .await;
            }
        }
        cancel_input(&input_task).await;
        microphone_task.abort();
        video_control_task.abort();
        background.abort_all();
        for task in [video_task, clipboard_task, sound_task]
            .into_iter()
            .flatten()
        {
            task.abort();
        }
        let _ = sound.send(SoundJob::Reset);
        let _ = jobs.send(Job::Reset);
        lock(&model).disconnected(reason);
        repaint();
        if closing {
            return;
        }
        tokio::time::sleep(RETRY_INTERVAL).await;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

    use tsremote_core::config::BindMode;
    use tsremote_core::{AppPaths, Config, DataScope};
    use tsremote_service::{Daemon, DaemonOptions, RunMode};

    use super::*;

    #[tokio::test]
    async fn a_second_keyframe_note_is_sent_after_the_throttle_without_another_note() {
        let view = Some((7, 3));
        let mut recovery = KeyframeRecovery::default();
        let now = Instant::now();
        recovery.note(7, view, now);
        assert_eq!(recovery.take_due(view, now), Some(7));
        recovery.note(7, view, now + Duration::from_millis(10));
        let due = recovery
            .deadline()
            .expect("the throttled note must remain pending");
        assert_eq!(due, now + KEYFRAME_RECOVERY_INTERVAL);
        recovery.note(7, view, now + Duration::from_millis(20));
        assert_eq!(
            recovery.deadline(),
            Some(due),
            "more notes must not extend the wait"
        );
        assert_eq!(
            recovery.take_due(view, now + Duration::from_millis(249)),
            None
        );
        tokio::time::timeout(
            Duration::from_millis(750),
            wait_for_keyframe_deadline(recovery.deadline()),
        )
        .await
        .unwrap();
        assert_eq!(
            recovery.take_due(view, Instant::now()),
            Some(7),
            "the delayed request was lost"
        );
        assert!(recovery.deadline().is_none());
    }

    #[test]
    fn a_pending_keyframe_cannot_cross_a_stop_or_view_generation() {
        let mut recovery = KeyframeRecovery::default();
        let now = Instant::now();
        recovery.note(7, Some((7, 1)), now);
        assert_eq!(recovery.take_due(None, now), None);
        recovery.note(7, Some((7, 1)), now);
        assert_eq!(recovery.take_due(Some((7, 2)), now), None);
        recovery.note(7, Some((8, 2)), now);
        assert!(recovery.deadline().is_none());
        recovery.note(8, Some((8, 2)), now);
        assert_eq!(recovery.take_due(Some((8, 2)), now), Some(8));
    }

    #[test]
    fn desktop_reports_follow_only_the_pending_view_and_display() {
        let mode = DesktopMode {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
        };
        let mut state = DesktopState {
            display: 1,
            current: mode,
            supported: vec![mode],
            changed: false,
            prevent_sleep: true,
        };
        let mut model = Model {
            desktop_target: Some((7, 1)),
            ..Model::default()
        };
        // Initial settings may arrive before viewing is committed.
        model.desktop_report(7, &state);
        assert_eq!(model.desktop_state, Some((7, state.clone())));
        state.prevent_sleep = false;
        model.desktop_report(8, &state);
        assert!(model.desktop_state.as_ref().unwrap().1.prevent_sleep);
        state.display = 0;
        model.desktop_report(7, &state);
        assert_eq!(model.desktop_state.as_ref().unwrap().1.display, 1);
        model.disconnected("test".into());
        state.display = 1;
        model.desktop_report(7, &state);
        assert!(model.desktop_state.is_none());
    }

    fn viewed_model() -> (Model, SessionInfo) {
        let session = SessionInfo {
            local_id: 7,
            session_id: tsremote_core::SessionId::from_bytes([1; 16]),
            direction: Direction::Outgoing,
            purpose: "interactive".to_owned(),
            peer_device_id: tsremote_core::DeviceId::from_bytes([7; 32]),
            peer_name: "chosen-device".to_owned(),
            peer_app_version: "test".to_owned(),
            remote_addr: Some("127.0.0.1:50391".parse().unwrap()),
            state: SessionState::Active,
            created_at_unix: 1,
            connected_at_unix: Some(1),
            resumed: false,
            reconnects: 0,
            rtt: Default::default(),
            quic_rtt_micros: 0,
            heartbeats_sent: 0,
            heartbeats_acked: 0,
            probes_sent: 0,
            probes_acked: 0,
            texts_sent: 0,
            texts_received: 0,
            permissions: tsremote_protocol::Permissions::granted_by_pairing(),
            tailscale_node_id: Some("node-chosen".to_owned()),
            tailscale_node_name: None,
        };
        let model = Model {
            auto_recover: true,
            audio_enabled: true,
            connected: true,
            viewing: Some(Viewing {
                local_id: 7,
                peer: session.peer_name.clone(),
                quality: Quality {
                    max_width: 0,
                    fps: 24,
                    bitrate_kbps: 8000,
                },
                wanted_display: 1,
                displays: Vec::new(),
                display: 1,
                cursor: 0,
                restored_audio: None,
            }),
            view_connection: Some((7, 0, Some(1))),
            cleanup_view: Some(7),
            sessions: vec![SessionView {
                session: session.clone(),
                path: Default::default(),
            }],
            ..Model::default()
        };
        (model, session)
    }

    #[test]
    fn host_display_transitions_keep_quality_requests_on_the_reported_capture_target() {
        let (mut model, _) = viewed_model();
        model.desktop_target = Some((7, 255));
        model.viewing.as_mut().unwrap().wanted_display = 255;
        let mut state = HostDisplayState {
            targets: vec![tsremote_protocol::message::HostDisplayTarget {
                device: "DISPLAY2".into(),
                name: "virtual".into(),
                active: true,
                is_virtual: true,
                scale_percent: None,
                index: Some(1),
                left: 1920,
                top: 0,
                width: 1920,
                height: 1080,
            }],
            only_virtual: true,
            virtual_limit: 4,
        };
        model.host_display_report(7, &state);
        model.screen_report(
            7,
            &tsremote_protocol::message::ScreenInfo {
                display: 1,
                displays: vec![],
                cursor: 0,
            },
        );
        assert_eq!(model.viewing.as_ref().unwrap().wanted_display, 1);
        assert_eq!(model.desktop_target, Some((7, 1)));
        state.only_virtual = false;
        model.host_display_report(7, &state);
        model.screen_report(
            7,
            &tsremote_protocol::message::ScreenInfo {
                display: 255,
                displays: vec![],
                cursor: 0,
            },
        );
        assert_eq!(model.viewing.as_ref().unwrap().wanted_display, 255);
        // A later explicit physical-screen selection can also leave only-virtual mode.
        state.only_virtual = true;
        model.host_display_report(7, &state);
        model.screen_report(
            7,
            &tsremote_protocol::message::ScreenInfo {
                display: 1,
                displays: vec![],
                cursor: 0,
            },
        );
        state.only_virtual = false;
        model.host_display_report(7, &state);
        model.screen_report(
            7,
            &tsremote_protocol::message::ScreenInfo {
                display: 0,
                displays: vec![],
                cursor: 0,
            },
        );
        assert_eq!(model.viewing.as_ref().unwrap().wanted_display, 0);
        model.disconnected("lost".into());
        assert!(model.host_display_state.is_none());
        assert!(model.desktop_states.is_empty());
        model.host_display_report(7, &state);
        assert!(model.host_display_state.is_none());
    }

    #[test]
    fn view_recovery_is_single_flight_rate_limited_and_has_one_deadline() {
        let (mut model, _) = viewed_model();
        let now = Instant::now();
        model.remember_view(None, now);
        model.remember_view(None, now + Duration::from_secs(20));
        let resume = model.view_resume.as_mut().unwrap();
        assert_eq!(resume.target, "node-chosen");
        assert_eq!(resume.deadline, now + VIEW_RESUME_WINDOW);
        assert!(resume.claim(now));
        assert!(!resume.claim(now + Duration::from_secs(30)));
        resume.in_flight = false;
        assert!(!resume.claim(now + Duration::from_secs(2)));
        assert!(resume.claim(now + VIEW_RESUME_INTERVAL));
        model.expire_view_resume(now + VIEW_RESUME_WINDOW);
        assert!(model.view_resume.is_none());
        assert!(model.viewing.is_none());
        model.disconnected("still unavailable".to_owned());
        assert!(
            model.view_resume.is_none(),
            "a failed reconnect extended its deadline"
        );
    }

    #[test]
    fn security_reports_require_the_active_pending_view_even_before_rpc_commit() {
        let (mut model, _) = viewed_model();
        model.viewing = None;
        model.desktop_target = Some((7, 1));
        let enabled = SecurityState { lock_on_end: true };
        model.security_report(8, enabled);
        assert!(model.security_state.is_none());
        model.security_report(7, enabled);
        assert_eq!(model.security_state, Some((7, enabled)));
        model.video_stopped_at = Some(Instant::now());
        model.security_state = None;
        model.security_report(7, enabled);
        assert!(
            model.security_state.is_none(),
            "a delayed report revived a stopped view"
        );
        model.video_stopped_at = None;
        model.desktop_target = Some((8, 0));
        model.security_report(7, enabled);
        assert!(
            model.security_state.is_none(),
            "a previous controller's report replaced the pending target"
        );
    }

    #[test]
    fn security_policy_expires_on_disconnect_and_reconnect_but_not_regular_polling() {
        let (mut model, mut session) = viewed_model();
        model.desktop_target = Some((7, 1));
        model.security_report(7, SecurityState { lock_on_end: true });
        assert!(!model.session_updated(&session, Instant::now()));
        assert!(model.security_state.unwrap().1.lock_on_end);
        session.state = SessionState::Reconnecting {
            attempt: 1,
            retry_in_ms: 0,
        };
        model.session_updated(&session, Instant::now());
        assert!(model.security_state.is_none());
        model.security_report(7, SecurityState { lock_on_end: true });
        assert!(
            model.security_state.is_none(),
            "a retained reconnect intent accepted stale security state"
        );
        session.state = SessionState::Active;
        session.reconnects += 1;
        assert!(model.session_updated(&session, Instant::now()));
        model.security_report(7, SecurityState { lock_on_end: false });
        assert_eq!(
            model.security_state,
            Some((7, SecurityState { lock_on_end: false }))
        );
        model.disconnected("pipe restarted".into());
        assert!(model.security_state.is_none());
        model.security_report(7, SecurityState { lock_on_end: true });
        assert!(model.security_state.is_none());
    }

    #[test]
    fn incoming_sessions_cannot_supply_the_viewer_security_policy() {
        let (mut model, _) = viewed_model();
        model.desktop_target = Some((7, 1));
        model.sessions[0].session.direction = Direction::Incoming;
        model.security_report(7, SecurityState { lock_on_end: true });
        assert!(model.security_state.is_none());
    }

    #[test]
    fn only_shutdown_or_local_pipe_loss_preserves_a_view_intent() {
        for kind in [
            FailureKind::Revoked,
            FailureKind::PermissionDenied,
            FailureKind::NotPaired,
            FailureKind::ClosedByUser,
        ] {
            let (mut model, mut session) = viewed_model();
            session.state = SessionState::Closed {
                reason: tsremote_session::SessionError::new(kind, "ended"),
            };
            assert!(!model.session_updated(&session, Instant::now()));
            assert!(model.view_resume.is_none());
            assert!(model.viewing.is_none());
        }
        let (mut model, mut session) = viewed_model();
        session.state = SessionState::Closed {
            reason: tsremote_session::SessionError::new(FailureKind::ShuttingDown, "restarting"),
        };
        model.session_updated(&session, Instant::now());
        assert!(model.view_resume.is_some());
        assert_eq!(
            existing_session(&model, "node-chosen"),
            None,
            "a shutdown event must invalidate the cached Active session"
        );
        let (mut model, _) = viewed_model();
        model.disconnected("pipe closed".to_owned());
        assert!(model.view_resume.is_some());
        assert!(
            model.viewing.is_none(),
            "an obsolete local id can be reused by the restarted daemon"
        );
        let (mut model, _) = viewed_model();
        model.auto_recover = false;
        model.disconnected("pipe closed".to_owned());
        assert!(model.view_resume.is_none());
    }

    #[test]
    fn a_resumed_session_requests_exactly_one_fresh_picture() {
        let (mut model, mut session) = viewed_model();
        model.video_stopped_at = Some(Instant::now());
        session.state = SessionState::Reconnecting {
            attempt: 1,
            retry_in_ms: 0,
        };
        assert!(!model.session_updated(&session, Instant::now()));
        assert!(model.viewing.is_some());
        assert!(model.video_stopped_at.is_none());
        session.state = SessionState::Active;
        session.reconnects = 1;
        session.connected_at_unix = Some(2);
        assert!(model.session_updated(&session, Instant::now()));
        assert!(!model.session_updated(&session, Instant::now()));
        model.auto_recover = false;
        session.reconnects = 2;
        assert!(!model.session_updated(&session, Instant::now()));
    }

    #[test]
    fn remote_input_notices_are_scoped_to_the_current_view() {
        let (mut model, _) = viewed_model();
        model.input_warning = Some("local warning".to_owned());
        assert!(model.input_notice(8, "[input-blocked] unrelated"));
        assert!(model.remote_input_warning.is_none());
        assert!(model.input_notice(7, "[input-blocked] Windows denied input"));
        assert_eq!(
            model.remote_input_warning.as_deref(),
            Some("Windows denied input")
        );
        assert!(model.input_notice(8, "[input-ready]"));
        assert!(model.remote_input_warning.is_some());
        assert!(model.input_notice(7, "[input-ready]"));
        assert!(model.remote_input_warning.is_none());
        assert_eq!(model.input_warning.as_deref(), Some("local warning"));
        assert!(!model.input_notice(7, "an ordinary session notice"));
    }

    #[test]
    fn explicit_stop_cancels_pending_recovery_before_it_is_dispatched() {
        for command in [
            Command::StopVideo { local_id: 7 },
            Command::Disconnect { local_id: 7 },
            Command::StopUserService,
            Command::Revoke {
                device: tsremote_core::DeviceId::from_bytes([7; 32]).to_hex(),
            },
        ] {
            let (mut model, _) = viewed_model();
            model.remember_view(None, Instant::now());
            let generation = model.view_generation;
            model.remote_input_warning = Some("blocked".to_owned());
            let model = Arc::new(Mutex::new(model));
            let (commands, _receiver) = mpsc::unbounded_channel();
            let (transfers, _) = Transfers::new(Arc::new(|| {}));
            let backend = Backend {
                model: model.clone(),
                screen: SharedScreen::default(),
                commands,
                transfers,
                volume: Arc::new(AtomicU32::new(1.0_f32.to_bits())),
                playback: remote::spawn_sound(Arc::new(AtomicU32::new(1.0_f32.to_bits()))),
            };
            backend.playback.set_enabled(true);
            backend.send(command);
            assert!(
                !backend.playback.enabled(),
                "an explicit exit must close local playback before remote cleanup is dispatched"
            );
            let mut model = lock(&model);
            assert!(!model.resume_current(generation));
            assert!(model.viewing.is_none());
            assert!(model.remote_input_warning.is_none());
            model.disconnected("pipe closed after the explicit action".to_owned());
            assert!(model.view_resume.is_none());
        }
    }

    #[test]
    fn view_recovery_retries_only_transient_service_failures() {
        use tsremote_ipc::control::IpcError;
        for kind in [
            "permission_denied",
            "access_denied",
            "not_paired",
            "revoked",
            "auth_failed",
            "identity_mismatch",
            "tailscale_identity",
            "closed_by_user",
            "unsupported_version",
        ] {
            assert!(
                resume_error_is_terminal(&ClientError::Service(IpcError::new(kind, "refused"))),
                "{kind}"
            );
        }
        for kind in [
            "network",
            "timeout",
            "shutting_down",
            "already_connected",
            "tailscale_unavailable",
            "device_not_found",
            "device_offline",
            "busy",
        ] {
            assert!(
                !resume_error_is_terminal(&ClientError::Service(IpcError::new(
                    kind,
                    "temporarily unavailable"
                ))),
                "{kind}"
            );
        }
    }

    async fn connected_control() -> (
        ControlClient,
        tokio::net::windows::named_pipe::NamedPipeServer,
    ) {
        use tsremote_platform::pipe::{PipeAccess, PipeListener};
        let name = format!(r"\\.\pipe\tsremote-{}", unique_instance());
        let access = PipeAccess::User(tsremote_platform::security::current_user_sid().unwrap());
        let mut listener = PipeListener::new(&name, &access, 1).unwrap();
        let server = listener.create().unwrap();
        let (client, connected) = tokio::join!(
            ControlClient::connect(&name, Duration::from_secs(2)),
            server.connect()
        );
        connected.unwrap();
        (client.unwrap(), server)
    }

    #[tokio::test]
    async fn a_delayed_keyframe_uses_the_latest_view_quality_and_skips_a_stopped_view() {
        use tsremote_ipc::codec::{MessageReader, MessageWriter};
        use tsremote_ipc::control::{ClientMessage, ServerMessage};
        let (client, server) = connected_control().await;
        let client = Arc::new(client);
        let (mut initial, _) = viewed_model();
        initial.desktop_target = Some((7, 1));
        let latest = Quality {
            max_width: 2560,
            fps: 60,
            bitrate_kbps: 24_000,
        };
        initial.viewing.as_mut().unwrap().quality = latest;
        initial.viewing.as_mut().unwrap().wanted_display = 2;
        initial.desktop_target = Some((7, 2));
        let model = Arc::new(Mutex::new(initial));
        let repaint: Repaint = Arc::new(|| {});
        let (notes, _) = mpsc::unbounded_channel();
        let jobs = remote::spawn_decoder(SharedScreen::default(), repaint.clone(), notes);
        let (read, write) = tokio::io::split(server);
        let mut reader = MessageReader::new(read);
        let mut writer = MessageWriter::new(write);
        let serve = async {
            let message: ClientMessage = reader.read().await.unwrap();
            assert_eq!(message.request, latest.request(7, 2));
            writer
                .write(&ServerMessage::reply(message.id, Ok(Response::Ok)))
                .await
                .unwrap();
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(
                serve,
                execute(
                    client.clone(),
                    model.clone(),
                    repaint.clone(),
                    jobs.clone(),
                    Command::RequestKeyframe { local_id: 7 }
                )
            );
        })
        .await
        .unwrap();
        lock(&model).desktop_target = None;
        tokio::time::timeout(
            Duration::from_millis(250),
            execute(
                client,
                model,
                repaint,
                jobs,
                Command::RequestKeyframe { local_id: 7 },
            ),
        )
        .await
        .expect("a stale recovery request reached the pipe");
    }

    #[tokio::test]
    async fn custom_quality_changes_reach_the_service_and_replace_the_active_view_settings() {
        use tsremote_ipc::codec::{MessageReader, MessageWriter};
        use tsremote_ipc::control::{ClientMessage, ServerMessage};
        let (client, server) = connected_control().await;
        let client = Arc::new(client);
        let (mut initial, _) = viewed_model();
        initial.desktop_target = Some((7, 1));
        let model = Arc::new(Mutex::new(initial));
        let repaint: Repaint = Arc::new(|| {});
        let (notes, _) = mpsc::unbounded_channel();
        let jobs = remote::spawn_decoder(SharedScreen::default(), repaint.clone(), notes);
        let qualities = [
            Quality {
                max_width: 2880,
                fps: 90,
                bitrate_kbps: 8000,
            }
            .with_bitrate_mb_per_sec(2.5),
            Quality {
                max_width: 0,
                fps: 144,
                bitrate_kbps: 8000,
            }
            .with_bitrate_mb_per_sec(5.0),
        ];
        let (read, write) = tokio::io::split(server);
        let mut reader = MessageReader::new(read);
        let mut writer = MessageWriter::new(write);
        let serve = async {
            for quality in qualities {
                let message: ClientMessage = reader.read().await.unwrap();
                assert_eq!(
                    message.request,
                    Request::StartVideo {
                        local_id: 7,
                        display: 1,
                        max_width: quality.max_width,
                        fps: quality.fps,
                        bitrate_kbps: quality.bitrate_kbps
                    }
                );
                writer
                    .write(&ServerMessage::reply(message.id, Ok(Response::Ok)))
                    .await
                    .unwrap();
            }
        };
        let change = async {
            for quality in qualities {
                execute(
                    client.clone(),
                    model.clone(),
                    repaint.clone(),
                    jobs.clone(),
                    Command::StartVideo {
                        local_id: 7,
                        quality,
                    },
                )
                .await;
                let state = lock(&model);
                let viewing = state.viewing.as_ref().unwrap();
                assert_eq!(viewing.quality, quality);
                assert_eq!(viewing.wanted_display, 1);
                assert!(state.notice.as_ref().unwrap().ok);
            }
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(serve, change);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn security_request_after_view_loss_reports_an_error_without_sending_it() {
        let (client, _server) = connected_control().await;
        let (mut model, _) = viewed_model();
        model.desktop_target = None;
        let model = Arc::new(Mutex::new(model));
        let repaint: Repaint = Arc::new(|| {});
        let (notes, _) = mpsc::unbounded_channel();
        let jobs = remote::spawn_decoder(SharedScreen::default(), repaint.clone(), notes);
        tokio::time::timeout(
            Duration::from_secs(2),
            execute(
                Arc::new(client),
                model.clone(),
                repaint,
                jobs,
                Command::ConfigureSecurity {
                    local_id: 7,
                    lock_on_end: true,
                },
            ),
        )
        .await
        .expect("a stale security request tried to contact the service");
        let model = lock(&model);
        let notice = model
            .notice
            .as_ref()
            .expect("a rejected local request must be visible");
        assert!(!notice.ok);
        assert!(notice.text.contains("未发送安全设置"));
        assert!(model.busy.is_empty());
    }

    #[tokio::test]
    async fn recovery_reconnects_only_the_selected_target_and_restores_its_picture_and_audio() {
        use tsremote_ipc::codec::{MessageReader, MessageWriter};
        use tsremote_ipc::control::{ClientMessage, ServerMessage};
        let (client, server) = connected_control().await;
        let (mut model, mut session) = viewed_model();
        let wanted = model.viewing.clone().unwrap();
        model.disconnected("restarting".to_owned());
        let generation = model.view_generation;
        let model = Arc::new(Mutex::new(model));
        session.local_id = 9;
        let (read, write) = tokio::io::split(server);
        let mut reader = MessageReader::new(read);
        let mut writer = MessageWriter::new(write);
        let serve = async {
            let request: ClientMessage = reader.read().await.unwrap();
            assert_eq!(
                request.request,
                Request::Connect {
                    target: "node-chosen".to_owned(),
                    pairing_code: None
                }
            );
            writer
                .write(&ServerMessage::reply(
                    request.id,
                    Ok(Response::Session(Box::new(SessionView {
                        session,
                        path: Default::default(),
                    }))),
                ))
                .await
                .unwrap();
            let request: ClientMessage = reader.read().await.unwrap();
            assert_eq!(
                request.request,
                wanted.quality.request(9, wanted.wanted_display)
            );
            writer
                .write(&ServerMessage::reply(request.id, Ok(Response::Ok)))
                .await
                .unwrap();
            let request: ClientMessage = reader.read().await.unwrap();
            assert_eq!(
                request.request,
                Request::SetAudio {
                    local_id: 9,
                    enabled: true
                }
            );
            writer
                .write(&ServerMessage::reply(request.id, Ok(Response::Ok)))
                .await
                .unwrap();
        };
        let repaint: Repaint = Arc::new(|| {});
        let (notes, _) = mpsc::unbounded_channel();
        let jobs = remote::spawn_decoder(SharedScreen::default(), repaint.clone(), notes);
        tokio::join!(
            resume_view(&client, &model, &repaint, &jobs, generation),
            serve
        );
        let model = lock(&model);
        assert!(model.view_resume.is_none());
        let restored = model.viewing.as_ref().unwrap();
        assert_eq!(restored.local_id, 9);
        assert_eq!(restored.quality, wanted.quality);
        assert_eq!(restored.wanted_display, wanted.wanted_display);
        assert_eq!(restored.restored_audio, Some(true));
    }

    #[tokio::test]
    async fn a_pairing_or_permission_refusal_stops_view_recovery_without_another_attempt() {
        use tsremote_ipc::codec::{MessageReader, MessageWriter};
        use tsremote_ipc::control::{ClientMessage, IpcError, ServerMessage};
        let (client, server) = connected_control().await;
        let (mut model, _) = viewed_model();
        model.disconnected("restarting".to_owned());
        let generation = model.view_generation;
        let model = Arc::new(Mutex::new(model));
        let (read, write) = tokio::io::split(server);
        let mut reader = MessageReader::new(read);
        let mut writer = MessageWriter::new(write);
        let serve = async {
            let request: ClientMessage = reader.read().await.unwrap();
            writer
                .write(&ServerMessage::reply(
                    request.id,
                    Err(IpcError::new("permission_denied", "not allowed")),
                ))
                .await
                .unwrap();
        };
        let repaint: Repaint = Arc::new(|| {});
        let (notes, _) = mpsc::unbounded_channel();
        let jobs = remote::spawn_decoder(SharedScreen::default(), repaint.clone(), notes);
        tokio::join!(
            resume_view(&client, &model, &repaint, &jobs, generation),
            serve
        );
        let model = lock(&model);
        assert!(model.view_resume.is_none());
        assert!(model.viewing.is_none());
        assert!(model.notice.as_ref().is_some_and(|notice| !notice.ok));
    }

    #[tokio::test]
    async fn recovery_disconnects_new_connections_after_cancellation_or_identity_change() {
        use tsremote_ipc::codec::{MessageReader, MessageWriter};
        use tsremote_ipc::control::{ClientMessage, ServerMessage};
        for cancel in [false, true] {
            let (client, server) = connected_control().await;
            let (mut model, mut session) = viewed_model();
            model.disconnected("restarting".to_owned());
            let generation = model.view_generation;
            let model = Arc::new(Mutex::new(model));
            session.local_id = 9;
            if !cancel {
                session.peer_device_id = tsremote_core::DeviceId::from_bytes([8; 32]);
            }
            let (read, write) = tokio::io::split(server);
            let mut reader = MessageReader::new(read);
            let mut writer = MessageWriter::new(write);
            let serve = async {
                let request: ClientMessage = reader.read().await.unwrap();
                assert!(matches!(
                    request.request,
                    Request::Connect {
                        pairing_code: None,
                        ..
                    }
                ));
                if cancel {
                    lock(&model).cancel_view_resume();
                }
                writer
                    .write(&ServerMessage::reply(
                        request.id,
                        Ok(Response::Session(Box::new(SessionView {
                            session,
                            path: Default::default(),
                        }))),
                    ))
                    .await
                    .unwrap();
                let request: ClientMessage = reader.read().await.unwrap();
                assert_eq!(request.request, Request::Disconnect { local_id: 9 });
                writer
                    .write(&ServerMessage::reply(request.id, Ok(Response::Ok)))
                    .await
                    .unwrap();
            };
            let repaint: Repaint = Arc::new(|| {});
            let (notes, _) = mpsc::unbounded_channel();
            let jobs = remote::spawn_decoder(SharedScreen::default(), repaint.clone(), notes);
            tokio::time::timeout(Duration::from_secs(3), async {
                tokio::join!(
                    resume_view(&client, &model, &repaint, &jobs, generation),
                    serve
                );
            })
            .await
            .expect(
                "cancelled or mismatched connection was disconnected without requesting a picture",
            );
            let model = lock(&model);
            assert!(model.view_resume.is_none());
            assert!(model.viewing.is_none());
        }
    }

    #[tokio::test]
    async fn recovery_stops_capture_when_cancelled_during_video_or_audio_reply() {
        use tsremote_ipc::codec::{MessageReader, MessageWriter};
        use tsremote_ipc::control::{ClientMessage, ServerMessage};
        for after_audio in [false, true] {
            let (client, server) = connected_control().await;
            let (mut model, mut session) = viewed_model();
            model.disconnected("restarting".to_owned());
            let generation = model.view_generation;
            let model = Arc::new(Mutex::new(model));
            session.local_id = 9;
            let (read, write) = tokio::io::split(server);
            let mut reader = MessageReader::new(read);
            let mut writer = MessageWriter::new(write);
            let serve = async {
                let request: ClientMessage = reader.read().await.unwrap();
                assert!(matches!(request.request, Request::Connect { .. }));
                writer
                    .write(&ServerMessage::reply(
                        request.id,
                        Ok(Response::Session(Box::new(SessionView {
                            session,
                            path: Default::default(),
                        }))),
                    ))
                    .await
                    .unwrap();
                let request: ClientMessage = reader.read().await.unwrap();
                assert!(matches!(
                    request.request,
                    Request::StartVideo { local_id: 9, .. }
                ));
                if !after_audio {
                    lock(&model).cancel_view_resume();
                }
                writer
                    .write(&ServerMessage::reply(request.id, Ok(Response::Ok)))
                    .await
                    .unwrap();
                if after_audio {
                    let request: ClientMessage = reader.read().await.unwrap();
                    assert_eq!(
                        request.request,
                        Request::SetAudio {
                            local_id: 9,
                            enabled: true
                        }
                    );
                    lock(&model).cancel_view_resume();
                    writer
                        .write(&ServerMessage::reply(request.id, Ok(Response::Ok)))
                        .await
                        .unwrap();
                }
                let request: ClientMessage = reader.read().await.unwrap();
                assert_eq!(request.request, Request::StopVideo { local_id: 9 });
                writer
                    .write(&ServerMessage::reply(request.id, Ok(Response::Ok)))
                    .await
                    .unwrap();
            };
            let repaint: Repaint = Arc::new(|| {});
            let (notes, _) = mpsc::unbounded_channel();
            let jobs = remote::spawn_decoder(SharedScreen::default(), repaint.clone(), notes);
            tokio::time::timeout(Duration::from_secs(3), async {
                tokio::join!(
                    resume_view(&client, &model, &repaint, &jobs, generation),
                    serve
                );
            })
            .await
            .expect("cancelled recovery stopped the capture it had started");
            let model = lock(&model);
            assert!(model.view_resume.is_none());
            assert!(model.viewing.is_none());
        }
    }

    #[tokio::test]
    async fn recovery_uses_audio_changes_during_video_and_audio_requests() {
        use tsremote_ipc::codec::{MessageReader, MessageWriter};
        use tsremote_ipc::control::{ClientMessage, ServerMessage};
        for original_audio in [false, true] {
            let (client, server) = connected_control().await;
            let (mut model, mut session) = viewed_model();
            model.audio_enabled = original_audio;
            model.disconnected("restarting".to_owned());
            let generation = model.view_generation;
            let model = Arc::new(Mutex::new(model));
            session.local_id = 9;
            let (read, write) = tokio::io::split(server);
            let mut reader = MessageReader::new(read);
            let mut writer = MessageWriter::new(write);
            let serve = async {
                let request: ClientMessage = reader.read().await.unwrap();
                assert!(matches!(request.request, Request::Connect { .. }));
                writer
                    .write(&ServerMessage::reply(
                        request.id,
                        Ok(Response::Session(Box::new(SessionView {
                            session,
                            path: Default::default(),
                        }))),
                    ))
                    .await
                    .unwrap();
                let request: ClientMessage = reader.read().await.unwrap();
                assert!(matches!(
                    request.request,
                    Request::StartVideo { local_id: 9, .. }
                ));
                lock(&model).view_resume.as_mut().unwrap().audio = !original_audio;
                writer
                    .write(&ServerMessage::reply(request.id, Ok(Response::Ok)))
                    .await
                    .unwrap();
                let request: ClientMessage = reader.read().await.unwrap();
                assert_eq!(
                    request.request,
                    Request::SetAudio {
                        local_id: 9,
                        enabled: !original_audio
                    }
                );
                lock(&model).view_resume.as_mut().unwrap().audio = original_audio;
                writer
                    .write(&ServerMessage::reply(request.id, Ok(Response::Ok)))
                    .await
                    .unwrap();
                let request: ClientMessage = reader.read().await.unwrap();
                assert_eq!(
                    request.request,
                    Request::SetAudio {
                        local_id: 9,
                        enabled: original_audio
                    }
                );
                writer
                    .write(&ServerMessage::reply(request.id, Ok(Response::Ok)))
                    .await
                    .unwrap();
            };
            let repaint: Repaint = Arc::new(|| {});
            let (notes, _) = mpsc::unbounded_channel();
            let jobs = remote::spawn_decoder(SharedScreen::default(), repaint.clone(), notes);
            tokio::time::timeout(Duration::from_secs(3), async {
                tokio::join!(
                    resume_view(&client, &model, &repaint, &jobs, generation),
                    serve
                );
            })
            .await
            .expect("latest sound intent was restored before committing the view");
            let model = lock(&model);
            assert!(model.view_resume.is_none());
            assert_eq!(
                model.viewing.as_ref().unwrap().restored_audio,
                Some(original_audio)
            );
            assert_eq!(model.audio_enabled, original_audio);
        }
    }

    #[tokio::test]
    async fn closing_the_view_drains_queued_input_before_stop_video() {
        use tsremote_ipc::codec::{MessageReader, MessageWriter};
        use tsremote_ipc::control::{ClientMessage, ServerMessage};
        let (client, server) = connected_control().await;
        let client = Arc::new(client);
        let (mut model, _) = viewed_model();
        model.desktop_target = Some((7, 1));
        let stamp = InputStamp {
            local_id: 7,
            generation: model.view_generation,
        };
        let model = Arc::new(Mutex::new(model));
        let (input, queue) = mpsc::unbounded_channel();
        let forwarding: InputTask = Arc::new(tokio::sync::Mutex::new(Some(tokio::spawn(
            forward_input(client.clone(), model, queue),
        ))));
        input
            .send((stamp, Outgoing::Clipboard("queued before close".to_owned())))
            .unwrap();
        let (read, write) = tokio::io::split(server);
        let mut reader = MessageReader::new(read);
        let mut writer = MessageWriter::new(write);
        let serve = async {
            let request: ClientMessage = reader.read().await.unwrap();
            assert_eq!(
                request.request,
                Request::Clipboard {
                    local_id: 7,
                    text: "queued before close".to_owned()
                }
            );
            writer
                .write(&ServerMessage::reply(request.id, Ok(Response::Ok)))
                .await
                .unwrap();
            let request: ClientMessage = reader.read().await.unwrap();
            assert_eq!(request.request, Request::StopVideo { local_id: 7 });
            writer
                .write(&ServerMessage::reply(request.id, Ok(Response::Ok)))
                .await
                .unwrap();
        };
        tokio::join!(
            drain_and_stop_view(&client, &input, &forwarding, Some(7)),
            serve
        );
        cancel_input(&forwarding).await;
    }

    #[test]
    fn refresh_is_single_flight_and_cancellation_releases_the_slot() {
        let busy = Arc::new(AtomicBool::new(false));
        let first = RefreshLease::acquire(&busy).unwrap();
        assert!(RefreshLease::acquire(&busy).is_none());
        drop(first);
        assert!(RefreshLease::acquire(&busy).is_some());
        assert!(!busy.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn reopening_the_same_session_discards_input_and_clipboard_from_both_queues() {
        use tsremote_ipc::codec::{MessageReader, MessageWriter};
        use tsremote_ipc::control::{ClientMessage, ServerMessage};
        let (client, server) = connected_control().await;
        let client = Arc::new(client);
        let (initial, _) = viewed_model();
        let reopened = initial.viewing.clone();
        let model = Arc::new(Mutex::new(initial));
        let (commands, mut queued) = mpsc::unbounded_channel();
        let (transfers, _) = Transfers::new(Arc::new(|| {}));
        let backend = Backend {
            model: model.clone(),
            screen: SharedScreen::default(),
            commands,
            transfers,
            volume: Arc::new(AtomicU32::new(1.0_f32.to_bits())),
            playback: remote::spawn_sound(Arc::new(AtomicU32::new(1.0_f32.to_bits()))),
        };
        let old = InputStamp {
            local_id: 7,
            generation: lock(&model).view_generation,
        };
        let (input, queue) = mpsc::unbounded_channel();
        // These have already reached the second queue. Keep its worker
        // paused until the exact same numeric session has reopened.
        input
            .send((
                old,
                Outgoing::Input(vec![InputEvent::Text {
                    text: "old second queue".into(),
                }]),
            ))
            .unwrap();
        input
            .send((old, Outgoing::Clipboard("old second clipboard".into())))
            .unwrap();
        input
            .send((
                old,
                Outgoing::Input(vec![InputEvent::Key {
                    vk: 0x41,
                    down: false,
                }]),
            ))
            .unwrap();
        // These are still in the UI command queue when Stop invalidates them.
        backend.send(Command::Input {
            local_id: 7,
            events: vec![InputEvent::Text {
                text: "old first queue".into(),
            }],
        });
        backend.send(Command::Clipboard {
            local_id: 7,
            text: "old first clipboard".into(),
        });
        backend.send(Command::StopVideo { local_id: 7 });
        {
            let mut state = lock(&model);
            assert_ne!(old.generation, state.view_generation);
            state.viewing = reopened;
            state.desktop_target = Some((7, 0));
            state.cleanup_view = Some(7);
        }
        backend.send(Command::Clipboard {
            local_id: 7,
            text: "fresh clipboard".into(),
        });
        let fresh = vec![
            InputEvent::Key {
                vk: 0x42,
                down: true,
            },
            InputEvent::Key {
                vk: 0x42,
                down: false,
            },
        ];
        backend.send(Command::Input {
            local_id: 7,
            events: fresh.clone(),
        });
        while let Ok(queued) = queued.try_recv() {
            let outgoing = match queued.command {
                Command::Input { local_id, events } => (local_id, Outgoing::Input(events)),
                Command::Clipboard { local_id, text } => (local_id, Outgoing::Clipboard(text)),
                _ => continue,
            };
            input
                .send((
                    InputStamp {
                        local_id: outgoing.0,
                        generation: queued.generation,
                    },
                    outgoing.1,
                ))
                .unwrap();
        }
        let task: InputTask = Arc::new(tokio::sync::Mutex::new(Some(tokio::spawn(forward_input(
            client.clone(),
            model,
            queue,
        )))));
        let (read, write) = tokio::io::split(server);
        let mut reader = MessageReader::new(read);
        let mut writer = MessageWriter::new(write);
        let serve = async {
            for expected in [
                Request::Clipboard {
                    local_id: 7,
                    text: "fresh clipboard".into(),
                },
                Request::Input {
                    local_id: 7,
                    events: fresh,
                },
            ] {
                let message: ClientMessage = reader.read().await.unwrap();
                assert_eq!(
                    message.request, expected,
                    "an old batch reached the reopened view"
                );
                writer
                    .write(&ServerMessage::reply(message.id, Ok(Response::Ok)))
                    .await
                    .unwrap();
            }
        };
        let (flushed, ()) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(flush_input(&input, &task, Duration::from_secs(2)), serve)
        })
        .await
        .unwrap();
        assert!(flushed);
        cancel_input(&task).await;
    }

    #[tokio::test]
    async fn input_barrier_timeout_joins_old_sender_before_stop_and_same_session_reopen() {
        use tsremote_ipc::codec::{MessageReader, MessageWriter};
        use tsremote_ipc::control::{ClientMessage, ServerMessage};
        let (client, server) = connected_control().await;
        let client = Arc::new(client);
        let (mut initial, _) = viewed_model();
        initial.desktop_target = Some((7, 1));
        let stamp = InputStamp {
            local_id: 7,
            generation: initial.view_generation,
        };
        let model = Arc::new(Mutex::new(initial));
        let (input, queue) = mpsc::unbounded_channel();
        input
            .send((
                stamp,
                Outgoing::Input(vec![
                    InputEvent::Key {
                        vk: 0x41,
                        down: true
                    };
                    MAX_EVENTS + 1
                ]),
            ))
            .unwrap();
        input
            .send((stamp, Outgoing::Clipboard("must not follow stop".into())))
            .unwrap();
        let task: InputTask = Arc::new(tokio::sync::Mutex::new(Some(tokio::spawn(forward_input(
            client.clone(),
            model.clone(),
            queue,
        )))));
        let (read, write) = tokio::io::split(server);
        let mut reader = MessageReader::new(read);
        let mut writer = MessageWriter::new(write);
        let (started, waiting) = tokio::sync::oneshot::channel();
        let serve = async {
            let first: ClientMessage = reader.read().await.unwrap();
            assert!(
                matches!(first.request, Request::Input { ref events, .. } if events.len() == MAX_EVENTS)
            );
            // Leave the first reply pending so the old worker cannot reach
            // its second chunk or the barrier before the timeout fires.
            started.send(()).unwrap();
            for expected in [
                Request::StopVideo { local_id: 7 },
                Quality::PRESETS[0].1.request(7, 0),
            ] {
                let message: ClientMessage = reader.read().await.unwrap();
                assert_eq!(
                    message.request, expected,
                    "the timed-out sender wrote another old command"
                );
                writer
                    .write(&ServerMessage::reply(message.id, Ok(Response::Ok)))
                    .await
                    .unwrap();
            }
        };
        let stop_and_reopen = async {
            waiting.await.unwrap();
            assert!(!flush_input(&input, &task, Duration::from_millis(20)).await);
            assert!(
                task.lock().await.is_none(),
                "the old worker must be joined before stop"
            );
            assert!(
                input
                    .send((stamp, Outgoing::Clipboard("old sender is closed".into())))
                    .is_err()
            );
            lock(&model).cancel_view_resume();
            client
                .call(Request::StopVideo { local_id: 7 }, Duration::from_secs(1))
                .await
                .unwrap();
            client
                .call(Quality::PRESETS[0].1.request(7, 0), Duration::from_secs(1))
                .await
                .unwrap();
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(serve, stop_and_reopen);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn stop_cleanup_keeps_key_releases_but_discards_unsent_typing_and_clipboard() {
        use tsremote_ipc::codec::{MessageReader, MessageWriter};
        use tsremote_ipc::control::{ClientMessage, ServerMessage};
        let (client, server) = connected_control().await;
        let client = Arc::new(client);
        let (mut state, _) = viewed_model();
        let stamp = InputStamp {
            local_id: 7,
            generation: state.view_generation,
        };
        state.cancel_view_resume();
        state.viewing = None;
        state.cleanup_view = Some(7);
        let model = Arc::new(Mutex::new(state));
        let (input, queue) = mpsc::unbounded_channel();
        input
            .send((
                stamp,
                Outgoing::Input(vec![InputEvent::Text {
                    text: "discard".into(),
                }]),
            ))
            .unwrap();
        input
            .send((stamp, Outgoing::Clipboard("discard".into())))
            .unwrap();
        let releases = vec![
            InputEvent::Key {
                vk: 0x41,
                down: false,
            },
            InputEvent::MouseButton {
                button: 0,
                down: false,
            },
        ];
        input
            .send((stamp, Outgoing::Input(releases.clone())))
            .unwrap();
        let task: InputTask = Arc::new(tokio::sync::Mutex::new(Some(tokio::spawn(forward_input(
            client.clone(),
            model,
            queue,
        )))));
        let (read, write) = tokio::io::split(server);
        let mut reader = MessageReader::new(read);
        let mut writer = MessageWriter::new(write);
        let serve = async {
            for expected in [
                Request::Input {
                    local_id: 7,
                    events: releases,
                },
                Request::StopVideo { local_id: 7 },
            ] {
                let message: ClientMessage = reader.read().await.unwrap();
                assert_eq!(message.request, expected);
                writer
                    .write(&ServerMessage::reply(message.id, Ok(Response::Ok)))
                    .await
                    .unwrap();
            }
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(drain_and_stop_view(&client, &input, &task, Some(7)), serve);
        })
        .await
        .unwrap();
        cancel_input(&task).await;
    }

    #[test]
    fn stalled_screen_recovery_is_rate_limited_and_scoped_to_the_view() {
        let mut watch = RecoveryWatch::default();
        let start = Instant::now();
        assert!(!watch.needs_refresh(Some(7), None, start));
        assert!(!watch.needs_refresh(Some(7), None, start + Duration::from_secs(7)));
        assert!(watch.needs_refresh(Some(7), None, start + STALLED_SCREEN));
        assert!(!watch.needs_refresh(
            Some(7),
            None,
            start + STALLED_SCREEN + Duration::from_secs(1)
        ));
        assert!(!watch.needs_refresh(Some(8), None, start + Duration::from_secs(20)));
        assert!(!watch.needs_refresh(
            Some(8),
            Some(start + Duration::from_secs(27)),
            start + Duration::from_secs(28)
        ));
        assert!(!watch.needs_refresh(None, None, start + Duration::from_secs(60)));
    }

    struct PausedTailnet {
        inner: tsremote_tailscale::testing::StaticProvider,
        paused: tokio::sync::watch::Receiver<bool>,
        waiting: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl tsremote_tailscale::TailscaleProvider for PausedTailnet {
        async fn status(
            &self,
        ) -> Result<tsremote_tailscale::TailnetSnapshot, tsremote_tailscale::TailscaleError>
        {
            let mut paused = self.paused.clone();
            let must_wait = *paused.borrow();
            if must_wait {
                self.waiting.fetch_add(1, Ordering::SeqCst);
                let _ = paused.wait_for(|paused| !*paused).await;
            }
            self.inner.status().await
        }
        async fn whois(
            &self,
            addr: std::net::IpAddr,
        ) -> Result<Option<tsremote_tailscale::WhoisInfo>, tsremote_tailscale::TailscaleError>
        {
            self.inner.whois(addr).await
        }
        async fn ping(
            &self,
            addr: std::net::IpAddr,
            options: tsremote_tailscale::PingOptions,
        ) -> Result<tsremote_tailscale::PingReport, tsremote_tailscale::TailscaleError> {
            self.inner.ping(addr, options).await
        }
        fn describe(&self) -> String {
            "paused test tailnet".to_owned()
        }
    }

    /// A real daemon/GUI pipe test. A Tailscale query is held indefinitely:
    /// the GUI must still dispatch and receive an independent pairing command.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn slow_status_poll_does_not_block_commands_or_events() {
        let instance = unique_instance();
        let dir = std::env::temp_dir().join(format!("tsremote-{instance}"));
        let paths = AppPaths::with_data_dir(DataScope::User, &dir, Some(&instance)).unwrap();
        let mut config = Config::default();
        config.network.bind = BindMode::Loopback;
        config.network.port = std::net::UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        config.agent.auto_start = false;
        config.tailscale.status_cache_ms = 0;
        let (pause, paused) = tokio::sync::watch::channel(false);
        let waiting = Arc::new(AtomicUsize::new(0));
        let mut options = DaemonOptions::new(RunMode::Console, paths, config);
        options.tailscale = Some(Arc::new(PausedTailnet {
            inner: tsremote_tailscale::testing::StaticProvider::running("poll-test", "100.64.0.1"),
            paused,
            waiting: waiting.clone(),
        }));
        let daemon = Daemon::start(options).await.unwrap();
        let backend = Backend::spawn(Some(instance), || {});
        wait_for("initial status", &backend, |m| m.status.is_some()).await;
        pause.send(true).unwrap();
        // Wait for the periodic refresh itself, rather than a manually spawned command.
        tokio::time::timeout(Duration::from_secs(8), async {
            while waiting.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("periodic poll entered the paused provider");
        backend.send(Command::StartPairing);
        let responsive = tokio::time::timeout(Duration::from_secs(3), async {
            while !backend.read(|m| m.pairing.is_some()) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        pause.send(false).unwrap();
        responsive.expect("a pending status request blocked an unrelated command");
        daemon.shutdown().await;
        drop(backend);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn unique_instance() -> String {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        format!(
            "guitest-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        )
    }

    async fn wait_for(what: &str, backend: &Backend, check: impl Fn(&Model) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !backend.read(&check) {
            assert!(Instant::now() < deadline, "timed out waiting for: {what}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// The GUI backend against a real service daemon over the real pipe.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gui_backend_talks_to_a_running_service() {
        let instance = unique_instance();
        let dir = std::env::temp_dir().join(format!("tsremote-{instance}"));
        let paths = AppPaths::with_data_dir(DataScope::User, &dir, Some(&instance)).unwrap();
        let mut config = Config::default();
        config.network.bind = BindMode::Loopback;
        config.network.port = 50_300 + (std::process::id() % 500) as u16;
        config.agent.auto_start = false;

        let repaints = Arc::new(AtomicUsize::new(0));
        let counter = repaints.clone();
        let backend = Backend::spawn(Some(instance.clone()), move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });

        // 1. No service yet: the GUI shows that instead of failing.
        wait_for("the disconnected state", &backend, |m| {
            m.connection_error.is_some()
        })
        .await;
        assert!(!backend.read(|m| m.connected));
        backend.send(Command::StartPairing);
        wait_for("the refusal", &backend, |m| {
            m.notice.as_ref().is_some_and(|n| !n.ok)
        })
        .await;
        backend.clear_notice();

        // 2. The service starts: the GUI connects by itself.
        let daemon = Daemon::start(DaemonOptions::new(RunMode::Console, paths, config))
            .await
            .unwrap();
        wait_for("the connection", &backend, |m| {
            m.connected && m.status.is_some()
        })
        .await;
        let status = backend.read(|m| m.status.clone().unwrap());
        assert_eq!(status.device_id, daemon.device_id());
        assert_eq!(status.mode, "console");
        assert_eq!(status.bind, "loopback");
        wait_for("the listener", &backend, |m| {
            matches!(
                m.status.as_ref().map(|s| &s.listener),
                Some(ListenerView::Listening { .. })
            )
        })
        .await;

        // 3. A command changes service state and the GUI reflects it.
        backend.send(Command::StartPairing);
        wait_for("the pairing code", &backend, |m| m.pairing.is_some()).await;
        let code = backend.read(|m| m.pairing.as_ref().unwrap().0.code.clone());
        assert_eq!(code.chars().filter(char::is_ascii_digit).count(), 8);
        wait_for("pairing in the status", &backend, |m| {
            m.status.as_ref().is_some_and(|s| s.pairing.is_some())
        })
        .await;
        backend.send(Command::CancelPairing);
        wait_for("pairing to end", &backend, |m| {
            m.pairing.is_none() && m.status.as_ref().is_some_and(|s| s.pairing.is_none())
        })
        .await;

        // 4. A failing command is reported, not swallowed.
        backend.clear_notice();
        backend.send(Command::Connect {
            target: "127.0.0.1:9".into(),
            pairing_code: None,
        });
        wait_for("the error", &backend, |m| {
            m.notice.as_ref().is_some_and(|n| !n.ok)
        })
        .await;
        assert!(backend.read(|m| m.busy.is_empty()));
        assert!(backend.read(|m| m.log.iter().any(|l| l.contains("failed:"))));

        // 5. The service stops: the GUI notices and shows it.
        daemon.shutdown().await;
        wait_for("the disconnect", &backend, |m| {
            !m.connected && m.status.is_none()
        })
        .await;
        assert!(repaints.load(Ordering::SeqCst) > 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
