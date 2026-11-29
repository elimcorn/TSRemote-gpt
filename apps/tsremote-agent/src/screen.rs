//! Sharing the desktop: capture, shrink, encode.
//!
//! One thread owns the capturer and the encoder (both must stay on the
//! thread that created them). It idles until the service asks for pictures
//! and hands each encoded picture to the pipe writer through a small bounded
//! channel: when the viewer's network is slow the capture pauses, but keeps
//! handling stop, refresh and quality changes instead of blocking on a send.
//! Encoder scaling affects pixels only. Explicit desktop-setting orders use
//! a separate temporary mode lease, restored when the view stops or exits.

use std::path::PathBuf;
use std::sync::mpsc::{self, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use tokio::sync::mpsc::{self as async_mpsc, error::TrySendError};
use tsremote_capture::{Capturer, Frame};
use tsremote_codec::convert::bgra_to_nv12_limited;
use tsremote_codec::{EncoderConfig, H264Encoder};
use tsremote_input::DesktopRect;
use tsremote_ipc::VideoFrameMsg;
use tsremote_ipc::agent::AgentMessage;
use tsremote_protocol::limits::{MAX_DISPLAYS, MAX_VIDEO_DATA};
use tsremote_protocol::message::{
    DesktopConfigure, DisplayDesc, HostDisplayAction, HostDisplayConfigure, HostDisplayState,
    HostDisplayTarget, ScreenInfo, VideoRequest,
};

use crate::desktop_settings::DesktopSettings;

/// Lowest bit rate the encoder is asked for.
const MIN_BITRATE: u32 = VideoRequest::MIN_BITRATE_KBPS * 1000;
/// Highest bit rate the encoder is asked for.
const MAX_BITRATE: u32 = VideoRequest::MAX_BITRATE_KBPS * 1000;
const CAPTURE_RETRY: Duration = Duration::from_millis(250);
const COMMAND_POLL: Duration = Duration::from_millis(10);
const MAX_CAPTURE_WAIT: Duration = Duration::from_millis(50);

enum Order {
    Start(VideoRequest),
    Configure(DesktopConfigure),
    Security(tsremote_protocol::message::SecurityConfigure),
    HostDevices(tsremote_protocol::message::HostDevicesConfigure),
    HostDisplay(HostDisplayConfigure),
    Stop,
    Exit,
}

/// What the viewer asked for, limited to what this device supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Params {
    display: u32,
    max_width: u32,
    fps: u32,
    bitrate: u32,
}

impl Params {
    fn of(request: &VideoRequest) -> Self {
        Self {
            display: u32::from(request.display),
            // 0 means "as large as the display".
            max_width: match request.max_width {
                0 => u32::from(u16::MAX),
                width => u32::from(width).max(320),
            },
            fps: u32::from(request.fps).clamp(1, u32::from(VideoRequest::MAX_FPS)),
            bitrate: request
                .bitrate_kbps
                .saturating_mul(1000)
                .clamp(MIN_BITRATE, MAX_BITRATE),
        }
    }
}

/// Keep the full-size source, not just its converted pixels: a quality
/// change must also work while DXGI reports that the desktop is unchanged.
#[derive(Default)]
struct PictureBuffer {
    source: Option<Frame>,
    recycled: Option<Frame>,
    data: Vec<u8>,
    size: (u32, u32),
    max_width: u32,
}

impl PictureBuffer {
    fn update(&mut self, frame: Option<Frame>, max_width: u32) -> bool {
        // Some display drivers present an unchanged surface repeatedly.
        // Avoid full resize/colour conversion and H.264 work for those
        // duplicate frames, while retaining the original for quality changes.
        let changed = max_width != self.max_width
            || frame.as_ref().is_some_and(|frame| {
                self.source.as_ref().is_none_or(|previous| {
                    frame.width != previous.width
                        || frame.height != previous.height
                        || frame.data != previous.data
                })
            });
        if let Some(frame) = frame {
            self.recycled = self.source.replace(frame);
        }
        if !changed {
            return false;
        }
        let Some(frame) = self.source.as_ref() else {
            return false;
        };
        self.size = bgra_to_nv12_limited(
            &frame.data,
            frame.width,
            frame.height,
            max_width,
            &mut self.data,
        );
        self.max_width = max_width;
        true
    }
}

const ADAPTIVE_TIERS: [u32; 6] = [2560, 1920, 1600, 1280, 960, 640];

/// Caps transmitted frame width according to the requested bitrate so low-bitrate
/// streams stay crisp and decode fast instead of sending blocky full-size frames.
fn quality_max_width(requested_max_width: u32, bitrate_bps: u32) -> u32 {
    if requested_max_width == 65_535 {
        return requested_max_width;
    }
    let bitrate_cap = if bitrate_bps < 1_500_000 {
        960
    } else if bitrate_bps < 3_500_000 {
        1280
    } else if bitrate_bps < 6_500_000 {
        1600
    } else {
        65_535
    };
    requested_max_width.min(bitrate_cap).max(320)
}

struct AdaptiveScale {
    ceiling: u32,
    current: u32,
    ema_work_us: u64,
    slow_streak: u8,
    fast_streak: u16,
    drops: u8,
    last_change: Instant,
}

impl AdaptiveScale {
    fn new(params: &Params) -> Self {
        let ceiling = quality_max_width(params.max_width, params.bitrate);
        Self {
            ceiling,
            current: ceiling,
            ema_work_us: 0,
            slow_streak: 0,
            fast_streak: 0,
            drops: 0,
            last_change: Instant::now(),
        }
    }

    fn reset(&mut self, params: &Params) {
        *self = Self::new(params);
    }

    fn max_width(&self) -> u32 {
        self.current
    }

    fn record_drop(&mut self, now: Instant) {
        self.drops = self.drops.saturating_add(1);
        self.fast_streak = 0;
        if self.drops >= 3 && now.duration_since(self.last_change) >= Duration::from_secs(2) {
            self.step_down(now);
        }
    }

    fn record_frame(&mut self, work_us: u64, interval_us: u64, now: Instant) {
        if self.ceiling == 65_535 {
            return;
        }
        self.ema_work_us = if self.ema_work_us == 0 {
            work_us
        } else {
            (self.ema_work_us * 3 + work_us) / 4
        };
        if self.ema_work_us > interval_us * 5 / 4 {
            self.slow_streak = self.slow_streak.saturating_add(1);
            self.fast_streak = 0;
            if self.slow_streak >= 6
                && now.duration_since(self.last_change) >= Duration::from_secs(2)
            {
                self.step_down(now);
            }
        } else if self.ema_work_us < interval_us * 55 / 100 && self.drops == 0 {
            self.slow_streak = 0;
            self.fast_streak = self.fast_streak.saturating_add(1);
            if self.fast_streak >= 30
                && now.duration_since(self.last_change) >= Duration::from_secs(5)
            {
                self.step_up(now);
            }
        } else {
            self.slow_streak = 0;
            self.fast_streak = 0;
        }
    }

    fn step_down(&mut self, now: Instant) {
        if let Some(&next) = ADAPTIVE_TIERS.iter().find(|&&w| w < self.current) {
            self.current = next.max(320);
            self.ema_work_us = 0;
            self.slow_streak = 0;
            self.fast_streak = 0;
            self.drops = 0;
            self.last_change = now;
        }
    }

    fn step_up(&mut self, now: Instant) {
        if self.current >= self.ceiling {
            return;
        }
        let next = ADAPTIVE_TIERS
            .iter()
            .rev()
            .copied()
            .find(|&w| w > self.current && w < self.ceiling)
            .unwrap_or(self.ceiling);
        self.current = next.min(self.ceiling);
        self.ema_work_us = 0;
        self.slow_streak = 0;
        self.fast_streak = 0;
        self.drops = 0;
        self.last_change = now;
    }
}

/// Low-latency codecs may still hold a picture until later input arrives.
/// After an independent picture, send two cached follow-ups even if DXGI
/// reports no desktop changes; then an idle desktop can become idle again.
#[derive(Default)]
struct PictureWarmup {
    remaining: u8,
}

impl PictureWarmup {
    fn needed(&self) -> bool {
        self.remaining != 0
    }

    fn sent(&mut self, keyframe: bool) {
        self.remaining = if keyframe {
            2
        } else {
            self.remaining.saturating_sub(1)
        };
    }
}

/// Where on the Windows desktop the shared display is, for the code that
/// performs the viewer's mouse events. `None` while nothing is shared.
pub(crate) type SharedDisplay = Arc<Mutex<Option<DesktopRect>>>;

pub(crate) fn lock_display(display: &SharedDisplay) -> MutexGuard<'_, Option<DesktopRect>> {
    display
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn rect_of(capturer: &Capturer) -> DesktopRect {
    let display = capturer.display();
    DesktopRect {
        left: display.left,
        top: display.top,
        width: display.width,
        height: display.height,
    }
}

/// The displays of this desktop and the one being shared.
fn screen_info(shared: u32) -> ScreenInfo {
    let displays = tsremote_capture::displays()
        .unwrap_or_default()
        .iter()
        .take(MAX_DISPLAYS)
        .map(|display| DisplayDesc {
            width: display.width.min(u32::from(u16::MAX)) as u16,
            height: display.height.min(u32::from(u16::MAX)) as u16,
            primary: display.left == 0 && display.top == 0,
        })
        .collect();
    ScreenInfo {
        display: shared.min(255) as u8,
        displays,
        cursor: tsremote_input::cursor_kind(),
    }
}

/// Why a sharing run ended without an error.
enum Ended {
    /// The service asked to stop.
    Stopped,
    /// The agent is exiting.
    Exiting,
}

/// Handle of the capture thread.
pub(crate) struct ScreenShare {
    orders: mpsc::Sender<Order>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ScreenShare {
    /// Starts the (idle) capture thread. Pictures go to `pictures`, failures
    /// to `notices`. The thread ends when the handle is dropped.
    #[cfg(test)]
    pub(crate) fn spawn(
        pictures: async_mpsc::Sender<AgentMessage>,
        notices: async_mpsc::UnboundedSender<AgentMessage>,
        shared_display: SharedDisplay,
    ) -> std::io::Result<Self> {
        Self::spawn_with_journal(
            pictures,
            notices,
            shared_display,
            std::env::temp_dir().join(format!("tsremote-capture-tests-{}", std::process::id())),
        )
    }

    pub(crate) fn spawn_with_journal(
        pictures: async_mpsc::Sender<AgentMessage>,
        notices: async_mpsc::UnboundedSender<AgentMessage>,
        shared_display: SharedDisplay,
        journal_dir: PathBuf,
    ) -> std::io::Result<Self> {
        let (orders, receiver) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("tsremote-screen".into())
            .spawn(move || run(&receiver, &pictures, &notices, &shared_display, journal_dir))?;
        Ok(Self {
            orders,
            thread: Some(thread),
        })
    }

    /// Starts sharing, changes the parameters of a running capture or (with
    /// `keyframe`) asks for a picture that decodes on its own.
    pub(crate) fn start(&self, request: VideoRequest) {
        let _ = self.orders.send(Order::Start(request));
    }

    pub(crate) fn stop(&self) {
        let _ = self.orders.send(Order::Stop);
    }

    pub(crate) fn configure(&self, request: DesktopConfigure) {
        let _ = self.orders.send(Order::Configure(request));
    }

    pub(crate) fn configure_security(
        &self,
        request: tsremote_protocol::message::SecurityConfigure,
    ) {
        let _ = self.orders.send(Order::Security(request));
    }

    pub(crate) fn configure_host_devices(
        &self,
        request: tsremote_protocol::message::HostDevicesConfigure,
    ) {
        let _ = self.orders.send(Order::HostDevices(request));
    }

    pub(crate) fn configure_host_display(&self, request: HostDisplayConfigure) {
        let _ = self.orders.send(Order::HostDisplay(request));
    }
}

impl Drop for ScreenShare {
    fn drop(&mut self) {
        // Wait for the capture worker to restore its mode before process exit.
        let _ = self.orders.send(Order::Exit);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run(
    orders: &mpsc::Receiver<Order>,
    pictures: &async_mpsc::Sender<AgentMessage>,
    notices: &async_mpsc::UnboundedSender<AgentMessage>,
    shared_display: &SharedDisplay,
    journal_dir: PathBuf,
) {
    // Recovery also runs while idle, after an earlier agent crashed.
    let mut desktop = DesktopSettings::new(journal_dir);
    loop {
        let request = match orders.recv() {
            Ok(Order::Start(request)) => request,
            Ok(
                Order::Stop
                | Order::Configure(_)
                | Order::Security(_)
                | Order::HostDevices(_)
                | Order::HostDisplay(_),
            ) => {
                continue;
            }
            Ok(Order::Exit) => return,
            Err(_) => return,
        };
        tracing::info!(?request, "screen sharing started");
        desktop.begin(u32::from(request.display), notices);
        report_host_displays(notices, false);
        let outcome = share(
            Params::of(&request),
            orders,
            pictures,
            notices,
            shared_display,
            &mut desktop,
        );
        desktop.finish(notices);
        // Pointer positions refer to the primary display again.
        *lock_display(shared_display) = None;
        match outcome {
            Ok(Ended::Stopped) => tracing::info!("screen sharing stopped"),
            Ok(Ended::Exiting) => return,
            Err(reason) => {
                tracing::warn!(%reason, "screen sharing failed");
                if notices
                    .send(AgentMessage::CaptureFailed { reason })
                    .is_err()
                {
                    return;
                }
            }
        }
    }
}

fn host_display_state(only_virtual: bool) -> HostDisplayState {
    let active = tsremote_capture::displays().unwrap_or_default();
    let virtual_names = tsremote_platform::virtual_display::active_display_names();
    let targets = active
        .iter()
        .map(|display| HostDisplayTarget {
            device: display.name.clone(),
            name: display.name.clone(),
            active: true,
            is_virtual: virtual_names
                .iter()
                .any(|name| name.eq_ignore_ascii_case(&display.name)),
            scale_percent: None,
            index: u8::try_from(display.index).ok(),
            left: display.left,
            top: display.top,
            width: display.width,
            height: display.height,
        })
        .collect();
    HostDisplayState {
        targets,
        only_virtual,
        virtual_limit: tsremote_platform::virtual_display::MAX_VIRTUAL_MONITORS as u8,
    }
}

fn report_host_displays(notices: &async_mpsc::UnboundedSender<AgentMessage>, only_virtual: bool) {
    let _ = notices.send(AgentMessage::HostDisplayState {
        state: host_display_state(only_virtual),
    });
}

fn share(
    mut params: Params,
    orders: &mpsc::Receiver<Order>,
    pictures: &async_mpsc::Sender<AgentMessage>,
    notices: &async_mpsc::UnboundedSender<AgentMessage>,
    shared_display: &SharedDisplay,
    desktop: &mut DesktopSettings,
) -> Result<Ended, String> {
    // A SYSTEM service helper follows Default/Winlogon on this dedicated
    // capture thread. Portable user agents wait when Windows denies access.
    let mut input_desktop = tsremote_platform::desktop::InputDesktop::default();
    let mut capturer: Option<Capturer> = None;
    let mut next_open = Instant::now();
    let mut unavailable_logged = false;
    let mut capture_generation = 0;
    let mut info = screen_info(params.display);
    let _ = notices.send(AgentMessage::ScreenInfo { info: info.clone() });
    let started = Instant::now();
    let mut encoder: Option<H264Encoder> = None;
    let mut buffer = PictureBuffer::default();
    let mut adaptive = AdaptiveScale::new(&params);
    let mut warmup = PictureWarmup::default();
    let mut force_keyframe = true;
    let mut next_frame = Instant::now();
    let mut sent = 0u64;
    let mut only_virtual = false;
    let mut last_host_state = host_display_state(only_virtual);
    let mut next_host_report = Instant::now();

    loop {
        loop {
            match orders.try_recv() {
                Ok(Order::Start(request)) => {
                    let wanted = Params::of(&request);
                    force_keyframe |= request.keyframe || wanted != params;
                    if wanted.display != params.display {
                        capturer = None;
                        desktop.restore(notices);
                        *lock_display(shared_display) = None;
                        next_open = Instant::now();
                        unavailable_logged = false;
                        buffer = PictureBuffer::default();
                        encoder = None;
                    } else if wanted.fps != params.fps || wanted.bitrate != params.bitrate {
                        // Hardware encoders may reject live CODECAPI bitrate
                        // changes. Recreate with the requested output media
                        // type instead of reporting a value never accepted.
                        encoder = None;
                    }
                    if wanted != params {
                        tracing::info!(?wanted, "screen sharing parameters changed");
                        adaptive.reset(&wanted);
                    }
                    params = wanted;
                    if only_virtual
                        && !host_display_state(true).targets.iter().any(|target| {
                            target.is_virtual && target.index.map(u32::from) == Some(params.display)
                        })
                    {
                        only_virtual = false;
                    }
                    desktop.report(params.display, notices);
                }
                Ok(Order::Configure(request)) => {
                    if request.mode.is_none() && !request.restore_mode {
                        desktop.configure(request, params.display, notices);
                        continue;
                    }
                    // DXGI duplication and cached pixels must be released
                    // before changing the real monitor mode. Reopening sends
                    // new geometry and starts a fresh decoder chain.
                    capturer = None;
                    encoder = None;
                    buffer = PictureBuffer::default();
                    warmup = PictureWarmup::default();
                    *lock_display(shared_display) = None;
                    desktop.configure(request, params.display, notices);
                    next_open = Instant::now();
                    next_frame = Instant::now();
                    force_keyframe = true;
                    info = screen_info(params.display);
                    let _ = notices.send(AgentMessage::ScreenInfo { info: info.clone() });
                }
                Ok(Order::Security(request)) => {
                    desktop.configure_security(request, notices);
                }
                Ok(Order::HostDevices(request)) => {
                    desktop.configure_host_devices(request, notices);
                    // Driver installation can add an adapter without changing
                    // the geometry of the screen currently being captured.
                    info = screen_info(params.display);
                    let _ = notices.send(AgentMessage::ScreenInfo { info: info.clone() });
                    desktop.report(params.display, notices);
                }
                Ok(Order::HostDisplay(request)) => {
                    let action = request.action;
                    match action {
                        HostDisplayAction::Refresh => {}
                        HostDisplayAction::OnlyVirtual { enabled } => {
                            if enabled {
                                let virtual_devices =
                                    tsremote_platform::virtual_display::active_display_names();
                                if let Some(target) = host_display_state(true)
                                    .targets
                                    .into_iter()
                                    .find(|target| target.is_virtual && target.index.is_some())
                                {
                                    match desktop.enter_only_virtual(&virtual_devices) {
                                        Ok(()) => {
                                            let index = host_display_state(true)
                                                .targets
                                                .into_iter()
                                                .find(|t| t.is_virtual && t.index.is_some())
                                                .and_then(|t| t.index)
                                                .unwrap_or_else(|| target.index.unwrap());
                                            params.display = u32::from(index);
                                            only_virtual = true;
                                        }
                                        Err(reason) => {
                                            let _ =
                                                notices.send(AgentMessage::DesktopSettingsFailed {
                                                    reason,
                                                });
                                        }
                                    }
                                } else {
                                    let _ = notices.send(AgentMessage::DesktopSettingsFailed {
                                        reason: "当前没有活动虚拟屏，无法切换为仅虚拟屏。".into(),
                                    });
                                }
                            } else if desktop.exit_only_virtual(notices).is_ok() {
                                only_virtual = false;
                                params.display = tsremote_capture::ALL_DISPLAYS;
                            }
                        }
                        HostDisplayAction::AddVirtual => {
                            // The background (LocalSystem) owns device changes.
                            // Reaching this branch means an older background
                            // forwarded the request unchanged.
                            let _ = notices.send(AgentMessage::DesktopSettingsFailed {
                                reason: "新增虚拟屏需要在被控端后台执行；请安装并启动 0.2.12 或更新版本的 Windows 服务后重试。".into(),
                            });
                        }
                        HostDisplayAction::RemoveVirtual { .. } => {
                            let _ = notices.send(AgentMessage::DesktopSettingsFailed {
                                reason: "删除虚拟屏需要在被控端后台执行；请安装并启动 0.2.12 或更新版本的 Windows 服务后重试。".into(),
                            });
                        }
                        HostDisplayAction::EnsureVirtualMode { .. } => {
                            // The background rewrites the driver settings and
                            // restarts the adapter; the agent only reports the
                            // new list after the refresh that follows.
                            let _ = notices.send(AgentMessage::DesktopSettingsFailed {
                                reason: "新增分辨率需要在被控端后台执行；请安装并启动 0.2.12 或更新版本的 Windows 服务后重试。".into(),
                            });
                        }
                        HostDisplayAction::Scale { percent, .. } => {
                            if !(100..=500).contains(&percent) {
                                let _ = notices.send(AgentMessage::DesktopSettingsFailed {
                                    reason: "缩放范围必须为 100% 到 500%。".into(),
                                });
                            } else {
                                let _ = notices.send(AgentMessage::DesktopSettingsFailed { reason: "Windows 显示缩放由系统设置管理；已保留请求，不在远控退出时修改系统缩放。".into() });
                            }
                        }
                    }
                    // A removed or disabled monitor must not keep the stream on
                    // a display that no longer exists: fall back to the whole
                    // desktop instead of failing every capture attempt.
                    if params.display != tsremote_capture::ALL_DISPLAYS
                        && !host_display_state(only_virtual)
                            .targets
                            .iter()
                            .any(|target| target.index.map(u32::from) == Some(params.display))
                    {
                        tracing::info!(
                            display = params.display,
                            "selected display is gone; capturing all displays"
                        );
                        params.display = tsremote_capture::ALL_DISPLAYS;
                        only_virtual = false;
                        let _ = desktop.exit_only_virtual(notices);
                        desktop.restore(notices);
                    }
                    // Any topology action invalidates DXGI duplication and
                    // composite geometry, but never restores desktop modes.
                    capturer = None;
                    encoder = None;
                    buffer = PictureBuffer::default();
                    warmup = PictureWarmup::default();
                    *lock_display(shared_display) = None;
                    next_open = Instant::now();
                    next_frame = Instant::now();
                    force_keyframe = true;
                    report_host_displays(notices, only_virtual);
                    info = screen_info(params.display);
                    let _ = notices.send(AgentMessage::ScreenInfo { info: info.clone() });
                    if only_virtual {
                        tracing::info!(
                            display = params.display,
                            "capture restricted to virtual display"
                        );
                    }
                }
                Ok(Order::Stop) => return Ok(Ended::Stopped),
                Ok(Order::Exit) => return Ok(Ended::Exiting),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(Ended::Exiting),
            }
        }
        if Instant::now() >= next_host_report {
            next_host_report = Instant::now() + Duration::from_millis(250);
            let state = host_display_state(only_virtual);
            if state != last_host_state {
                let _ = notices.send(AgentMessage::HostDisplayState {
                    state: state.clone(),
                });
                last_host_state = state;
            }
        }

        if pictures.is_closed() {
            return Ok(Ended::Exiting);
        }
        if input_desktop.has_changed().unwrap_or(true) {
            // Release desktop-bound objects before SetThreadDesktop. Never
            // encode a cached frame belonging to the desktop we just left.
            capturer = None;
            encoder = None;
            buffer = PictureBuffer::default();
            warmup = PictureWarmup::default();
            *lock_display(shared_display) = None;
            force_keyframe = true;
            next_open = Instant::now();
            next_frame = Instant::now();
            if input_desktop.attach_current().is_err() {
                std::thread::sleep(COMMAND_POLL);
                continue;
            }
        }
        if pictures.capacity() == 0 {
            // Never wait inside blocking_send: orders must still be read
            // when a viewer or pipe is stalled. No dependent frame is lost.
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        if capturer.is_none() {
            if Instant::now() < next_open {
                std::thread::sleep(COMMAND_POLL);
                continue;
            }
            next_open = Instant::now() + CAPTURE_RETRY;
            match Capturer::new(params.display) {
                Ok(opened) => {
                    *lock_display(shared_display) = Some(rect_of(&opened));
                    capture_generation = opened.generation();
                    capturer = Some(opened);
                    info = screen_info(params.display);
                    let _ = notices.send(AgentMessage::ScreenInfo { info: info.clone() });
                    if unavailable_logged {
                        tracing::info!("screen sharing resumed on the active input desktop");
                    }
                    unavailable_logged = false;
                    force_keyframe = true;
                }
                Err(e) if e.is_recoverable() => {
                    if !unavailable_logged {
                        tracing::debug!(error = %e, "waiting for a capturable desktop");
                        unavailable_logged = true;
                    }
                    continue;
                }
                Err(e) => return Err(e.to_string()),
            }
        }

        // The viewer shows the pointer itself and needs to know its shape.
        let cursor = tsremote_input::cursor_kind();
        if cursor != info.cursor {
            info.cursor = cursor;
            let _ = notices.send(AgentMessage::ScreenInfo { info: info.clone() });
        }

        // Pace to the frame rate: the capture call returns at once while the
        // desktop keeps changing.
        let now = Instant::now();
        if now < next_frame {
            // Even a 1 FPS stream must handle Stop or a quality change promptly.
            std::thread::sleep((next_frame - now).min(COMMAND_POLL));
            continue;
        }
        let interval = Duration::from_micros(1_000_000 / u64::from(params.fps));
        next_frame = if now.saturating_duration_since(next_frame) > interval * 2 {
            now + interval
        } else {
            next_frame + interval
        };

        let frame_start = Instant::now();
        let capturer = capturer.as_mut().expect("capture was opened above");
        let frame = capturer
            .capture(interval.min(MAX_CAPTURE_WAIT).as_millis().max(1) as u32)
            .map_err(|e| e.to_string())?;
        if capturer.is_recovering() {
            // Never encode the cached pre-UAC desktop as though it were new.
            // The first frame after recovery starts a new independent chain.
            buffer = PictureBuffer::default();
            encoder = None;
            force_keyframe = true;
            continue;
        }
        if capturer.generation() != capture_generation {
            capture_generation = capturer.generation();
            buffer = PictureBuffer::default();
            encoder = None;
            force_keyframe = true;
            *lock_display(shared_display) = Some(rect_of(capturer));
            info = screen_info(params.display);
            let _ = notices.send(AgentMessage::ScreenInfo { info: info.clone() });
        }
        let old_size = buffer.size;
        let fresh = buffer.update(frame, adaptive.max_width());
        if let Some(previous) = buffer.recycled.take() {
            capturer.recycle_frame(previous);
        }
        let size = buffer.size;
        if size != old_size {
            tracing::info!(width = size.0, height = size.1, "picture size");
            encoder = None;
        }
        if size.0 == 0 || !(fresh || force_keyframe || warmup.needed()) {
            continue;
        }

        let encoder = match encoder.as_mut() {
            Some(encoder) => encoder,
            None => {
                force_keyframe = true;
                encoder.insert(
                    H264Encoder::new(EncoderConfig {
                        width: size.0,
                        height: size.1,
                        fps: params.fps,
                        bitrate: params.bitrate,
                    })
                    .map_err(|e| e.to_string())?,
                )
            }
        };
        let timestamp_us = started.elapsed().as_micros() as u64;
        let encoded = encoder
            .encode(&buffer.data, timestamp_us, force_keyframe)
            .map_err(|e| e.to_string())?;
        for picture in encoded {
            if picture.data.len() > MAX_VIDEO_DATA {
                // Never silently halve the viewer's bitrate over and over:
                // that reports a high-quality setting while permanently
                // transmitting a blurry stream. An extreme unsupported mode
                // is a visible failure rather than an unreported quality cap.
                return Err(format!(
                    "编码单帧为 {:.1} MiB，超过传输上限 {} MiB；请降低视频宽度或码率上限后重试。",
                    picture.data.len() as f64 / (1024.0 * 1024.0),
                    MAX_VIDEO_DATA / (1024 * 1024),
                ));
            }
            if force_keyframe && !picture.keyframe {
                // An encoder can still have output from before the IDR
                // request. None of it may extend a chain we already lost.
                continue;
            }
            let keyframe = picture.keyframe;
            let message = AgentMessage::Video {
                frame: VideoFrameMsg {
                    width: size.0 as u16,
                    height: size.1 as u16,
                    timestamp_us: picture.timestamp_us,
                    keyframe: picture.keyframe,
                    data: picture.data,
                },
            };
            match pictures.try_send(message) {
                Ok(()) => {
                    warmup.sent(keyframe);
                    if keyframe {
                        force_keyframe = false;
                    }
                }
                Err(TrySendError::Full(_)) => {
                    // A transform may return several frames at once. If a
                    // frame cannot be queued, the next one must be an IDR.
                    adaptive.record_drop(Instant::now());
                    force_keyframe = true;
                    break;
                }
                Err(TrySendError::Closed(_)) => return Ok(Ended::Exiting),
            }
            sent += 1;
            if sent == 1 {
                tracing::info!("first picture sent");
            }
        }
        adaptive.record_frame(
            frame_start.elapsed().as_micros() as u64,
            interval.as_micros() as u64,
            Instant::now(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // DXGI limits concurrent duplications of the same output.
    static CAPTURE_TEST: Mutex<()> = Mutex::new(());

    fn request(max_width: u16, fps: u8, bitrate_kbps: u32) -> VideoRequest {
        VideoRequest {
            display: 0,
            max_width,
            fps,
            bitrate_kbps,
            keyframe: false,
        }
    }

    #[test]
    fn requests_are_limited_to_what_the_agent_supports() {
        let p = Params::of(&request(1920, 30, 4000));
        assert_eq!((p.max_width, p.fps, p.bitrate), (1920, 30, 4_000_000));
        // Nonsense values are clamped, never passed to the encoder.
        let p = Params::of(&request(1, 0, 0));
        assert_eq!((p.max_width, p.fps, p.bitrate), (320, 1, MIN_BITRATE));
        let p = Params::of(&request(0, 255, u32::MAX));
        assert_eq!((p.max_width, p.fps, p.bitrate), (65_535, 144, MAX_BITRATE));
    }

    #[test]
    fn a_static_desktop_is_rescaled_when_quality_changes() {
        let mut buffer = PictureBuffer::default();
        let frame = Frame {
            width: 640,
            height: 360,
            data: vec![127; 640 * 360 * 4],
            captured_at: Instant::now(),
        };
        assert!(buffer.update(Some(frame), 320));
        assert_eq!(buffer.size, (320, 180));
        assert_eq!(buffer.data.len(), 320 * 180 * 3 / 2);
        assert!(!buffer.update(None, 320));
        // A 75% width change used to round down to another 50% frame.
        // It must reach the requested width, even on an idle desktop.
        assert!(buffer.update(None, 480));
        assert_eq!(buffer.size, (480, 270));
        assert_eq!(buffer.data.len(), 480 * 270 * 3 / 2);
        assert!(!buffer.update(None, 480));

        // DXGI supplies no fresh frame while the desktop is unchanged.
        // Original size must still use all pixels of the cached source.
        let original = Params::of(&request(0, 30, 8000));
        assert!(buffer.update(None, original.max_width));
        assert_eq!(buffer.size, (640, 360));
        assert_eq!(buffer.data.len(), 640 * 360 * 3 / 2);
        assert!(buffer.update(None, 320));
        assert_eq!(buffer.size, (320, 180));
        // Quality changes only the converted output. Original capture pixels
        // remain intact; no host resolution or display mode is modified.
        let source = buffer.source.as_ref().unwrap();
        assert_eq!((source.width, source.height), (640, 360));
        assert_eq!(source.data.len(), 640 * 360 * 4);
    }

    #[test]
    fn repeated_driver_presents_do_not_reconvert_or_encode_an_unchanged_picture() {
        let frame = || Frame {
            width: 640,
            height: 360,
            data: vec![127; 640 * 360 * 4],
            captured_at: Instant::now(),
        };
        let mut buffer = PictureBuffer::default();
        assert!(buffer.update(Some(frame()), 640));
        assert!(!buffer.update(Some(frame()), 640));
        assert!(buffer.recycled.is_some());
        assert!(
            buffer.update(Some(frame()), 480),
            "quality changes still reprocess cached pixels"
        );
        let mut changed = frame();
        changed.data[0] = 0;
        assert!(buffer.update(Some(changed), 480));
    }

    #[test]
    fn static_picture_recovery_supplies_the_codec_a_finite_warmup() {
        use tsremote_codec::{CodecError, H264Decoder};

        let mut timestamp = 0;
        for (width, height) in [(128, 96), (256, 144), (128, 96)] {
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
            let mut decoder = H264Decoder::new().unwrap();
            let mut buffer = PictureBuffer::default();
            assert!(buffer.update(
                Some(Frame {
                    width,
                    height,
                    data: vec![127; (width * height * 4) as usize],
                    captured_at: Instant::now(),
                }),
                width,
            ));
            let mut warmup = PictureWarmup::default();
            let mut force_keyframe = true;
            let mut sent = 0;
            let mut shown = false;
            for _ in 0..8 {
                let fresh = buffer.update(None, width);
                assert!(!fresh, "the test desktop must remain unchanged");
                if !(fresh || force_keyframe || warmup.needed()) {
                    break;
                }
                timestamp += 33_333;
                for frame in encoder
                    .encode(&buffer.data, timestamp, force_keyframe)
                    .unwrap()
                {
                    if force_keyframe && !frame.keyframe {
                        continue;
                    }
                    warmup.sent(frame.keyframe);
                    if frame.keyframe {
                        force_keyframe = false;
                    }
                    sent += 1;
                    for picture in decoder.decode(&frame.data, frame.timestamp_us).unwrap() {
                        assert!(picture.coded_width >= width && picture.coded_height >= height);
                        let mut rgba = Vec::new();
                        picture.to_rgba(width, height, &mut rgba);
                        assert_eq!(rgba.len(), (width * height * 4) as usize);
                        shown = true;
                    }
                }
            }
            assert!(shown, "no {width}x{height} picture from a static recovery");
            assert!(!force_keyframe && !warmup.needed());
            assert_eq!(
                sent, 3,
                "an idle desktop must stop after IDR plus two follow-ups"
            );
        }
    }

    #[test]
    fn a_one_fps_capture_stops_without_waiting_for_the_next_picture() {
        let _turn = CAPTURE_TEST.lock().unwrap_or_else(|p| p.into_inner());
        if let Err(e) = Capturer::new(0) {
            assert!(
                std::env::var_os("TSREMOTE_REQUIRE_DISPLAY").is_none(),
                "no desktop to capture: {e}"
            );
            eprintln!("skipped: no desktop to capture ({e})");
            return;
        }
        let (picture_tx, mut picture_rx) = async_mpsc::channel(2);
        let (notice_tx, mut notice_rx) = async_mpsc::unbounded_channel();
        let display = SharedDisplay::default();
        let share = ScreenShare::spawn(picture_tx, notice_tx, display.clone()).unwrap();
        share.start(request(640, 1, 1000));
        let deadline = Instant::now() + Duration::from_secs(20);
        while picture_rx.try_recv().is_err() {
            if let Ok(AgentMessage::CaptureFailed { reason }) = notice_rx.try_recv() {
                panic!("capture failed: {reason}");
            }
            assert!(Instant::now() < deadline, "no first picture");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(lock_display(&display).is_some());
        share.stop();
        let deadline = Instant::now() + Duration::from_millis(500);
        while lock_display(&display).is_some() {
            assert!(
                Instant::now() < deadline,
                "stop waited for the one-second frame interval"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The whole capture thread against the real desktop: it produces a key
    /// frame first, another one on request, and stops when told to.
    #[test]
    fn the_capture_thread_shares_the_real_desktop() {
        let _turn = CAPTURE_TEST.lock().unwrap_or_else(|p| p.into_inner());
        if let Err(e) = Capturer::new(0) {
            assert!(
                std::env::var_os("TSREMOTE_REQUIRE_DISPLAY").is_none(),
                "no desktop to capture: {e}"
            );
            eprintln!("skipped: no desktop to capture ({e})");
            return;
        }
        let (picture_tx, mut picture_rx) = async_mpsc::channel(2);
        let (notice_tx, mut notice_rx) = async_mpsc::unbounded_channel();
        let display = SharedDisplay::default();
        let share = ScreenShare::spawn(picture_tx, notice_tx, display.clone()).unwrap();
        share.start(request(1280, 20, 2000));

        let mut infos: Vec<ScreenInfo> = Vec::new();
        let mut next = |what: &str| -> VideoFrameMsg {
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                match picture_rx.try_recv() {
                    Ok(AgentMessage::Video { frame }) => return frame,
                    Ok(other) => panic!("unexpected message: {other:?}"),
                    Err(_) => {
                        match notice_rx.try_recv() {
                            Ok(AgentMessage::ScreenInfo { info }) => infos.push(info),
                            Ok(AgentMessage::DesktopState { .. }) => {}
                            Ok(AgentMessage::SecurityState { .. }) => {}
                            Ok(AgentMessage::HostDevicesState { .. }) => {}
                            Ok(AgentMessage::HostDisplayState { .. }) => {}
                            Ok(notice) => {
                                panic!("capture failed while waiting for {what}: {notice:?}")
                            }
                            Err(_) => {}
                        }
                        assert!(Instant::now() < deadline, "timed out waiting for {what}");
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            }
        };

        let first = next("the first picture");
        assert!(first.keyframe, "the first picture must decode on its own");
        assert!(first.width <= 1280 && first.width >= 320);
        assert!(first.width % 2 == 0 && first.height % 2 == 0);
        assert!(tsremote_codec::contains_keyframe(&first.data));

        // A key frame on request, even if the desktop does not change.
        share.start(VideoRequest {
            keyframe: true,
            ..request(1280, 20, 2000)
        });
        let mut found = false;
        for _ in 0..200 {
            if next("the requested key frame").keyframe {
                found = true;
                break;
            }
        }
        assert!(found, "no key frame after asking for one");

        // The pictures decode.
        let mut decoder = tsremote_codec::H264Decoder::new().unwrap();
        let decoded = decoder.decode(&first.data, first.timestamp_us).unwrap();
        if let Some(picture) = decoded.first() {
            let mut rgba = Vec::new();
            picture.to_rgba(u32::from(first.width), u32::from(first.height), &mut rgba);
            assert_eq!(
                rgba.len(),
                usize::from(first.width) * usize::from(first.height) * 4
            );
        }

        // Changing source quality while the capture thread is running must
        // produce the exact even stream size and start an independent chain.
        // A static desktop still supplies the cached pixels for each change.
        let shared_rect = lock_display(&display).expect("the shared display");
        for width in [640, 960, 0] {
            let expected = tsremote_codec::convert::limited_size(
                shared_rect.width,
                shared_rect.height,
                u32::from(width),
            );
            share.start(request(width, 20, 2000));
            let mut changed = None;
            for _ in 0..20 {
                let picture = next("the changed picture size");
                if picture.keyframe
                    && (u32::from(picture.width), u32::from(picture.height)) == expected
                {
                    changed = Some(picture);
                    break;
                }
            }
            let picture = changed.expect("quality change did not produce the requested frame size");
            assert!(tsremote_codec::contains_keyframe(&picture.data));
        }

        // The viewer was told what is shared, and mouse events are mapped
        // to that display while it is.
        let first_info = infos.first().expect("a description of the screen");
        assert_eq!(first_info.display, 0);
        assert!(!first_info.displays.is_empty());
        assert!(first_info.displays.iter().filter(|d| d.primary).count() <= 1);
        let rect = lock_display(&display).expect("the shared display");
        assert!(rect.width >= 320 && rect.height >= 200, "{rect:?}");

        // Fill the output queue without reading it. Stop must still be
        // processed; a blocking picture send used to trap this thread.
        for _ in 0..12 {
            share.start(VideoRequest {
                keyframe: true,
                ..request(1280, 20, 2000)
            });
            std::thread::sleep(Duration::from_millis(100));
        }
        share.stop();
        let deadline = Instant::now() + Duration::from_secs(3);
        while lock_display(&display).is_some() {
            assert!(
                Instant::now() < deadline,
                "stop was blocked behind pictures that the viewer is not reading"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        // Whatever was already under way arrives; then it is quiet.
        while picture_rx.try_recv().is_ok() {}
        std::thread::sleep(Duration::from_millis(500));
        assert!(
            picture_rx.try_recv().is_err(),
            "pictures after sharing stopped"
        );
        assert!(lock_display(&display).is_none());
    }

    #[test]
    fn quality_and_adaptive_scale_adjust_frame_size() {
        assert_eq!(quality_max_width(1920, 8_000_000), 1920);
        assert_eq!(quality_max_width(1920, 4_000_000), 1600);
        assert_eq!(quality_max_width(1920, 2_000_000), 1280);
        assert_eq!(quality_max_width(1920, 1_000_000), 960);
        assert_eq!(quality_max_width(65_535, 1_000_000), 65_535);

        let params = Params::of(&request(1920, 60, 8000));
        let mut adaptive = AdaptiveScale::new(&params);
        assert_eq!(adaptive.max_width(), 1920);
        let t1 = adaptive.last_change + Duration::from_secs(3);
        for _ in 0..6 {
            adaptive.record_frame(40_000, 16_666, t1);
        }
        assert_eq!(adaptive.max_width(), 1600);
        let t2 = t1 + Duration::from_secs(6);
        for _ in 0..30 {
            adaptive.record_frame(5_000, 16_666, t2);
        }
        assert_eq!(adaptive.max_width(), 1920);
    }
}
