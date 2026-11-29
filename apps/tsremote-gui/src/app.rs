//! The window of TS Remote.

mod control_center;
mod display_controls;
mod display_windows;
mod floating;
mod local_settings;
mod microphone_controls;
mod workspace;

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText};
use tsremote_ipc::control::{AgentView, DeviceView, ListenerView, SessionView, StatusInfo};
use tsremote_platform::clipboard::TextWatcher;
use tsremote_protocol::limits::MAX_CLIPBOARD_BYTES;
use tsremote_protocol::message::{DesktopMode, HostDisplayTarget, VideoRequest};
use tsremote_session::{Direction, SessionState};

use crate::backend::{Backend, Command, Quality, Viewing};
use crate::keyboard::KeyboardCapture;
use crate::remote::{self, InputMapper, RateMeter};
use crate::settings::Preferences;
use crate::transfers::TransferState;

const GREEN: Color32 = Color32::from_rgb(74, 222, 128);
const AMBER: Color32 = Color32::from_rgb(251, 191, 36);
const RED: Color32 = Color32::from_rgb(251, 113, 133);

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum ViewScale {
    #[default]
    Fit,
    ActualPixels,
    Percent(u16),
}

fn displayed_size(
    source: egui::Vec2,
    available: egui::Vec2,
    scale: ViewScale,
    pixels_per_point: f32,
) -> egui::Vec2 {
    match scale {
        ViewScale::Fit => {
            let factor = (available.x / source.x.max(1.0))
                .min(available.y / source.y.max(1.0))
                .max(0.0);
            source * factor
        }
        ViewScale::ActualPixels => source / pixels_per_point.max(0.01),
        ViewScale::Percent(percent) => {
            source * (f32::from(percent.clamp(25, 400)) / 100.0) / pixels_per_point.max(0.01)
        }
    }
}

fn keyboard_to_remote(control: bool, focused: bool, popup_open: bool) -> bool {
    control && focused && !popup_open
}

fn clipboard_text_for_paste(text: Option<String>) -> tsremote_platform::Result<String> {
    text.filter(|text| {
        !text.is_empty() && text.len() <= MAX_CLIPBOARD_BYTES && !text.contains('\0')
    })
    .ok_or_else(|| {
        tsremote_platform::PlatformError::InvalidArgument(
            "剪贴板中没有可同步的文本，或文本超过同步限制".into(),
        )
    })
}

fn suppress_paste_presses(events: &mut Vec<tsremote_protocol::input::InputEvent>) {
    // A prior frame may already have sent the press. Preserve releases even
    // when this repeated paste cannot read the clipboard.
    events.retain(|event| {
        !matches!(
            event,
            tsremote_protocol::input::InputEvent::Key {
                vk: 0x56 | 0x2d,
                down: true,
            }
        )
    });
}

fn enable_picture_keyboard(
    ui: &egui::Ui,
    response: &egui::Response,
    visible: egui::Rect,
    local_ime: bool,
) {
    let ime_cursor = ui
        .input(|input| input.pointer.hover_pos())
        .filter(|point| visible.contains(*point))
        .unwrap_or(visible.left_top());
    ui.output_mut(|output| {
        output.ime = local_ime.then_some(egui::output::IMEOutput {
            purpose: egui::IMEPurpose::Normal,
            rect: visible,
            cursor_rect: egui::Rect::from_min_size(ime_cursor, egui::vec2(1.0, 20.0)),
            should_interrupt_composition: false,
        });
    });
    ui.memory_mut(|memory| {
        memory.set_focus_lock_filter(
            response.id,
            egui::EventFilter {
                tab: true,
                horizontal_arrows: true,
                vertical_arrows: true,
                escape: true,
            },
        );
    });
}

fn sound_for_view(default_sound: bool, same_computer: bool, restored_audio: Option<bool>) -> bool {
    restored_audio.unwrap_or(default_sound) && !same_computer
}

fn scale_of(percent: u16) -> ViewScale {
    match percent {
        0 => ViewScale::Fit,
        100 => ViewScale::ActualPixels,
        other => ViewScale::Percent(other.clamp(25, 400)),
    }
}

fn scale_label(percent: u16) -> String {
    if percent == 0 {
        "适应窗口".to_owned()
    } else {
        format!("{percent}%")
    }
}

fn mode_for_resolution(
    supported: &[DesktopMode],
    width: u32,
    height: u32,
    refresh_hz: u32,
) -> Option<DesktopMode> {
    supported
        .iter()
        .copied()
        .filter(|mode| mode.width == width && mode.height == height)
        .min_by_key(|mode| mode.refresh_hz.abs_diff(refresh_hz))
}

/// Local toolbar/menu input must never also operate the remote desktop.
fn screen_events(
    events: &[egui::Event],
    keyboard: bool,
    pointer: bool,
    visible: egui::Rect,
) -> Vec<egui::Event> {
    events
        .iter()
        .filter(|event| match event {
            egui::Event::Key { .. }
            | egui::Event::Text(_)
            | egui::Event::Copy
            | egui::Event::Cut
            | egui::Event::Paste(_)
            | egui::Event::PasteImage(_)
            | egui::Event::Ime(_)
            | egui::Event::ModifiersChanged(_) => keyboard,
            egui::Event::PointerButton { pos, pressed, .. } => {
                pointer && (!pressed || visible.contains(*pos))
            }
            egui::Event::PointerMoved(_)
            | egui::Event::PointerGone
            | egui::Event::MouseWheel { .. } => pointer,
            egui::Event::WindowFocused(false) => true,
            _ => false,
        })
        .cloned()
        .collect()
}

fn strip_hook_handled_events(
    events: &mut Vec<egui::Event>,
    hook_active: bool,
    block_win_fallback: bool,
) {
    events.retain(|event| {
        if hook_active
            && matches!(
                event,
                egui::Event::Key { .. }
                    | egui::Event::Copy
                    | egui::Event::Cut
                    | egui::Event::Paste(_)
                    | egui::Event::PasteImage(_)
            )
        {
            return false;
        }
        if !hook_active
            && block_win_fallback
            && matches!(
                event,
                egui::Event::Key {
                    key: egui::Key::SuperLeft | egui::Key::SuperRight,
                    ..
                }
            )
        {
            return false;
        }
        true
    });
}

#[allow(dead_code)]
fn paint_remote_picture(
    ui: &mut egui::Ui,
    texture: egui::TextureId,
    source: egui::Vec2,
    scale: ViewScale,
    available: egui::Vec2,
    control: bool,
) -> (egui::Rect, egui::Response, egui::Rect) {
    paint_remote_picture_uv(
        ui,
        texture,
        source,
        scale,
        available,
        control,
        egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
    )
}

#[allow(clippy::too_many_arguments)]
fn paint_remote_picture_uv(
    ui: &mut egui::Ui,
    texture: egui::TextureId,
    source: egui::Vec2,
    scale: ViewScale,
    available: egui::Vec2,
    control: bool,
    uv: egui::Rect,
) -> (egui::Rect, egui::Response, egui::Rect) {
    let size = displayed_size(source, available, scale, ui.ctx().pixels_per_point());
    let draw = |ui: &mut egui::Ui, viewport: egui::Vec2| {
        let (area, response) =
            ui.allocate_exact_size(size.max(viewport), egui::Sense::click_and_drag());
        let picture = egui::Rect::from_center_size(area.center(), size);
        let painter = ui.painter_at(area);
        painter.rect_filled(area, 6.0, Color32::from_rgb(6, 12, 23));
        painter.image(texture, picture, uv, Color32::WHITE);
        (picture, response, picture.intersect(ui.clip_rect()))
    };
    match scale {
        ViewScale::Fit => draw(ui, available),
        ViewScale::ActualPixels | ViewScale::Percent(_) => {
            egui::ScrollArea::both()
                .id_salt("remote-original-pixels")
                .auto_shrink([false, false])
                .max_width(available.x)
                .max_height(available.y)
                // Dragging or scrolling the picture controls the remote device.
                // In 100% mode, use the visible scroll bars to pan locally.
                .scroll_source(if control {
                    egui::scroll_area::ScrollSource::SCROLL_BAR
                } else {
                    egui::scroll_area::ScrollSource::ALL
                })
                .show_viewport(ui, |ui, viewport| draw(ui, viewport.size()))
                .inner
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Devices,
    Sessions,
    Paired,
    Log,
    /// The screen of the device being controlled.
    Screen,
    Settings,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum ScreenMenu {
    #[default]
    None,
    Display,
    Picture,
    CustomQuality,
    Window,
    Sound,
    Security,
    Peripherals,
    Tools,
    More,
}

/// A virtual monitor that should take the controlled computer's own
/// resolution: either the one the user asked for, or the one that appeared
/// after "＋ 虚拟屏".
pub(super) struct VirtualFollow {
    pub(super) local_id: u64,
    pub(super) started: Instant,
    /// Virtual monitors present when the request was made. A larger count means
    /// the requested monitor has arrived.
    pub(super) before: usize,
    /// Explicit monitor; `None` waits for the next virtual monitor.
    pub(super) display: Option<u8>,
}

pub struct App {
    backend: Backend,
    tab: Tab,
    home: crate::home::State,
    selected_session: Option<u64>,
    message: String,
    /// Add the firewall rule when installing the service.
    install_firewall: bool,
    /// Waiting for a second click on "Uninstall".
    confirm_uninstall: bool,
    /// Device to control as soon as the service is reachable
    /// (`tsremote view <device>`).
    auto_view: Option<String>,
    /// Session whose remote screen was shown in the previous frame.
    viewed: Option<u64>,
    /// The remote picture as drawn.
    texture: Option<egui::TextureHandle>,
    shared_texture: Option<std::sync::Arc<std::sync::Mutex<Option<egui::TextureHandle>>>>,
    picture_samples: Option<floating::PictureSamples>,
    shared_picture_samples:
        Option<std::sync::Arc<std::sync::Mutex<Option<floating::PictureSamples>>>>,
    last_picture_layout: Option<(egui::Rect, egui::Rect)>,
    display_windows: Vec<display_windows::DisplayWindow>,
    selected_display: Option<u8>,
    borrowed_view: bool,
    display_detach_request: Option<(u8, Option<egui::Pos2>)>,
    /// Pending "virtual monitor uses the controlled computer's resolution".
    virtual_follow: Option<VirtualFollow>,
    /// Translates what happens over the picture into remote input.
    mapper: InputMapper,
    /// Follows the local clipboard while a remote screen is controlled.
    clipboard: Option<TextWatcher>,
    pending_clipboard: Option<(String, Instant)>,
    local_work: Option<std::sync::mpsc::Receiver<Result<String, String>>>,
    local_work_result: Option<String>,
    microphone: Option<crate::microphone::MicrophoneStream>,
    microphone_requested: bool,
    microphone_output: Option<String>,
    meter: RateMeter,
    preferences: Preferences,
    instance: Option<String>,
    keyboard: KeyboardCapture,
    raw_keyboard: bool,
    /// The native hook failed once; the user is told once per window.
    keyboard_warning_shown: bool,
    keyboard_waker_set: bool,
    screen_menu: ScreenMenu,
    show_shortcut_config: bool,
    show_custom_quality: bool,
    control_center_open: bool,
    keyboard_released: bool,
    ball_position: Option<egui::Pos2>,
    /// Per-display follow-local-resolution flags keyed by `(session, display)`.
    /// Each remote monitor keeps its own setting independently.
    follow_local_display: std::collections::HashMap<(u64, u8), bool>,
    follow_attempt: Option<(u64, u8, u32, u32)>,
    virtual_mode_requested: Option<(u64, u8, u32, u32)>,
    follow_candidate: Option<((u32, u32), Instant)>,
    show_network: bool,
    small_window: bool,
    normal_window_size: Option<egui::Vec2>,
    last_notice: Option<(crate::backend::Notice, Instant)>,
    /// Send keyboard and mouse to the remote device (off: only watch).
    control: bool,
    /// Play the sound of the remote device.
    sound: bool,
    fullscreen: bool,
    view_scale: ViewScale,
    recovery_requested: Option<Instant>,
    quality_draft: Option<Quality>,
    remote_workspace: Option<workspace::RemoteWorkspace>,
    remote_child: bool,
    remote_closed: bool,
    tray_available: bool,
    saved_preferences: Preferences,
    pending_remove: HashSet<String>,
}

fn millis(micros: Option<u64>) -> String {
    match micros {
        Some(m) if m < 10_000 => format!("{:.2} ms", m as f64 / 1000.0),
        Some(m) => format!("{:.1} ms", m as f64 / 1000.0),
        None => "-".to_owned(),
    }
}

fn dot(ui: &mut egui::Ui, color: Color32, text: impl Into<String>) {
    ui.label(RichText::new("●").color(color));
    ui.label(text.into());
}

fn state_label(state: &SessionState) -> (Color32, String) {
    match state {
        SessionState::Active => (GREEN, "active".to_owned()),
        SessionState::Connecting => (AMBER, "connecting".to_owned()),
        SessionState::Reconnecting { attempt, .. } => {
            (AMBER, format!("reconnecting (attempt {attempt})"))
        }
        SessionState::AwaitingPeer { remaining_ms } => (
            AMBER,
            format!("peer disconnected ({} s left)", remaining_ms / 1000),
        ),
        SessionState::Closed { reason } => (RED, format!("closed: {reason}")),
    }
}

/// Identifier the service accepts for a tailnet device.
fn device_target(view: &DeviceView) -> String {
    if view.device.stable_id.is_empty() {
        view.device.name.clone()
    } else {
        view.device.stable_id.clone()
    }
}

fn administrator_agent(status: &StatusInfo) -> bool {
    matches!(&status.agent, AgentView::Connected { desktop, .. } if desktop.elevated)
}

impl App {
    pub fn new(
        backend: Backend,
        view: Option<String>,
        instance: Option<String>,
        preferences: Preferences,
    ) -> Self {
        backend.set_auto_recover(preferences.auto_recover);
        backend.set_volume(preferences.volume);
        let view_scale = scale_of(preferences.scale_percent);
        let control = preferences.default_control;
        let sound = preferences.default_sound;
        let saved_preferences = preferences.clone();
        let keyboard = KeyboardCapture::new();
        keyboard.set_local_shortcuts(&preferences.local_shortcuts);
        Self {
            backend,
            tab: Tab::Devices,
            home: crate::home::State::default(),
            selected_session: None,
            message: String::new(),
            install_firewall: true,
            confirm_uninstall: false,
            auto_view: view,
            viewed: None,
            texture: None,
            shared_texture: None,
            picture_samples: None,
            shared_picture_samples: None,
            last_picture_layout: None,
            display_windows: Vec::new(),
            selected_display: None,
            borrowed_view: false,
            display_detach_request: None,
            virtual_follow: None,
            mapper: InputMapper::default(),
            clipboard: None,
            pending_clipboard: None,
            local_work: None,
            local_work_result: None,
            microphone: None,
            microphone_requested: false,
            microphone_output: None,
            meter: RateMeter::default(),
            preferences,
            instance,
            keyboard,
            raw_keyboard: false,
            keyboard_warning_shown: false,
            keyboard_waker_set: false,
            screen_menu: ScreenMenu::default(),
            show_shortcut_config: false,
            show_custom_quality: false,
            control_center_open: false,
            keyboard_released: false,
            ball_position: None,
            follow_local_display: std::collections::HashMap::new(),
            follow_attempt: None,
            virtual_mode_requested: None,
            follow_candidate: None,
            show_network: false,
            small_window: false,
            normal_window_size: None,
            last_notice: None,
            control,
            sound,
            fullscreen: false,
            view_scale,
            recovery_requested: None,
            quality_draft: None,
            remote_workspace: None,
            remote_child: false,
            remote_closed: false,
            tray_available: false,
            saved_preferences,
            pending_remove: HashSet::new(),
        }
    }

    /// The session selected in the list, when files can be sent on it.
    fn selected_outgoing(&self) -> Option<(u64, String)> {
        let selected = self.selected_session?;
        self.backend.read(|m| {
            m.sessions
                .iter()
                .map(|s| &s.session)
                .find(|s| {
                    s.local_id == selected
                        && s.direction == Direction::Outgoing
                        && s.state.is_active()
                })
                .map(|s| (s.local_id, s.peer_name.clone()))
        })
    }

    fn quality(&self) -> Quality {
        self.preferences.quality()
    }

    fn header(&mut self, ui: &mut egui::Ui, status: &StatusInfo) {
        ui.horizontal_wrapped(|ui| {
            ui.heading("TS Remote");
            ui.label(format!("窗口 v{} · 后台 v{}", tsremote_core::version::VERSION, status.app_version));
            ui.separator();
            ui.label(format!(
                "{}  [{}]",
                status.device_name,
                status.device_id.short()
            ))
            .on_hover_text(format!(
                "Device id (compare when pairing):\n{}",
                status.fingerprint
            ));
            if status.mode == "service" {
                ui.label(RichText::new("Windows 服务").color(GREEN))
                    .on_hover_text("随 Windows 启动。远程查看与控制需要用户已登录并解锁桌面。");
                if matches!(status.agent, AgentView::Connected { .. }) {
                    let secure = matches!(&status.agent, AgentView::Connected { desktop, .. } if desktop.secure_desktop);
                    ui.label(RichText::new(if secure {
                        "完整控制 / UAC 桌面已启用"
                    } else if administrator_agent(status) {
                        "管理员控制已启用"
                    } else {
                        "普通权限控制"
                    }).color(if administrator_agent(status) { GREEN } else { AMBER }))
                        .on_hover_text("安装服务后，桌面控制进程使用系统权限，可跟随普通桌面与 UAC 授权桌面。首次安装需在被控端本机批准。");
                }
                if self.confirm_uninstall {
                    if ui
                        .small_button(RichText::new("确认卸载").color(RED))
                        .clicked()
                    {
                        self.backend.send(Command::UninstallService);
                        self.confirm_uninstall = false;
                    }
                    if ui.small_button("保留").clicked() {
                        self.confirm_uninstall = false;
                    }
                } else if ui.small_button("卸载…").clicked() {
                    self.confirm_uninstall = true;
                }
            } else {
                ui.label(RichText::new(if administrator_agent(status) {
                    "管理员控制已启用"
                } else {
                    "普通权限控制"
                }).color(if administrator_agent(status) { GREEN } else { AMBER }))
                    .on_hover_text(
                        "后台随当前用户运行，注销时停止。启用管理员控制后，可操作本机普通桌面上的管理员应用。",
                    );
                if !administrator_agent(status)
                    && ui.small_button("启用管理员控制…")
                        .on_hover_text("请在这台电脑上批准 Windows 管理员授权。后台将重启，当前会话会短暂断开，配对保留。")
                        .clicked()
                {
                    self.backend.send(Command::StartElevatedUserService);
                }
                if ui.small_button("停止后台").clicked() {
                    self.backend.send(Command::StopUserService);
                }
                if ui
                    .small_button("安装为服务…")
                    .on_hover_text("需要 Windows 管理员授权，并添加仅限 Tailscale 地址的防火墙规则。")
                    .clicked()
                {
                    self.backend.send(Command::StopUserService);
                    self.backend.send(Command::InstallService { firewall: true });
                }
            }
        });
        let compatibility = tsremote_core::version::background_compatible(
            &status.app_version,
            tsremote_core::version::MIN_BACKGROUND_VERSION,
        );
        if compatibility == Ok(false) {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(AMBER, format!("后台 v{} 低于本版最低兼容版本 v{}，需要更新后台。", status.app_version, tsremote_core::version::MIN_BACKGROUND_VERSION));
                if ui.button(format!("将后台更新为 v{}…", tsremote_core::version::VERSION))
                    .on_hover_text("使用当前窗口所在目录的程序更新后台，需要本机管理员授权，连接会短暂断开。若安装目录的旧窗口仍打开，请先关闭它。")
                    .clicked()
                {
                    if status.mode == "service" {
                        self.backend.send(Command::InstallService { firewall: self.install_firewall });
                    } else {
                        self.backend.send(Command::StartElevatedUserService);
                    }
                }
            });
        } else if let Err(error) = compatibility {
            ui.colored_label(AMBER, format!("无法确认后台兼容性，未替换后台：{error}"));
        } else if status.app_version != tsremote_core::version::VERSION {
            ui.small(format!(
                "界面 v{} · 后台 v{}（兼容，继续复用后台）",
                tsremote_core::version::VERSION,
                status.app_version
            ));
        }
        ui.horizontal_wrapped(|ui| {
            let ts = &status.tailscale;
            if !ts.available {
                dot(
                    ui,
                    RED,
                    format!(
                        "Tailscale unavailable: {}",
                        ts.error.clone().unwrap_or_default()
                    ),
                );
            } else if ts.backend == "running" {
                dot(
                    ui,
                    GREEN,
                    format!(
                        "Tailscale: {} ({}), {} of {} devices online",
                        ts.self_name.clone().unwrap_or_default(),
                        ts.self_address.clone().unwrap_or_default(),
                        ts.peers_online,
                        ts.peers_total
                    ),
                );
            } else {
                dot(
                    ui,
                    AMBER,
                    format!("Tailscale is {}. {}", ts.backend, ts.hint),
                );
            }
            ui.separator();
            match &status.listener {
                ListenerView::Listening { addr } => dot(ui, GREEN, format!("Listening on {addr}")),
                ListenerView::Starting => dot(ui, AMBER, "Listener starting"),
                ListenerView::Waiting { reason } => {
                    dot(ui, RED, format!("Not listening: {reason}"))
                }
            }
            ui.separator();
            match &status.agent {
                AgentView::Connected { user, desktop, .. } => dot(
                    ui,
                    GREEN,
                    format!(
                        "桌面控制：{user}，{}×{} · {}",
                        desktop.primary_width,
                        desktop.primary_height,
                        if desktop.secure_desktop {
                            "系统权限 / UAC 桌面"
                        } else if desktop.elevated {
                            "管理员权限"
                        } else {
                            "普通权限"
                        }
                    ),
                ),
                AgentView::Starting { .. } => dot(ui, AMBER, "Desktop agent starting"),
                AgentView::NoInteractiveSession => {
                    dot(ui, AMBER, "Desktop agent: nobody is logged on")
                }
                AgentView::Disabled => dot(ui, AMBER, "Desktop agent disabled"),
                AgentView::Failed { reason } => dot(ui, RED, format!("Desktop agent: {reason}")),
            }
        });
        if let Some(warning) = self.backend.read(|model| model.input_warning.clone()) {
            ui.horizontal_wrapped(|ui| {
                dot(ui, AMBER, warning);
                ui.weak("This warning concerns control of this computer.");
            });
        }
    }

    fn devices_tab(&mut self, ui: &mut egui::Ui) {
        let (mut devices, error, status, sessions, paired, viewing) = self.backend.read(|m| {
            (
                m.devices.clone(),
                m.devices_error.clone(),
                m.status.clone(),
                m.sessions.clone(),
                m.trusted.len(),
                m.viewing.clone(),
            )
        });
        let Some(status) = status else {
            return;
        };
        for view in devices.iter().filter(|view| !view.incoming_allowed) {
            let id = device_target(view);
            if self.pending_remove.remove(&id) {
                self.preferences.hide_device(&id);
                self.save_preferences();
            }
        }
        devices.retain(|view| {
            view.device.is_self || !self.preferences.is_device_hidden(&device_target(view))
        });
        let outgoing: Vec<u64> = sessions
            .iter()
            .filter(|view| {
                view.session.direction == Direction::Outgoing && view.session.state.is_active()
            })
            .map(|view| view.session.local_id)
            .collect();
        let model = crate::home::Model {
            devices: &devices,
            status: &status,
            sessions: sessions.len(),
            paired,
            viewing: viewing.as_ref().map(|view| view.peer.as_str()),
            error: error.as_deref(),
        };
        let active = match self.tab {
            Tab::Devices => crate::home::Page::Devices,
            Tab::Sessions => crate::home::Page::Sessions,
            Tab::Paired => crate::home::Page::Paired,
            Tab::Log => crate::home::Page::Log,
            Tab::Settings => crate::home::Page::Settings,
            Tab::Screen => crate::home::Page::Screen,
        };
        let mut actions = Vec::new();
        ui.horizontal_top(|ui| {
            egui::Frame::NONE
                .fill(Color32::from_rgb(243, 246, 251))
                .inner_margin(16)
                .corner_radius(14)
                .show(ui, |ui| {
                    ui.set_width(226.0);
                    ui.set_min_height(ui.available_height().max(360.0));
                    actions.extend(crate::home::show_sidebar(
                        ui,
                        &mut self.home,
                        &model,
                        active,
                    ));
                });
            ui.add_space(12.0);
            egui::Frame::NONE
                .fill(Color32::WHITE)
                .stroke(egui::Stroke::new(1.0, Color32::from_rgb(226, 232, 241)))
                .inner_margin(22)
                .corner_radius(14)
                .show(ui, |ui| {
                    ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                        ui.set_width(ui.available_width());
                        ui.set_min_height(ui.available_height().max(360.0));
                        match self.tab {
                            Tab::Devices => {
                                egui::ScrollArea::vertical()
                                    .id_salt("device-detail-page")
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        actions.extend(crate::home::show_detail(
                                            ui,
                                            &mut self.home,
                                            &model,
                                        ));
                                    });
                            }
                            Tab::Sessions => {
                                ui.heading("会话");
                                self.sessions_tab(ui);
                            }
                            Tab::Paired => {
                                self.paired_tab(ui);
                            }
                            Tab::Log => {
                                ui.heading("运行日志");
                                self.log_tab(ui);
                            }
                            Tab::Settings => self.settings_tab(ui),
                            Tab::Screen => self.tab = Tab::Devices,
                        }
                    });
                });
        });
        for action in actions {
            use crate::home::{Action, Page};
            match action {
                Action::Navigate(page) => {
                    self.tab = match page {
                        Page::Devices => Tab::Devices,
                        Page::Sessions => Tab::Sessions,
                        Page::Paired => Tab::Paired,
                        Page::Log => Tab::Log,
                        Page::Settings => Tab::Settings,
                        Page::Screen => Tab::Screen,
                    }
                }
                Action::Refresh { rediscover } => {
                    if rediscover {
                        self.preferences.rediscover();
                        self.save_preferences();
                    }
                    self.backend.send(Command::Refresh);
                }
                Action::Control { target, local_id } => {
                    let _ = local_id;
                    self.open_remote_workspace(ui.ctx(), target);
                }
                Action::ControlInNewWindow { target } => {
                    self.open_remote_workspace(ui.ctx(), target);
                }
                Action::Connect { target, code } => self.backend.send(Command::Connect {
                    target,
                    pairing_code: code,
                }),
                Action::Disconnect(local_id) => self.backend.send(Command::Disconnect { local_id }),
                Action::SendFiles(local_id) => {
                    if let Some(view) = sessions.iter().find(|view| {
                        view.session.local_id == local_id && outgoing.contains(&local_id)
                    }) {
                        self.backend
                            .transfers()
                            .pick(local_id, format!("发送文件到 {}", view.session.peer_name));
                    } else {
                        self.tab = Tab::Sessions;
                        self.selected_session = Some(local_id);
                    }
                }
                Action::Ping(target) => self.backend.send(Command::Ping { target }),
                Action::Remove(target) => {
                    self.backend.send(Command::SetIncomingAllowed {
                        device: target.clone(),
                        allowed: false,
                    });
                    self.pending_remove.insert(target);
                    self.backend.notify(
                        true,
                        "正在撤销设备的本机控制权限；确认后将从列表中移除。".to_owned(),
                    );
                }
                Action::SetIncomingAllowed { device, allowed } => self
                    .backend
                    .send(Command::SetIncomingAllowed { device, allowed }),
            }
        }
        if self.home.show_backend {
            let mut open = true;
            egui::Window::new("本机状态与后台管理")
                .open(&mut open)
                .default_width(760.0)
                .resizable(true)
                .vscroll(true)
                .show(ui.ctx(), |ui| {
                    self.header(ui, &status);
                    ui.separator();
                    self.local_virtual_display_controls(ui);
                });
            self.home.show_backend = open;
        }
    }

    fn sessions_tab(&mut self, ui: &mut egui::Ui) {
        let sessions: Vec<SessionView> = self.backend.read(|m| m.sessions.clone());
        if sessions.is_empty() {
            ui.weak("暂无会话。请在左侧选择 Tailscale 设备并连接。");
            return;
        }
        if self
            .selected_session
            .is_none_or(|id| !sessions.iter().any(|s| s.session.local_id == id))
        {
            self.selected_session = sessions.first().map(|s| s.session.local_id);
        }
        egui::ScrollArea::both()
            .id_salt("sessions-table-scroll")
            .max_width(ui.available_width())
            .max_height((ui.available_height() * 0.55).max(80.0))
            .min_scrolled_height(0.0)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                egui::Grid::new("sessions")
                    .striped(true)
                    .num_columns(9)
                    .spacing([14.0, 6.0])
                    .show(ui, |ui| {
                        for title in [
                            "",
                            "设备",
                            "方向",
                            "状态",
                            "延迟",
                            "平均延迟",
                            "网络路径",
                            "重连次数",
                            "",
                        ] {
                            ui.strong(title);
                        }
                        ui.end_row();
                        for view in &sessions {
                            let s = &view.session;
                            ui.radio_value(
                                &mut self.selected_session,
                                Some(s.local_id),
                                s.local_id.to_string(),
                            );
                            ui.label(if s.peer_name.is_empty() {
                                s.peer_device_id.short()
                            } else {
                                s.peer_name.clone()
                            })
                            .on_hover_text(format!(
                                "设备标识：{}\n远端地址：{}",
                                s.peer_device_id.fingerprint(),
                                s.remote_addr.map(|a| a.to_string()).unwrap_or_default()
                            ));
                            ui.label(match s.direction {
                                Direction::Outgoing => "本机发起",
                                Direction::Incoming => "对端发起",
                            });
                            let (color, text) = state_label(&s.state);
                            ui.colored_label(
                                color,
                                format!(
                                    "{text}{}",
                                    if s.resumed && s.state.is_active() {
                                        "（已恢复）"
                                    } else {
                                        ""
                                    }
                                ),
                            );
                            ui.monospace(millis(s.rtt.last_micros));
                            ui.monospace(millis(s.rtt.avg_micros));
                            ui.label(view.path.to_string());
                            ui.label(s.reconnects.to_string());
                            ui.horizontal(|ui| {
                                if s.direction == Direction::Outgoing
                                    && s.state.is_active()
                                    && ui.button("进入桌面").clicked()
                                {
                                    self.open_remote_workspace(
                                        ui.ctx(),
                                        s.tailscale_node_id
                                            .clone()
                                            .unwrap_or_else(|| s.peer_name.clone()),
                                    );
                                }
                                if s.direction == Direction::Outgoing
                                    && s.state.is_active()
                                    && ui.button("发送文件…").clicked()
                                {
                                    self.backend
                                        .transfers()
                                        .pick(s.local_id, format!("发送文件到 {}", s.peer_name));
                                }
                                if ui.button("断开连接").clicked() {
                                    self.backend.send(Command::Disconnect {
                                        local_id: s.local_id,
                                    });
                                }
                            });
                            ui.end_row();
                        }
                    });
            });
        ui.separator();
        if let Some(local_id) = self.selected_session {
            ui.horizontal(|ui| {
                ui.label(format!("会话 #{local_id} 消息"));
                let edit_width = (ui.available_width() - 68.0).clamp(40.0, 360.0);
                let edit =
                    ui.add(egui::TextEdit::singleline(&mut self.message).desired_width(edit_width));
                let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if (ui.button("发送").clicked() || enter) && !self.message.is_empty() {
                    self.backend.send(Command::SendText {
                        local_id,
                        text: std::mem::take(&mut self.message),
                    });
                }
            });
            ui.weak("收到的消息显示在运行日志中。");
        }
        ui.add_space(6.0);
        egui::ScrollArea::both()
            .id_salt("sessions-files-scroll")
            .max_width(ui.available_width())
            .max_height(ui.available_height().max(40.0))
            .min_scrolled_height(0.0)
            .auto_shrink([false, true])
            .show(ui, |ui| self.transfers_strip(ui));
    }

    /// Sends keyboard and mouse events to the device whose screen is shown.
    fn send_input(&self, local_id: u64, events: Vec<tsremote_protocol::input::InputEvent>) {
        if !events.is_empty() {
            self.backend.send(Command::Input { local_id, events });
        }
    }

    /// Lets go of every key and button that is held down on the remote
    /// device.
    fn release_remote_input(&mut self, local_id: u64) {
        let keys = self.keyboard.release();
        self.send_input(local_id, keys);
        if self.mapper.holds_anything() {
            let events = self.mapper.release_all();
            self.send_input(local_id, events);
        }
    }

    fn suspend_hidden_activity(&mut self) {
        if let Some(local_id) = self.viewed {
            self.release_remote_input(local_id);
            self.stop_microphone(local_id);
        } else {
            let _ = self.keyboard.release();
            self.microphone = None;
            self.microphone_requested = false;
        }
        self.raw_keyboard = false;
        self.clipboard = None;
        self.pending_clipboard = None;
        let _ = self.backend.take_remote_clipboard();
    }

    fn maintain_viewport_activity(&mut self, viewport: &egui::ViewportInfo) {
        // Hidden windows receive logic ticks without a UI pass. Release the
        // remote state here, before focus-loss events can wait for painting.
        if viewport.visible() == Some(false) || viewport.close_requested() {
            self.suspend_hidden_activity();
        } else if viewport.focused == Some(false) {
            if let Some(local_id) = self.viewed {
                self.release_remote_input(local_id);
            } else {
                let _ = self.keyboard.release();
            }
            self.raw_keyboard = false;
            if self.borrowed_view || !self.preferences.clipboard_sync {
                self.clipboard = None;
                self.pending_clipboard = None;
                let _ = self.backend.take_remote_clipboard();
            }
        }
    }

    /// Follows the remote screen being shown: opens its tab when it appears
    /// and tidies up when it goes away.
    fn follow_viewing(&mut self, ui: &egui::Ui, viewing: Option<&Viewing>) {
        let current = viewing.map(|v| v.local_id);
        if current == self.viewed {
            return;
        }
        if let Some(previous) = self.viewed {
            self.release_remote_input(previous);
        }
        self.viewed = current;
        self.keyboard_released = false;
        self.control_center_open = false;
        self.follow_attempt = None;
        self.follow_candidate = None;
        self.keyboard.set_active(false);
        self.raw_keyboard = false;
        self.mapper = InputMapper::default();
        self.meter = RateMeter::default();
        self.texture = None;
        self.shared_texture = None;
        self.picture_samples = None;
        self.shared_picture_samples = None;
        self.last_picture_layout = None;
        self.display_windows.clear();
        self.selected_display = None;
        self.display_detach_request = None;
        self.virtual_follow = None;
        self.clipboard = None;
        self.pending_clipboard = None;
        self.microphone = None;
        self.microphone_requested = false;
        self.microphone_output = None;
        self.recovery_requested = None;
        self.screen_menu = ScreenMenu::None;
        self.show_shortcut_config = false;
        self.show_custom_quality = false;
        self.set_fullscreen(ui.ctx(), false);
        match current {
            Some(local_id) => {
                self.tab = Tab::Screen;
                // With both ends on this computer the sound would be
                // captured again and again, so it starts switched off.
                let same_computer = self.backend.read(|m| {
                    m.sessions
                        .iter()
                        .find(|s| s.session.local_id == local_id)
                        .and_then(|s| s.session.remote_addr)
                        .is_some_and(|addr| addr.ip().is_loopback())
                });
                let restored_audio = viewing.and_then(|viewing| viewing.restored_audio);
                if restored_audio.is_none() {
                    self.control = self.preferences.default_control;
                }
                self.sound = sound_for_view(
                    self.preferences.default_sound,
                    same_computer,
                    restored_audio,
                );
                if restored_audio != Some(self.sound) {
                    self.backend.send(Command::SetAudio {
                        local_id,
                        enabled: self.sound,
                    });
                }
            }
            None => {
                self.set_small_window(ui.ctx(), false);
                if self.tab == Tab::Screen {
                    self.tab = Tab::Devices;
                }
                if self.fullscreen {
                    self.fullscreen = false;
                    ui.ctx()
                        .send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
                }
            }
        }
    }

    /// Queues files for the device of a session, or says why not.
    fn send_files(&mut self, target: Option<(u64, String)>, paths: Vec<PathBuf>) {
        match target {
            Some((local_id, peer)) => {
                self.backend
                    .notify(true, format!("Sending {} file(s) to {peer}.", paths.len()));
                self.backend.transfers().enqueue(local_id, paths);
            }
            None => self.backend.notify(
                false,
                "Connect to a device first; files are sent to the device you control.",
            ),
        }
    }

    /// The files on their way: one line each, with progress.
    fn transfers_strip(&mut self, ui: &mut egui::Ui) {
        let transfers = self.backend.transfers().snapshot();
        if transfers.is_empty() {
            return;
        }
        let megabytes = |bytes: u64| bytes as f64 / 1_048_576.0;
        // The newest few; the rest is history.
        let shown = transfers.len().saturating_sub(4);
        for transfer in &transfers[shown..] {
            ui.horizontal(|ui| {
                ui.label(&transfer.name);
                match &transfer.state {
                    TransferState::Waiting => {
                        ui.weak("waiting");
                    }
                    TransferState::Sending => {
                        let fraction = if transfer.size == 0 {
                            0.0
                        } else {
                            transfer.sent as f32 / transfer.size as f32
                        };
                        ui.add(
                            egui::ProgressBar::new(fraction)
                                .desired_width(160.0)
                                .show_percentage(),
                        );
                        ui.weak(format!(
                            "{:.1} of {:.1} MB",
                            megabytes(transfer.sent),
                            megabytes(transfer.size)
                        ));
                    }
                    TransferState::Done(answer) => {
                        ui.colored_label(GREEN, answer);
                    }
                    TransferState::Failed(reason) => {
                        ui.colored_label(RED, format!("not sent: {reason}"));
                    }
                }
                if !transfer.state.is_finished() && ui.small_button("Cancel").clicked() {
                    self.backend.transfers().cancel(transfer.id);
                }
            });
        }
        if transfers.iter().any(|t| t.state.is_finished())
            && ui.small_button("Clear list").clicked()
        {
            self.backend.transfers().clear_finished();
        }
        ui.separator();
    }

    fn save_preferences(&mut self) {
        self.preferences.normalize();
        match self
            .preferences
            .save_merged(&self.saved_preferences, self.instance.as_deref())
        {
            Ok(saved) => {
                self.preferences = saved;
                self.saved_preferences = self.preferences.clone();
            }
            Err(error) => self.backend.notify(false, format!("无法保存设置：{error}")),
        }
        self.backend.set_auto_recover(self.preferences.auto_recover);
        self.backend.set_volume(self.preferences.volume);
        self.keyboard
            .set_local_shortcuts(&self.preferences.local_shortcuts);
    }

    fn set_fullscreen(&mut self, ctx: &egui::Context, enabled: bool) {
        if enabled && !self.fullscreen && !self.small_window {
            self.normal_window_size = Some(ctx.content_rect().size());
        }
        self.fullscreen = enabled;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(enabled));
    }

    fn refresh_picture(&mut self, local_id: u64) {
        self.release_remote_input(local_id);
        self.recovery_requested = Some(Instant::now());
        self.backend.send(Command::RefreshVideo { local_id });
    }

    fn source_controls(&mut self, ui: &mut egui::Ui, viewing: Option<&Viewing>) {
        let before = self.quality();
        let mut quality = self.quality_draft.unwrap_or(before);
        egui::Grid::new("custom-source")
            .num_columns(2)
            .spacing([10.0, 6.0])
            .show(ui, |ui| {
                ui.label("画面宽度上限");
                ui.add(
                    egui::DragValue::new(&mut quality.max_width)
                        .range(0..=16384)
                        .speed(160.0)
                        .suffix(" px"),
                )
                .on_hover_text(
                    "0 表示原始分辨率。画面按比例缩小到所选宽度，不超过被控屏幕的原始尺寸。",
                );
                ui.end_row();
                ui.label("帧率上限");
                ui.add(
                    egui::DragValue::new(&mut quality.fps)
                        .range(1..=VideoRequest::MAX_FPS)
                        .suffix(" 帧"),
                );
                ui.end_row();
                ui.label("码率上限");
                let mut megabytes = quality.bitrate_mb_per_sec();
                if ui
                    .add(
                        egui::DragValue::new(&mut megabytes)
                            .range(
                                f64::from(VideoRequest::MIN_BITRATE_KBPS) / 8000.0
                                    ..=f64::from(VideoRequest::MAX_BITRATE_KBPS) / 8000.0,
                            )
                            .speed(0.05)
                            .max_decimals(3)
                            .suffix(" MB/s"),
                    )
                    .changed()
                {
                    quality = quality.with_bitrate_mb_per_sec(megabytes);
                }
                ui.end_row();
            });
        self.quality_draft = Some(quality);
        ui.small("MB/s 为每秒兆字节；1 MB/s = 8 Mbps。");
        let apply = ui
            .add_enabled(quality != before, egui::Button::new("应用画质"))
            .clicked();
        if apply {
            self.preferences.quality_preset = Quality::PRESETS.len();
            self.preferences.max_width = if quality.max_width == 0 {
                0
            } else {
                quality.max_width.max(320)
            };
            self.preferences.fps = quality.fps;
            self.preferences.bitrate_kbps = quality.bitrate_kbps;
            self.save_preferences();
            self.quality_draft = Some(self.quality());
            if let Some(viewing) = viewing {
                self.backend.send(Command::StartVideo {
                    local_id: viewing.local_id,
                    quality: self.quality(),
                });
            }
        }
        if let Some(viewing) = viewing {
            let requested = self.quality();
            let width = if requested.max_width == 0 {
                "原始尺寸".into()
            } else {
                format!("宽度不超过 {} 像素", requested.max_width)
            };
            ui.small(format!(
                "已应用：{width}，{} 帧，{:.3} MB/s",
                requested.fps,
                requested.bitrate_mb_per_sec()
            ));
            if requested != viewing.quality {
                ui.colored_label(AMBER, "正在切换画质…");
            }
            if let Some(display) = viewing.displays.get(usize::from(viewing.display)) {
                ui.small(format!("被控屏幕：{} × {}", display.width, display.height));
            }
            if let Some(info) = self
                .backend
                .screen_info()
                .filter(|i| i.local_id == viewing.local_id)
            {
                ui.small(format!(
                    "实际接收画面：{} × {}，{:.1} 帧，{:.3} MB/s",
                    info.width,
                    info.height,
                    self.meter.fps,
                    self.meter.kbps / 8000.0
                ));
                if info.frame_age > Duration::from_secs(3) {
                    ui.colored_label(
                        AMBER,
                        format!("距上一帧 {:.0} 秒", info.frame_age.as_secs_f32()),
                    );
                }
            }
        }
        ui.small("编辑后点击应用。静止画面的帧率和码率会降低。");
        ui.small("“适应窗口”会保持显示区域大小；切换画质后，可查看实际接收尺寸，或选择 100% 比较像素大小。");
    }

    fn scale_controls(&mut self, ui: &mut egui::Ui) {
        let previous = self.preferences.scale_percent;
        egui::ComboBox::from_id_salt("view-scale")
            .selected_text(scale_label(previous))
            .width(110.0)
            .show_ui(ui, |ui| {
                for percent in [0, 25, 50, 75, 100, 125, 150, 200, 300, 400] {
                    ui.selectable_value(
                        &mut self.preferences.scale_percent,
                        percent,
                        scale_label(percent),
                    );
                }
            });
        if self.preferences.scale_percent != previous {
            self.view_scale = scale_of(self.preferences.scale_percent);
            self.save_preferences();
        }
    }

    fn exit_remote(&mut self, ctx: &egui::Context, local_id: u64) {
        self.stop_microphone(local_id);
        self.control_center_open = false;
        self.follow_local_display.clear();
        self.follow_attempt = None;
        self.virtual_mode_requested = None;
        self.release_remote_input(local_id);
        if !self.borrowed_view {
            self.display_windows.clear();
            self.backend.send(Command::StopVideo { local_id });
            // Leaving the remote screen ends the connection too: the device
            // must not stay connected to this computer after the view closes.
            self.backend.send(Command::Disconnect { local_id });
        }
        self.set_fullscreen(ctx, false);
        self.set_small_window(ctx, false);
        self.show_shortcut_config = false;
        self.show_custom_quality = false;
        self.tab = Tab::Devices;
        self.remote_closed = self.remote_child;
    }

    fn screen_tab(&mut self, ui: &mut egui::Ui, viewing: &Viewing) {
        let composite = viewing.display == VideoRequest::ALL_DISPLAYS;
        let mut selected_viewing = viewing.clone();
        if composite {
            selected_viewing.wanted_display = self.selected_display.unwrap_or(0);
            selected_viewing.display = selected_viewing.wanted_display;
        } else {
            selected_viewing.wanted_display = viewing.display;
        }
        let viewing = &selected_viewing;
        let local_id = viewing.local_id;
        let content_rect = ui.max_rect();
        self.pump_microphone(ui.ctx(), local_id);
        // Ctrl+Alt+F leaves or enters the picture-only window. While physical
        // keys are captured the native hook reports the chord directly; with
        // capture off the chord arrives as a normal key event.
        let chord = ui.input_mut(|input| {
            let mut hit = false;
            input.events.retain(|event| match event {
                egui::Event::Key {
                    key: egui::Key::F,
                    pressed: true,
                    modifiers,
                    ..
                } if modifiers.ctrl && modifiers.alt => {
                    hit = true;
                    false
                }
                _ => true,
            });
            hit
        });
        if chord || self.keyboard.take_fullscreen_request() {
            self.release_remote_input(local_id);
            self.set_fullscreen(ui.ctx(), !self.fullscreen);
        }
        if (ui.input(|input| input.key_pressed(egui::Key::F8)) || self.keyboard.is_disarmed())
            && self.fullscreen
        {
            self.set_fullscreen(ui.ctx(), false);
        }
        let info = self
            .backend
            .screen_info()
            .filter(|info| info.local_id == local_id);
        if let Some(info) = &info {
            self.meter.update(info.pictures, info.bytes);
        }
        if let Some(shared) = &self.shared_texture {
            self.texture = shared.lock().unwrap_or_else(|p| p.into_inner()).clone();
        }
        if let Some(shared) = &self.shared_picture_samples {
            self.picture_samples = shared.lock().unwrap_or_else(|p| p.into_inner()).clone();
        }
        if let Some((picture_of, image)) = self.backend.take_picture()
            && picture_of == local_id
        {
            self.picture_samples = floating::PictureSamples::from_image(&image);
            match &mut self.texture {
                Some(texture) => texture.set(image, egui::TextureOptions::LINEAR),
                None => {
                    self.texture = Some(ui.ctx().load_texture(
                        "remote-screen",
                        image,
                        egui::TextureOptions::LINEAR,
                    ))
                }
            }
            self.recovery_requested = None;
            if let Some(shared) = &self.shared_texture {
                *shared.lock().unwrap_or_else(|p| p.into_inner()) = self.texture.clone();
            }
            if let Some(shared) = &self.shared_picture_samples {
                *shared.lock().unwrap_or_else(|p| p.into_inner()) = self.picture_samples.clone();
            }
        }
        if self
            .recovery_requested
            .is_some_and(|at| at.elapsed() > Duration::from_secs(12))
        {
            self.recovery_requested = None;
            self.backend.notify(
                false,
                "仍在等待画面。远程显示 UAC 授权页面需要被控端安装 Windows 服务；可尝试刷新画面。",
            );
        }
        let popup_was_open = egui::Popup::is_any_open(ui.ctx());
        let overlay = self.floating_controls(ui.ctx(), content_rect, viewing);
        self.sync_local_display(ui.ctx(), viewing);
        if !self.fullscreen {
            // The monitor tabs and the connection controls share one toolbar
            // row (34 pt plus the frame margins); the picture starts below it.
            ui.add_space(52.0);
        }
        let over_controls =
            ui.input(|i| i.pointer.hover_pos().is_some_and(|p| overlay.contains(p)));
        let popup_open = popup_was_open
            || egui::Popup::is_any_open(ui.ctx())
            || self.control_center_open
            || self.show_shortcut_config
            || self.show_custom_quality;
        let available = ui.available_size().max(egui::vec2(1.0, 1.0));
        let uv = if composite {
            self.display_uv(viewing.local_id, viewing.wanted_display)
        } else {
            Some(egui::Rect::from_min_max(
                egui::Pos2::ZERO,
                egui::pos2(1.0, 1.0),
            ))
        };
        let Some((texture, source)) = self
            .texture
            .as_ref()
            .zip(uv)
            .map(|(t, uv)| (t.id(), t.size_vec2() * uv.size()))
        else {
            self.last_picture_layout = None;
            let (area, _) = ui.allocate_exact_size(available, egui::Sense::hover());
            ui.painter().rect_filled(area, 0.0, Color32::BLACK);
            ui.painter().text(
                area.center(),
                egui::Align2::CENTER_CENTER,
                "正在等待远程画面…\n点击右上方「控制中心」可刷新画面。",
                egui::FontId::proportional(16.0),
                Color32::LIGHT_GRAY,
            );
            self.release_remote_input(local_id);
            return;
        };
        let (picture, response, visible) = paint_remote_picture_uv(
            ui,
            texture,
            source,
            self.view_scale,
            available,
            self.control,
            uv.unwrap(),
        );
        self.last_picture_layout = Some((visible, uv.unwrap()));
        let focused = ui.input(|i| i.focused);
        let picture_pressed = ui.input(|i| {
            i.pointer.any_pressed()
                && i.pointer
                    .interact_pos()
                    .is_some_and(|p| visible.contains(p) && !overlay.contains(p))
        });
        if !self.control || !focused {
            response.surrender_focus();
        } else if picture_pressed && response.hovered() {
            self.keyboard_released = false;
            response.request_focus();
        } else if !popup_open
            && !self.keyboard_released
            && (response.has_focus() || !ui.ctx().egui_wants_keyboard_input())
        {
            response.request_focus();
        }
        let released = ui.input_mut(|input| {
            let released = input.events.iter().any(|event| {
                matches!(
                    event,
                    egui::Event::Key {
                        key: egui::Key::F8,
                        pressed: true,
                        ..
                    }
                )
            });
            input.events.retain(|event| {
                !matches!(
                    event,
                    egui::Event::Key {
                        key: egui::Key::F8,
                        ..
                    }
                )
            });
            released
        });
        let disarmed = self.preferences.capture_system_shortcuts && self.keyboard.is_disarmed();
        if released || disarmed {
            response.surrender_focus();
            self.keyboard_released = true;
            if self.fullscreen {
                self.set_fullscreen(ui.ctx(), false);
            }
        }
        let mut keyboard = keyboard_to_remote(
            self.control,
            response.has_focus() && focused && !released && !disarmed,
            popup_open,
        );
        self.keyboard
            .set_active(keyboard && self.preferences.capture_system_shortcuts);
        // Physical typing and modifiers share one hook stream before the
        // local IME; text-only software input retains the Unicode fallback.
        let raw = self.keyboard.is_requested()
            || (keyboard && self.preferences.capture_system_shortcuts && !self.keyboard.failed());
        if raw && self.keyboard.is_disarmed() {
            response.surrender_focus();
            keyboard = false;
            self.keyboard.set_active(false);
        }
        if self.raw_keyboard != raw {
            let releases = self.mapper.release_all();
            self.send_input(local_id, releases);
            self.raw_keyboard = raw;
        }
        let mut keys = self.keyboard.take_events();
        let native_paste = self.keyboard.take_paste_request();
        let hook_active = self.keyboard.is_active();
        let mut paste_blocked = false;
        if !keyboard {
            self.release_remote_input(local_id);
            keys.clear();
        }
        if self.keyboard.failed() && keyboard && self.preferences.capture_system_shortcuts {
            // Keep ordinary typing usable when a Windows hook is unavailable.
            ui.ctx().request_repaint_after(Duration::from_millis(100));
            if !self.keyboard_warning_shown {
                self.keyboard_warning_shown = true;
                self.backend.notify(
                    false,
                    "Windows 拒绝了键盘钩子，快捷键仍会在本机生效。请关闭并重新打开 TS Remote；若仍失败，请以管理员身份运行。",
                );
            }
        }
        if !self.control {
            self.send_input(local_id, keys);
            self.clipboard = None;
            let _ = self.backend.take_remote_clipboard();
            return;
        }
        // The main remote window keeps this computer's clipboard in step even
        // while another program is in front: the user copies here and pastes
        // there. A detached monitor window only syncs while it is focused, so
        // two windows never fight over one clipboard.
        let clipboard_active = self.preferences.clipboard_sync && (focused || !self.borrowed_view);
        if !clipboard_active {
            self.clipboard = None;
            self.pending_clipboard = None;
            let _ = self.backend.take_remote_clipboard();
        }
        if clipboard_active {
            let window_paste = if keyboard {
                ui.input(|input| {
                    input.events.iter().find_map(|event| match event {
                        egui::Event::Paste(text) => Some(text.clone()),
                        _ => None,
                    })
                })
            } else {
                None
            };
            let watcher = self
                .clipboard
                .get_or_insert_with(|| TextWatcher::new(MAX_CLIPBOARD_BYTES));
            if let Some(text) = self.backend.take_remote_clipboard() {
                self.pending_clipboard = Some((text, Instant::now()));
            }
            if let Some((text, at)) = &self.pending_clipboard {
                match watcher.try_apply(text) {
                    Ok(()) => self.pending_clipboard = None,
                    Err(error)
                        if at.elapsed() > Duration::from_secs(3)
                            || matches!(
                                error,
                                tsremote_platform::PlatformError::InvalidArgument(_)
                            ) =>
                    {
                        self.backend
                            .notify(false, format!("剪贴板同步失败：{error}"));
                        self.pending_clipboard = None;
                    }
                    Err(_) => ui.ctx().request_repaint_after(Duration::from_millis(100)),
                }
            }
            // The local clipboard can change while another window has focus,
            // before this watcher exists. Explicit paste snapshots it and
            // queues text BEFORE the physical Ctrl+V/Shift+Insert, unless the
            // remote side just sent an update that hasn't settled locally yet.
            if native_paste || window_paste.is_some() {
                self.pending_clipboard = None;
                if let Some(text) = window_paste {
                    if let Ok(text) = clipboard_text_for_paste(Some(text)) {
                        self.backend.send(Command::Clipboard { local_id, text });
                    }
                } else {
                    match watcher.try_snapshot() {
                        Ok(Some(text)) => {
                            if let Ok(text) = clipboard_text_for_paste(Some(text)) {
                                self.backend.send(Command::Clipboard { local_id, text });
                            }
                        }
                        Ok(None) => {
                            // Local clipboard is empty or holds non-text (e.g. image/file on remote).
                            // Do not block Ctrl+V from reaching the remote desktop.
                        }
                        Err(error) => {
                            paste_blocked = true;
                            self.backend
                                .notify(false, format!("读取粘贴内容失败，请重试：{error}"));
                        }
                    }
                }
            } else if self.pending_clipboard.is_none()
                && let Some(text) = watcher.try_poll()
            {
                self.backend.send(Command::Clipboard { local_id, text });
            }
        }
        if paste_blocked {
            suppress_paste_presses(&mut keys);
        }
        self.send_input(local_id, keys);
        if response.hovered() && !popup_open && !over_controls {
            ui.ctx()
                .set_cursor_icon(remote::cursor_icon(viewing.cursor));
        }
        if keyboard {
            enable_picture_keyboard(ui, &response, visible, !raw);
        }
        let pointer = !popup_open
            && !over_controls
            && focused
            && (response.hovered() || response.dragged() || response.drag_stopped());
        let mut events = ui.input(|i| screen_events(&i.events, keyboard, pointer, visible));
        strip_hook_handled_events(
            &mut events,
            hook_active,
            self.preferences.capture_system_shortcuts,
        );
        if raw {
            // Hook keys already carry modifiers; pointer events must not synthesize them again.
            for event in &mut events {
                if let egui::Event::PointerButton { modifiers, .. } = event {
                    *modifiers = egui::Modifiers::NONE;
                }
            }
        }
        let events = if raw {
            self.mapper
                .translate_with_native_keyboard(&events, picture, true)
        } else {
            self.mapper.translate(&events, picture)
        };
        let mut events = display_windows::map_pointer_to_desktop(events, uv.unwrap());
        if paste_blocked {
            suppress_paste_presses(&mut events);
        }
        self.send_input(local_id, events);
        if self.show_network {
            let rtt = self.backend.read(|m| {
                m.sessions
                    .iter()
                    .find(|s| s.session.local_id == local_id)
                    .map(|s| s.session.quic_rtt_micros)
            });
            ui.painter().text(
                visible.left_bottom() + egui::vec2(14.0, -14.0),
                egui::Align2::LEFT_BOTTOM,
                format!(
                    "{:.1} 帧   {:.3} MB/s   延迟 {}",
                    self.meter.fps,
                    self.meter.kbps / 8000.0,
                    millis(rtt)
                ),
                egui::FontId::monospace(12.0),
                Color32::WHITE,
            );
        }
    }

    fn settings_tab(&mut self, ui: &mut egui::Ui) {
        let viewing = self.backend.read(|m| m.viewing.clone());
        ui.heading("设置");
        ui.weak(
            "设置保存在当前 Windows 账户。自定义画质编辑后点击应用，显示缩放仅影响本机观看效果。",
        );
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.set_max_width(640.0);
            self.data_settings(ui);
            ui.add_space(8.0);
            ui.group(|ui| {
                ui.strong("画质默认值 / 当前会话");
                self.source_controls(ui, viewing.as_ref());
                ui.horizontal(|ui| { ui.label("显示缩放"); self.scale_controls(ui); });
                ui.small("画质调整传输画面的分辨率，不改变被控电脑的屏幕分辨率、方向和刷新率。");
            });
            ui.add_space(8.0);
            if let Some(viewing) = &viewing {
                ui.group(|ui| self.desktop_controls(ui, viewing));
                ui.add_space(8.0);
            }
            ui.group(|ui| {
                ui.strong("控制与界面");
                let mut changed = false;
                changed |= ui.checkbox(&mut self.preferences.default_control, "新会话默认开启键盘和鼠标控制").changed();
                changed |= ui.checkbox(&mut self.preferences.default_sound, "新会话默认播放被控端声音").changed();
                changed |= ui.checkbox(&mut self.preferences.capture_system_shortcuts, "截获键盘输入并使用被控端输入法").on_hover_text("开启后，物理按键与 Shift 均由被控端处理；关闭后使用本机输入法。").changed();
                changed |= ui.checkbox(&mut self.preferences.auto_recover, "画面停滞时自动恢复").changed();
                changed |= ui.checkbox(&mut self.preferences.show_notifications, "在远程画面上显示简短通知").changed();
                changed |= ui.add(egui::Slider::new(&mut self.preferences.overlay_opacity, 0.08..=1.0).text("悬浮按钮不透明度")).changed();
                if changed { self.save_preferences(); }
                ui.small("F8 释放键盘。控制中心 → 外设 → 配置快捷键可发送组合键；首次管理员授权需在被控端确认。");
            });
            ui.add_space(8.0);
            ui.group(|ui| {
                ui.strong("设备列表");
                ui.label(format!("本机已隐藏 {} 个设备", self.preferences.hidden_devices.len()));
                ui.small("删除设备会禁止它控制本机。重新检测可恢复列表显示，访问权限仍保持禁用，需单独重新允许。");
                if ui.button("检测设备 / 恢复隐藏项").clicked() { self.preferences.rediscover(); self.save_preferences(); self.backend.send(Command::Refresh); }
            });
            if let Some(viewing) = &viewing && ui.button("返回远程画面").clicked() { self.tab = Tab::Screen; self.selected_session = Some(viewing.local_id); }
        });
    }

    fn notices(&mut self, ctx: &egui::Context, viewing: bool) {
        let notice = self.backend.read(|m| m.notice.clone());
        if self.last_notice.as_ref().map(|(n, _)| n) != notice.as_ref() {
            self.last_notice = notice.map(|n| (n, Instant::now()));
        }
        let Some((notice, at)) = self.last_notice.clone() else {
            return;
        };
        let life = if notice.ok { 4 } else { 9 };
        if at.elapsed() >= Duration::from_secs(life) {
            self.backend.clear_notice();
            self.last_notice = None;
            return;
        }
        if viewing && !self.preferences.show_notifications && notice.ok {
            return;
        }
        egui::Area::new(egui::Id::unique("brief-notice"))
            .anchor(egui::Align2::RIGHT_BOTTOM, [-14.0, -14.0])
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(Color32::from_rgba_unmultiplied(20, 29, 45, 238))
                    .corner_radius(7.0)
                    .inner_margin(8)
                    .show(ui, |ui| {
                        ui.set_max_width(420.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.colored_label(if notice.ok { GREEN } else { AMBER }, &notice.text);
                            if ui.small_button("×").clicked() {
                                self.backend.clear_notice();
                                self.last_notice = None;
                            }
                        });
                    });
            });
    }

    fn paired_tab(&mut self, ui: &mut egui::Ui) {
        let devices = self.backend.read(|m| m.devices.clone());
        ui.heading("设备授权");
        ui.label("当前 Tailscale 网络中的设备可直接连接。分别设置每台设备是否可以控制本机。");
        ui.small(
            "取消允许会立即断开该设备对本机的远控；删除设备后保持禁止，重新检测不会恢复权限。",
        );
        egui::ScrollArea::both()
            .id_salt("paired-table-scroll")
            .max_width(ui.available_width())
            .max_height(ui.available_height().max(40.0))
            .min_scrolled_height(0.0)
            .auto_shrink([false, true])
            .show(ui, |ui| {
        egui::Grid::new("paired")
            .striped(true)
            .num_columns(3)
            .spacing([14.0, 6.0])
            .show(ui, |ui| {
                for title in [
                    "设备",
                    "Tailscale 节点",
                    "允许远控本机",
                ] {
                    ui.strong(title);
                }
                ui.end_row();
                for view in devices.iter().filter(|v| !v.device.is_self) {
                    let id = device_target(view);
                    ui.label(&view.device.name);
                    ui.label(&view.device.stable_id);
                    ui.horizontal(|ui| {
                        let mut allowed = view.incoming_allowed;
                        if ui.checkbox(&mut allowed, "允许")
                            .on_hover_text("允许此设备查看和控制本机，包括声音、剪贴板文字和文件传输。")
                            .changed() {
                            self.backend.send(Command::SetIncomingAllowed {
                                device: id.clone(),
                                allowed,
                            });
                        }
                    });
                    ui.end_row();
                }
            });
            });
    }

    fn log_tab(&self, ui: &mut egui::Ui) {
        let lines: Vec<String> = self.backend.read(|m| m.log.iter().cloned().collect());
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .stick_to_bottom(true)
            .show(ui, |ui| {
                for line in &lines {
                    ui.monospace(line);
                }
            });
    }
}

impl Drop for App {
    fn drop(&mut self) {
        if let Some(local_id) = self.viewed {
            self.release_remote_input(local_id);
            if !self.borrowed_view {
                self.backend.send(Command::StopVideo { local_id });
                self.backend.send(Command::Disconnect { local_id });
            }
        } else {
            let _ = self.keyboard.release();
        }
    }
}

impl App {
    fn render_ui(&mut self, ui: &mut egui::Ui) {
        if !self.keyboard_waker_set {
            self.keyboard.set_waker(ui.ctx().clone());
            self.keyboard_waker_set = true;
        }
        self.poll_local_work();
        // Countdowns and "x s left" texts need a steady refresh.
        ui.ctx().request_repaint_after(Duration::from_millis(500));
        let (connected, error, status) = self
            .backend
            .read(|m| (m.connected, m.connection_error.clone(), m.status.clone()));
        if connected
            && status.is_some()
            && let Some(target) = self.auto_view.take()
        {
            if self.remote_child {
                let quality = self.quality();
                self.backend.send(Command::Control { target, quality });
            } else {
                self.open_remote_workspace(ui.ctx(), target);
            }
        }
        let viewing = self.backend.read(|m| m.viewing.clone());
        self.follow_viewing(ui, viewing.as_ref());
        // Files dropped on the window go to the device that is controlled,
        // or else to the session selected in the list.
        let dropped: Vec<PathBuf> = ui.input(|input| {
            input
                .raw
                .dropped_files
                .iter()
                .map(|file| file.path().to_path_buf())
                .collect()
        });
        if !dropped.is_empty() {
            let target = viewing
                .as_ref()
                .map(|v| (v.local_id, v.peer.clone()))
                .or_else(|| self.selected_outgoing());
            self.send_files(target, dropped);
        }
        // Keys must not stay pressed on the remote device while its
        // picture is not in front.
        if let Some(viewing) = &viewing
            && self.tab != Tab::Screen
        {
            self.release_remote_input(viewing.local_id);
        }
        // A remote view owns the content area; its controls live in a floating overlay.
        let remote_view = self.tab == Tab::Screen && viewing.is_some();
        if remote_view {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ui, |ui| {
                    if let Some(viewing) = &viewing {
                        self.screen_tab(ui, viewing);
                    }
                });
            self.notices(ui.ctx(), true);
            if !self.borrowed_view {
                self.show_display_windows(ui.ctx());
            }
            return;
        }
        self.keyboard.set_active(false);
        if let Some(viewing) = &viewing {
            self.release_remote_input(viewing.local_id);
        }
        if self.fullscreen {
            self.set_fullscreen(ui.ctx(), false);
        }
        if self.remote_child {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.add_space(60.0);
                ui.vertical_centered(|ui| {
                    ui.heading("正在连接远程设备…");
                    ui.spinner();
                    if let Some(error) = &error {
                        ui.label(error);
                    }
                    if ui.button("关闭此远控标签").clicked() {
                        self.remote_closed = true;
                    }
                });
            });
            self.notices(ui.ctx(), false);
            return;
        }
        if connected && status.is_some() {
            egui::CentralPanel::default()
                .frame(
                    egui::Frame::NONE
                        .fill(Color32::from_rgb(246, 248, 251))
                        .inner_margin(16),
                )
                .show(ui, |ui| self.devices_tab(ui));
            self.notices(ui.ctx(), false);
            return;
        }
        egui::Panel::top("header").show(ui, |ui| {
            ui.add_space(4.0);
            match &status {
                Some(status) => self.header(ui, status),
                None => {
                    ui.heading("TS Remote");
                }
            }
            ui.add_space(4.0);
        });

        egui::CentralPanel::default().show(ui, |ui| {
            if !connected || status.is_none() {
                ui.add_space(30.0);
                ui.vertical_centered(|ui| {
                    ui.heading("连接这台电脑");
                    ui.weak("启动 TS Remote 后，从 Tailscale 私有网络中选择设备。");
                    ui.add_space(8.0);
                    ui.weak(error.unwrap_or_else(|| "正在连接…".to_owned()));
                    ui.add_space(16.0);
                    if ui
                        .add_sized([340.0, 40.0], egui::Button::new(RichText::new("启动完整控制（管理员）…").strong()).fill(Color32::from_rgb(30, 64, 112)))
                        .on_hover_text(
                            "由 Windows 请求本机管理员授权，允许控制任务管理器、v2rayN 等管理员应用。",
                        )
                        .clicked()
                    {
                        self.backend.send(Command::StartUserService);
                    }
                    ui.add_space(6.0);
                    ui.small("请在被控端本机批准 Windows 授权。便携模式使用同一个 Windows 账户。");
                    ui.add_space(14.0);
                    ui.strong("完整控制与 UAC 授权页面");
                    ui.weak(
                        "安装服务后随 Windows 启动，可远程显示并操作 UAC 授权页面。首次安装需本机管理员授权：",
                    );
                    ui.add_space(4.0);
                    ui.checkbox(
                        &mut self.install_firewall,
                        "允许 Windows 防火墙入站连接（仅限 Tailscale 地址）",
                    );
                    if ui
                        .add_sized(
                            [320.0, 30.0],
                            egui::Button::new("安装为 Windows 服务…"),
                        )
                        .on_hover_text("需要在这台电脑上批准 Windows 管理员授权。")
                        .clicked()
                    {
                        self.backend.send(Command::InstallService {
                            firewall: self.install_firewall,
                        });
                    }
                    ui.add_space(12.0);
                    if ui.button("重试").clicked() {
                        self.backend.send(Command::Refresh);
                    }
                });
                return;
            }
            ui.horizontal(|ui| {
                let counts = self
                    .backend
                    .read(|m| (m.devices.len(), m.sessions.len(), m.trusted.len()));
                ui.selectable_value(
                    &mut self.tab,
                    Tab::Devices,
                    format!("Devices ({})", counts.0),
                );
                ui.selectable_value(
                    &mut self.tab,
                    Tab::Sessions,
                    format!("Sessions ({})", counts.1),
                );
                ui.selectable_value(
                    &mut self.tab,
                    Tab::Paired,
                    format!("设备授权 ({})", counts.2),
                );
                ui.selectable_value(&mut self.tab, Tab::Log, "Log");
                ui.selectable_value(&mut self.tab, Tab::Settings, "设置");
                if let Some(viewing) = &viewing {
                    ui.selectable_value(
                        &mut self.tab,
                        Tab::Screen,
                        RichText::new(format!("Screen: {}", viewing.peer)).strong(),
                    );
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button(if self.tab == Tab::Screen { "Refresh all" } else { "Refresh" })
                        .on_hover_text("Reload device and session status, and recover the current picture if a screen is being viewed.")
                        .clicked() {
                        self.backend.send(Command::Refresh);
                    }
                });
            });
            ui.separator();
            match self.tab {
                Tab::Devices => self.devices_tab(ui),
                Tab::Sessions => self.sessions_tab(ui),
                Tab::Paired => self.paired_tab(ui),
                Tab::Log => self.log_tab(ui),
                Tab::Settings => self.settings_tab(ui),
                Tab::Screen => match &viewing {
                    Some(viewing) => self.screen_tab(ui, viewing),
                    None => self.tab = Tab::Devices,
                },
            }
        });
        self.notices(ui.ctx(), false);
        self.show_display_windows(ui.ctx());
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let viewport = ctx.input(|input| input.viewport().clone());
        self.maintain_viewport_activity(&viewport);
        self.maintain_remote_workspace_activity(ctx);
        self.maintain_display_windows(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.render_ui(ui);
        self.show_remote_workspace(ui.ctx());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn visible() -> egui::Rect {
        egui::Rect::from_min_max(egui::pos2(100.0, 100.0), egui::pos2(600.0, 400.0))
    }

    #[test]
    fn remote_keyboard_requires_control_focus_and_no_local_popup() {
        assert!(keyboard_to_remote(true, true, false));
        assert!(!keyboard_to_remote(false, true, false));
        assert!(!keyboard_to_remote(true, false, false));
        assert!(!keyboard_to_remote(true, true, true));
        let menu_keys = [key(egui::Key::ArrowDown), key(egui::Key::Enter)];
        assert!(screen_events(&menu_keys, false, false, visible()).is_empty());
    }

    #[test]
    fn paste_without_syncable_text_cannot_trigger_the_remote_clipboard() {
        use tsremote_protocol::input::InputEvent;

        for text in [
            None,
            Some(String::new()),
            Some("x".repeat(MAX_CLIPBOARD_BYTES + 1)),
            Some("invalid\0text".into()),
        ] {
            assert!(clipboard_text_for_paste(text).is_err());
            let mut events = vec![
                InputEvent::Key {
                    vk: 0x56,
                    down: true,
                },
                InputEvent::Key {
                    vk: 0x56,
                    down: false,
                },
                InputEvent::Key {
                    vk: 0x2d,
                    down: true,
                },
                InputEvent::Key {
                    vk: 0x2d,
                    down: false,
                },
                InputEvent::Key {
                    vk: 0xa2,
                    down: false,
                },
                InputEvent::MouseButton {
                    button: 1,
                    down: false,
                },
            ];
            suppress_paste_presses(&mut events);
            assert_eq!(
                events,
                vec![
                    InputEvent::Key {
                        vk: 0x56,
                        down: false
                    },
                    InputEvent::Key {
                        vk: 0x2d,
                        down: false
                    },
                    InputEvent::Key {
                        vk: 0xa2,
                        down: false
                    },
                    InputEvent::MouseButton {
                        button: 1,
                        down: false
                    },
                ]
            );
        }
        let valid = "你好\r\nremote clipboard".to_owned();
        assert_eq!(
            clipboard_text_for_paste(Some(valid.clone())).unwrap(),
            valid
        );
        assert!(clipboard_text_for_paste(Some("x".repeat(MAX_CLIPBOARD_BYTES))).is_ok());
    }

    #[test]
    fn clicking_the_picture_keeps_keyboard_focus_between_frames() {
        let ctx = egui::Context::default();
        let mut picture_id = None;
        for frame in 0..4 {
            let point = egui::pos2(320.0, 240.0);
            let events = match frame {
                1 | 2 => vec![
                    egui::Event::PointerMoved(point),
                    egui::Event::PointerButton {
                        pos: point,
                        button: egui::PointerButton::Primary,
                        pressed: frame == 1,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                3 => vec![key(egui::Key::A)],
                _ => Vec::new(),
            };
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(800.0, 600.0),
                    )),
                    events,
                    focused: true,
                    ..Default::default()
                },
                |ui| {
                    let (_, response, visible) = paint_remote_picture(
                        ui,
                        egui::TextureId::default(),
                        egui::vec2(800.0, 600.0),
                        ViewScale::Fit,
                        ui.available_size(),
                        true,
                    );
                    if ui.input(|i| {
                        i.pointer.any_pressed()
                            && i.pointer
                                .interact_pos()
                                .is_some_and(|p| visible.contains(p))
                    }) && response.hovered()
                    {
                        response.request_focus();
                    }
                    if let Some(id) = picture_id {
                        assert_eq!(response.id, id);
                    }
                    picture_id = Some(response.id);
                    if frame >= 1 {
                        assert!(
                            response.has_focus(),
                            "picture did not retain focus at frame {frame}"
                        );
                        enable_picture_keyboard(ui, &response, visible, true);
                    }
                },
            );
            assert_eq!(output.platform_output.ime.is_some(), frame >= 1);
            output.textures_delta.clear();
        }
    }

    #[test]
    fn restored_sound_preserves_the_session_choice_instead_of_the_default() {
        assert!(!sound_for_view(true, false, Some(false)));
        assert!(sound_for_view(false, false, Some(true)));
        assert!(sound_for_view(true, false, None));
        assert!(!sound_for_view(false, false, None));
        assert!(!sound_for_view(true, true, Some(true)));
    }

    #[test]
    fn local_toolbar_clicks_and_text_cannot_leak_into_the_remote_picture() {
        let click = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let events = [
            click(egui::pos2(20.0, 20.0), true),
            key(egui::Key::Space),
            egui::Event::Text("local setting".into()),
        ];
        assert!(screen_events(&events, false, false, visible()).is_empty());
        assert!(screen_events(&events, false, true, visible()).is_empty());
        assert_eq!(
            screen_events(
                &[click(egui::pos2(200.0, 200.0), true)],
                false,
                true,
                visible()
            )
            .len(),
            1
        );
        // Releasing a drag outside the viewport still reaches the mapper,
        // which only releases a button it had actually pressed.
        assert_eq!(
            screen_events(
                &[click(egui::pos2(20.0, 20.0), false)],
                false,
                true,
                visible()
            )
            .len(),
            1
        );
    }

    #[test]
    fn losing_window_focus_remains_visible_to_the_input_mapper() {
        let events = screen_events(
            &[egui::Event::WindowFocused(false)],
            false,
            false,
            visible(),
        );
        assert!(matches!(
            events.as_slice(),
            [egui::Event::WindowFocused(false)]
        ));
    }

    #[test]
    fn hidden_logic_releases_remote_keys_and_mouse_and_stops_microphone() {
        use tsremote_protocol::input::{InputEvent, button};
        use tsremote_protocol::message::MicrophoneCommand;

        let (backend, mut receive) = Backend::for_ui_test(Default::default());
        let mut app = App::new(backend, None, None, Preferences::default());
        app.viewed = Some(7);
        app.microphone_requested = true;
        let _ = app.mapper.translate(
            &[
                key(egui::Key::A),
                egui::Event::PointerButton {
                    pos: visible().center(),
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            visible(),
        );
        let ctx = egui::Context::default();
        let mut input = egui::RawInput::default();
        input
            .viewports
            .get_mut(&egui::ViewportId::ROOT)
            .unwrap()
            .minimized = Some(true);
        let mut frame = eframe::Frame::_new_kittest();
        let _ = ctx.run_logic(&input, |ctx| {
            eframe::App::logic(&mut app, ctx, &mut frame);
        });
        let Some(Command::Input {
            local_id: 7,
            events,
        }) = receive()
        else {
            panic!("hidden window did not release remote input");
        };
        assert!(events.contains(&InputEvent::Key {
            vk: 0x41,
            down: false
        }));
        assert!(events.contains(&InputEvent::MouseButton {
            button: button::LEFT,
            down: false
        }));
        assert_eq!(
            receive(),
            Some(Command::ConfigureMicrophone {
                local_id: 7,
                command: MicrophoneCommand::Stop
            })
        );
        assert!(!app.mapper.holds_anything());
        assert!(!app.microphone_requested);
        let _ = ctx.run_logic(&input, |ctx| {
            eframe::App::logic(&mut app, ctx, &mut frame);
        });
        assert_eq!(
            receive(),
            None,
            "hidden logic repeated an already finished stop"
        );
    }

    #[test]
    fn normal_window_typing_and_ime_still_reach_the_remote_with_shortcut_capture() {
        // The native hook deliberately ignores injected/virtual keyboard
        // events. Their normal window messages must remain a working path
        // even while native Windows-shortcut capture is armed.
        let mut mapper = InputMapper::default();
        let mut up = key(egui::Key::A);
        if let egui::Event::Key { pressed, .. } = &mut up {
            *pressed = false;
        }
        let events = screen_events(
            &[
                key(egui::Key::A),
                egui::Event::Text("a".into()),
                up,
                egui::Event::Ime(egui::ImeEvent::Commit("中文".into())),
            ],
            true,
            false,
            visible(),
        );
        assert_eq!(
            mapper.translate(&events, visible()),
            vec![
                tsremote_protocol::input::InputEvent::Key {
                    vk: 0x41,
                    down: true
                },
                tsremote_protocol::input::InputEvent::Key {
                    vk: 0x41,
                    down: false
                },
                tsremote_protocol::input::InputEvent::Text {
                    text: "中文".into()
                },
            ]
        );
    }

    #[test]
    fn fit_and_actual_pixels_are_independent_of_source_quality() {
        let source = egui::vec2(3840.0, 2160.0);
        let viewport = egui::vec2(1280.0, 720.0);
        assert_eq!(
            displayed_size(source, viewport, ViewScale::Fit, 2.0),
            viewport
        );
        assert_eq!(
            displayed_size(source, viewport, ViewScale::ActualPixels, 2.0),
            egui::vec2(1920.0, 1080.0)
        );
        assert_eq!(
            displayed_size(source, viewport, ViewScale::ActualPixels, 1.0),
            source
        );
        assert_eq!(
            displayed_size(source, viewport, scale_of(150), 2.0),
            egui::vec2(2880.0, 1620.0)
        );
        assert_eq!(scale_of(0), ViewScale::Fit);
        assert_eq!(scale_of(100), ViewScale::ActualPixels);
    }

    #[test]
    fn resolution_choices_preserve_refresh_when_available_and_never_invent_a_mode() {
        let modes = [
            DesktopMode {
                width: 1920,
                height: 1080,
                refresh_hz: 60,
            },
            DesktopMode {
                width: 1920,
                height: 1080,
                refresh_hz: 144,
            },
            DesktopMode {
                width: 1280,
                height: 720,
                refresh_hz: 60,
            },
        ];
        assert_eq!(mode_for_resolution(&modes, 1920, 1080, 144), Some(modes[1]));
        assert_eq!(mode_for_resolution(&modes, 1280, 720, 144), Some(modes[2]));
        assert_eq!(mode_for_resolution(&modes, 3840, 2160, 60), None);
    }

    #[test]
    fn hook_strips_duplicate_egui_keys_and_blocks_win_fallback() {
        let win_down = egui::Event::Key {
            key: egui::Key::SuperLeft,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let mut fallback = vec![win_down.clone(), egui::Event::Text("v".into())];
        strip_hook_handled_events(&mut fallback, false, true);
        assert_eq!(fallback.len(), 1);
        assert!(matches!(fallback[0], egui::Event::Text(_)));

        let mut hooked = vec![
            win_down,
            egui::Event::Copy,
            egui::Event::Paste("clip".into()),
            egui::Event::Ime(egui::ImeEvent::Commit("中文".into())),
        ];
        strip_hook_handled_events(&mut hooked, true, true);
        assert_eq!(hooked.len(), 1);
        assert!(matches!(
            hooked[0],
            egui::Event::Ime(egui::ImeEvent::Commit(_))
        ));
    }
}
