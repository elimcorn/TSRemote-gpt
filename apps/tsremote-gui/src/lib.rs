//! The window of TS Remote.
//!
//! This crate is a library: the window is shown by `tsremote.exe` when it is
//! started without arguments (a double-click). The window is a client of the
//! TS Remote service - it shows what the service knows and sends it commands
//! over the local control pipe. Closing the window does not end any session.

mod app;
mod backend;
mod home;
mod keyboard;
mod local;
mod microphone;
mod remote;
mod settings;
mod startup;
mod theme;
mod transfers;

use eframe::egui;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;
use tsremote_platform::tray::{TrayEvent, TrayIcon};

type StartupResult = Result<Option<String>, String>;

/// Keeps startup and UAC work off the UI thread. The backend and optional
/// automatic remote view are created only after service preparation ends.
struct StartingWindow {
    app: Option<app::App>,
    startup: Receiver<StartupResult>,
    instance: Option<String>,
    view: Option<String>,
    tray: Option<TrayIcon>,
    tray_error: Option<String>,
    quitting: bool,
    /// Stop the installed background once while quitting.
    stop_background: bool,
    activation: Option<tsremote_platform::instance::WindowActivation>,
}

impl StartingWindow {
    fn new(
        ctx: &egui::Context,
        instance: Option<String>,
        view: Option<String>,
        background: bool,
        activation: Option<tsremote_platform::instance::WindowActivation>,
    ) -> Self {
        let repaint = ctx.clone();
        let (tray, tray_error) = match TrayIcon::new(move || repaint.request_repaint()) {
            Ok(tray) => (Some(tray), None),
            Err(error) => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                (
                    None,
                    Some(format!("无法创建托盘图标，窗口保持可见：{error}")),
                )
            }
        };
        let (ready, startup) = mpsc::channel();
        if instance.is_some() {
            let _ = ready.send(Ok(None));
        } else {
            let ctx = ctx.clone();
            let _ = std::thread::Builder::new()
                .name("tsremote-service-startup".to_owned())
                .spawn(move || {
                    let result = if background {
                        startup::ensure_background()
                    } else {
                        startup::ensure_service(None)
                    };
                    let _ = ready.send(result);
                    ctx.request_repaint();
                });
        }
        Self {
            app: None,
            startup,
            instance,
            view,
            tray,
            tray_error,
            quitting: false,
            stop_background: false,
            activation,
        }
    }

    /// Quitting stops the background so this computer is not controllable
    /// until the program is started again. The prompt is the same administrator
    /// request the install and uninstall actions use.
    fn stop_background_now(&mut self) {
        if !std::mem::take(&mut self.stop_background) {
            return;
        }
        if let Err(error) = crate::local::stop_background(self.instance.as_deref()) {
            // The window is closing; there is no notice to show any more.
            eprintln!("cannot stop the background while quitting: {error}");
        }
    }

    fn open_app(&mut self, ctx: &egui::Context, result: StartupResult) {
        let repaint = ctx.clone();
        let backend =
            backend::Backend::spawn(self.instance.clone(), move || repaint.request_repaint());
        let preferences =
            settings::Preferences::load(self.instance.as_deref()).unwrap_or_else(|error| {
                backend.notify(false, format!("无法读取窗口设置：{error}"));
                settings::Preferences::default()
            });
        match result {
            Ok(Some(message)) => backend.notify(true, message),
            Err(message) => backend.notify(false, message),
            Ok(None) => {}
        }
        if let Some(error) = self.tray_error.take() {
            backend.notify(false, error);
        }
        self.app = Some(app::App::new(
            backend,
            self.view.take(),
            self.instance.clone(),
            preferences,
        ));
        if let Some(app) = &mut self.app {
            app.set_tray_available(self.tray.is_some());
        }
    }
}

impl eframe::App for StartingWindow {
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        if self
            .activation
            .as_ref()
            .is_some_and(|activation| activation.take_show_request())
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        if self.activation.is_some() {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
        while let Some(event) = self.tray.as_ref().and_then(|tray| tray.try_event()) {
            match event {
                TrayEvent::Show => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                TrayEvent::Quit => {
                    // Never show a Windows UAC administrator prompt when exiting
                    // from the tray; only stop an unprivileged user daemon.
                    crate::local::stop_user_background(self.instance.as_deref());
                    self.stop_background = false;
                    self.quitting = true;
                    self.app = None;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
        if self.quitting {
            return;
        }
        if ctx.input(|i| i.viewport().close_requested()) {
            if self.tray.is_some() && self.app.as_ref().is_none_or(|app| app.close_to_tray()) {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            } else {
                // The window is really closing: stop the background first, so
                // the device cannot be controlled afterwards.
                self.stop_background = self.app.as_ref().map_or_else(
                    || {
                        settings::Preferences::load(self.instance.as_deref())
                            .map(|p| p.stop_background_on_exit)
                            .unwrap_or(false)
                    },
                    |app| app.stop_background_on_exit(),
                );
                self.stop_background_now();
            }
        }
        if self.app.is_none() {
            match self.startup.try_recv() {
                Ok(result) => self.open_app(ctx, result),
                Err(TryRecvError::Disconnected) => self.open_app(
                    ctx,
                    Err("无法启动 Windows 服务准备流程，请重新打开 TS Remote。".to_owned()),
                ),
                Err(TryRecvError::Empty) => {}
            }
        }
        if let Some(app) = &mut self.app {
            eframe::App::logic(app, ctx, frame);
        } else {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        if self.quitting {
            return;
        }
        if let Some(app) = &mut self.app {
            eframe::App::ui(app, ui, frame);
        } else {
            ui.ctx().request_repaint_after(Duration::from_millis(100));
            egui::CentralPanel::default().show(ui, |ui| {
                ui.add_space(80.0);
                ui.vertical_centered(|ui| {
                    ui.heading("正在准备 TS Remote…");
                    ui.add_space(12.0);
                    ui.spinner();
                    ui.label("正在检查本机后台，兼容的运行后台会直接复用。");
                    ui.label("安装、启动或必要更新时，可能需要本机 Windows 管理员授权。");
                });
            });
        }
    }
}

/// Opens the window and runs until it is closed.
///
/// `instance` selects the service instance to talk to (development).
/// With `view`, the window connects to that device and shows its screen as
/// soon as the service is reachable.
pub fn run(instance: Option<String>, view: Option<String>) -> eframe::Result {
    run_with_background(instance, view, false)
}

/// Sign-in startup remains silent and never requests administrator rights.
pub fn run_with_background(
    instance: Option<String>,
    view: Option<String>,
    background: bool,
) -> eframe::Result {
    let activation = if view.is_none() {
        let sid = tsremote_platform::security::current_user_sid()
            .map_err(|e| eframe::Error::AppCreation(Box::new(e)))?;
        let name = format!(
            r"Local\tsremote-main-window-{sid}-{}",
            instance.as_deref().unwrap_or("").to_ascii_lowercase()
        );
        let descriptor = format!("D:P(A;;GA;;;SY)(A;;0x00100002;;;{sid})S:(ML;;NW;;;ME)");
        match tsremote_platform::instance::WindowActivation::claim(&name, &descriptor, !background)
            .map_err(|e| eframe::Error::AppCreation(Box::new(e)))?
        {
            Some(activation) => Some(activation),
            None => return Ok(()),
        }
    } else {
        None
    };
    let title = match &instance {
        Some(instance) => format!("TS Remote [{instance}]"),
        None => "TS Remote".to_owned(),
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(title)
            .with_icon(std::sync::Arc::new(egui::IconData {
                rgba: include_bytes!("icon_32x32.rgba").to_vec(),
                width: 32,
                height: 32,
            }))
            .with_visible(!background)
            .with_inner_size([1200.0, 760.0])
            .with_min_inner_size([900.0, 600.0]),
        ..Default::default()
    };
    eframe::run_native(
        "TS Remote",
        options,
        Box::new(move |cc| {
            theme::apply(&cc.egui_ctx);
            Ok(Box::new(StartingWindow::new(
                &cc.egui_ctx,
                instance,
                view,
                background,
                activation,
            )))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_main_window_handles_activation_and_finishes_startup_without_painting() {
        let ctx = egui::Context::default();
        let sid = tsremote_platform::security::current_user_sid().unwrap();
        let name = format!(r"Local\tsremote-hidden-startup-test-{}", std::process::id());
        let descriptor = format!("D:P(A;;GA;;;SY)(A;;GA;;;{sid})");
        let activation =
            tsremote_platform::instance::WindowActivation::claim(&name, &descriptor, false)
                .unwrap();
        let (ready, startup) = mpsc::channel();
        let mut window = StartingWindow {
            app: None,
            startup,
            instance: Some(format!("hidden-startup-test-{}", std::process::id())),
            view: None,
            tray: None,
            tray_error: None,
            quitting: false,
            stop_background: false,
            activation,
        };
        let mut frame = eframe::Frame::_new_kittest();
        assert!(
            tsremote_platform::instance::WindowActivation::claim(&name, &descriptor, true)
                .unwrap()
                .is_none()
        );
        let output = ctx.run_logic(&egui::RawInput::default(), |ctx| {
            eframe::App::logic(&mut window, ctx, &mut frame);
        });
        let commands = output
            .viewport_commands
            .get(&egui::ViewportId::ROOT)
            .unwrap();
        assert!(commands.contains(&egui::ViewportCommand::Visible(true)));
        assert!(commands.contains(&egui::ViewportCommand::Minimized(false)));
        assert!(commands.contains(&egui::ViewportCommand::Focus));
        assert!(window.app.is_none());
        ready.send(Ok(None)).unwrap();
        let _ = ctx.run_logic(&egui::RawInput::default(), |ctx| {
            eframe::App::logic(&mut window, ctx, &mut frame);
        });
        assert!(
            window.app.is_some(),
            "hidden startup must create its backend without a UI pass"
        );
    }
}
