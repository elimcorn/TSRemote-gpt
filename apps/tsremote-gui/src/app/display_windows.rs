//! Native monitor windows share one decoded desktop and retain separate input focus.
use super::*;
use tsremote_protocol::input::InputEvent;
use tsremote_protocol::message::{HostDisplayAction, HostDisplayTarget};

pub(super) struct DisplayWindow {
    display: u8,
    position: Option<egui::Pos2>,
    focus: bool,
    app: Box<App>,
}

fn viewport_id(local_id: u64, display: u8) -> egui::ViewportId {
    egui::ViewportId::from_hash_of(("tsremote-monitor", local_id, display))
}

fn monitor_uv(targets: &[HostDisplayTarget], display: u8) -> Option<egui::Rect> {
    let active: Vec<_> = targets
        .iter()
        .filter(|t| t.active && t.width > 0 && t.height > 0)
        .collect();
    let selected = active.iter().find(|t| t.index == Some(display))?;
    let left = active.iter().map(|t| i64::from(t.left)).min()?;
    let top = active.iter().map(|t| i64::from(t.top)).min()?;
    let right = active
        .iter()
        .map(|t| i64::from(t.left) + i64::from(t.width))
        .max()?;
    let bottom = active
        .iter()
        .map(|t| i64::from(t.top) + i64::from(t.height))
        .max()?;
    let width = (right - left) as f32;
    let height = (bottom - top) as f32;
    Some(egui::Rect::from_min_size(
        egui::pos2(
            (i64::from(selected.left) - left) as f32 / width,
            (i64::from(selected.top) - top) as f32 / height,
        ),
        egui::vec2(
            selected.width as f32 / width,
            selected.height as f32 / height,
        ),
    ))
}

pub(super) fn map_pointer_to_desktop(
    mut events: Vec<InputEvent>,
    uv: egui::Rect,
) -> Vec<InputEvent> {
    for event in &mut events {
        if let InputEvent::MouseMove { x, y } = event {
            *x = ((uv.left() + f32::from(*x) / 65535.0 * uv.width()) * 65535.0)
                .round()
                .clamp(0.0, 65535.0) as u16;
            *y = ((uv.top() + f32::from(*y) / 65535.0 * uv.height()) * 65535.0)
                .round()
                .clamp(0.0, 65535.0) as u16;
        }
    }
    events
}

impl App {
    pub(super) fn display_uv(&self, local_id: u64, display: u8) -> Option<egui::Rect> {
        self.backend.read(|m| {
            m.host_display_state
                .as_ref()
                .filter(|(id, _)| *id == local_id)
                .and_then(|(_, state)| monitor_uv(&state.targets, display))
        })
    }

    pub(super) fn host_display_command(&self, local_id: u64, action: HostDisplayAction) {
        self.backend.send(Command::ConfigureHostDisplay {
            local_id,
            request: tsremote_protocol::message::HostDisplayConfigure { action },
        });
    }

    pub(super) fn select_remote_display(&mut self, viewing: &Viewing, display: u8) {
        self.release_remote_input(viewing.local_id);
        self.follow_attempt = None;
        self.follow_candidate = None;
        let composite = self.backend.read(|m| {
            m.viewing
                .as_ref()
                .is_some_and(|v| v.wanted_display == VideoRequest::ALL_DISPLAYS)
        });
        if composite {
            self.selected_display = Some(display);
            self.backend.send(Command::ConfigureDesktop {
                local_id: viewing.local_id,
                display,
                mode: None,
                restore_mode: false,
                prevent_sleep: true,
            });
        } else {
            self.backend.send(Command::SelectDisplay {
                local_id: viewing.local_id,
                display,
            });
        }
    }

    /// Monitor tabs for the remote window's single top bar. They live in the
    /// toolbar row instead of a separate strip, so the picture keeps one line
    /// of chrome above it.
    pub(super) fn display_tabs(&mut self, ui: &mut egui::Ui, viewing: &Viewing) {
        let targets = self
            .backend
            .read(|m| {
                m.host_display_state
                    .as_ref()
                    .filter(|(id, _)| *id == viewing.local_id)
                    .map(|(_, s)| s.targets.clone())
            })
            .unwrap_or_default();
        self.maintain_virtual_follow(viewing, &targets);
        for (index, display) in viewing.displays.iter().enumerate() {
            let index = index as u8;
            if self.borrowed_view && index != viewing.wanted_display {
                // A detached monitor window shows its own screen; switching
                // here would reconfigure the shared session behind the main
                // window's back.
                continue;
            }
            let target = targets.iter().find(|t| t.index == Some(index));
            let label = format!(
                "{} {} · {}×{}",
                if target.is_some_and(|t| t.is_virtual) {
                    "虚拟屏"
                } else {
                    "显示屏"
                },
                index + 1,
                display.width,
                display.height
            );
            let response = ui.add(
                egui::Button::selectable(viewing.wanted_display == index, label)
                    .sense(egui::Sense::click_and_drag()),
            );
            if response.clicked() {
                self.select_remote_display(viewing, index);
            }
            if response.drag_stopped() && !self.borrowed_view {
                let origin =
                    ui.input(|i| i.viewport().outer_rect.map(|r| r.min).unwrap_or_default());
                let position = ui
                    .input(|i| i.pointer.latest_pos())
                    .map(|p| origin + p.to_vec2());
                self.display_detach_request = Some((index, position));
            }
            response.context_menu(|ui| {
                if ui.button("选中此屏幕").clicked() {
                    self.select_remote_display(viewing, index);
                    ui.close();
                }
                if !self.borrowed_view && ui.button("分离为独立窗口").clicked() {
                    self.display_detach_request = Some((index, None));
                    ui.close();
                }
                if ui.button("仅使用虚拟屏").clicked() {
                    self.host_display_command(
                        viewing.local_id,
                        HostDisplayAction::OnlyVirtual { enabled: true },
                    );
                    ui.close();
                }
                if ui.button("恢复所有显示屏").clicked() {
                    self.host_display_command(
                        viewing.local_id,
                        HostDisplayAction::OnlyVirtual { enabled: false },
                    );
                    ui.close();
                }
                if ui.button("分辨率与刷新率…").clicked() {
                    self.select_remote_display(viewing, index);
                    self.control_center_open = true;
                    self.screen_menu = ScreenMenu::Display;
                    ui.close();
                }
                ui.menu_button("观看缩放", |ui| self.scale_controls(ui));
                if let Some(target) = target {
                    ui.menu_button("被控端系统缩放", |ui| {
                        for percent in [100, 125, 150, 175, 200, 225, 250, 300] {
                            if ui
                                .selectable_label(
                                    target.scale_percent == Some(percent),
                                    format!("{percent}%"),
                                )
                                .clicked()
                            {
                                self.host_display_command(
                                    viewing.local_id,
                                    HostDisplayAction::Scale {
                                        device: target.device.clone(),
                                        percent,
                                    },
                                );
                                ui.close();
                            }
                        }
                    });
                    if target.is_virtual {
                        if ui.button("使用被控端分辨率").clicked() {
                            // Select the monitor first: its supported modes
                            // arrive with the next desktop report.
                            self.select_remote_display(viewing, index);
                            self.virtual_follow = Some(super::VirtualFollow {
                                local_id: viewing.local_id,
                                started: Instant::now(),
                                before: 0,
                                display: Some(index),
                            });
                            ui.close();
                        }
                        if ui.button("删除此虚拟屏").clicked() {
                            self.host_display_command(
                                viewing.local_id,
                                HostDisplayAction::RemoveVirtual {
                                    device: target.device.clone(),
                                },
                            );
                            ui.close();
                        }
                    }
                }
            });
        }
        if !self.borrowed_view {
            let add = ui
                .button("＋ 虚拟屏")
                .on_hover_text("在被控端新增一个虚拟显示屏，并自动使用被控端分辨率；拖动屏幕标签可分离窗口，右键可设置");
            if add.clicked() {
                // The new monitor appears after the driver restarts, so remember
                // how many virtual monitors existed to recognise it.
                let before = targets.iter().filter(|t| t.active && t.is_virtual).count();
                self.request_virtual_follow(viewing.local_id, before);
                self.host_display_command(viewing.local_id, HostDisplayAction::AddVirtual);
            }
        }
    }

    pub(super) fn show_display_windows(&mut self, ctx: &egui::Context) {
        if let Some((display, position)) = self.display_detach_request.take() {
            self.detach_monitor(ctx, display, position);
        }
        let Some(viewing) = self.backend.read(|m| m.viewing.clone()) else {
            self.display_windows.clear();
            return;
        };
        if self.backend.read(|m| {
            m.host_display_state
                .as_ref()
                .is_some_and(|(id, state)| *id == viewing.local_id && state.only_virtual)
        }) {
            self.display_windows.clear();
            return;
        }
        let mut windows = std::mem::take(&mut self.display_windows);
        windows.retain_mut(|window| {
            let mut close = false;
            let mut builder = egui::ViewportBuilder::default()
                .with_title(format!(
                    "TS Remote · {} · 显示屏 {}",
                    viewing.peer,
                    window.display + 1
                ))
                .with_inner_size([1120.0, 760.0])
                .with_min_inner_size([640.0, 420.0])
                .with_taskbar(true);
            if let Some(position) = window.position.take() {
                builder = builder.with_position(position);
            }
            ctx.show_viewport_immediate(
                viewport_id(viewing.local_id, window.display),
                builder,
                |ui, _| {
                    if ui.input(|i| i.viewport().close_requested()) {
                        close = true;
                        return;
                    }
                    if window.focus {
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Focus);
                        window.focus = false;
                    }
                    window.app.render_ui(ui);
                    close |= window.app.remote_closed;
                },
            );
            !close
        });
        self.display_windows = windows;
    }

    fn detach_monitor(&mut self, _ctx: &egui::Context, display: u8, position: Option<egui::Pos2>) {
        if let Some(window) = self
            .display_windows
            .iter_mut()
            .find(|w| w.display == display)
        {
            window.focus = true;
            return;
        }
        let Some(viewing) = self.backend.read(|m| m.viewing.clone()) else {
            return;
        };
        if self.display_uv(viewing.local_id, display).is_none() {
            self.host_display_command(viewing.local_id, HostDisplayAction::Refresh);
            self.backend.notify(
                false,
                "等待被控端更新显示屏信息；两端需要 0.2.12 或更新版本。",
            );
            return;
        }
        self.release_remote_input(viewing.local_id);
        self.shared_texture.get_or_insert_with(|| {
            std::sync::Arc::new(std::sync::Mutex::new(self.texture.clone()))
        });
        self.shared_picture_samples.get_or_insert_with(|| {
            std::sync::Arc::new(std::sync::Mutex::new(self.picture_samples.clone()))
        });
        self.selected_display
            .get_or_insert(viewing.wanted_display.min(254));
        let mut app = App::new(
            self.backend.clone(),
            None,
            self.instance.clone(),
            self.preferences.clone(),
        );
        app.borrowed_view = true;
        app.remote_child = true;
        app.viewed = Some(viewing.local_id);
        app.tab = Tab::Screen;
        app.selected_display = Some(display);
        app.shared_texture = self.shared_texture.clone();
        app.texture = self.texture.clone();
        app.shared_picture_samples = self.shared_picture_samples.clone();
        app.picture_samples = self.picture_samples.clone();
        app.sound = false;
        app.control = self.control;
        self.display_windows.push(DisplayWindow {
            display,
            position,
            focus: true,
            app: Box::new(app),
        });
        if viewing.wanted_display != VideoRequest::ALL_DISPLAYS {
            self.texture = None;
            if let Some(shared) = &self.shared_texture {
                *shared.lock().unwrap_or_else(|p| p.into_inner()) = None;
            }
            self.picture_samples = None;
            if let Some(shared) = &self.shared_picture_samples {
                *shared.lock().unwrap_or_else(|p| p.into_inner()) = None;
            }
            self.backend.send(Command::SelectDisplay {
                local_id: viewing.local_id,
                display: VideoRequest::ALL_DISPLAYS,
            });
        }
        self.backend.send(Command::ConfigureDesktop {
            local_id: viewing.local_id,
            display,
            mode: None,
            restore_mode: false,
            prevent_sleep: true,
        });
    }

    pub(super) fn maintain_display_windows(&mut self, ctx: &egui::Context) {
        let Some(local_id) = self.viewed else {
            return;
        };
        for window in &mut self.display_windows {
            if let Some(info) = ctx.input(|i| {
                i.raw
                    .viewports
                    .get(&viewport_id(local_id, window.display))
                    .cloned()
            }) {
                window.app.maintain_viewport_activity(&info);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn target(index: u8, left: i32, top: i32, width: u32, height: u32) -> HostDisplayTarget {
        HostDisplayTarget {
            device: format!("DISPLAY{index}"),
            name: String::new(),
            active: true,
            is_virtual: false,
            scale_percent: Some(100),
            index: Some(index),
            left,
            top,
            width,
            height,
        }
    }
    #[test]
    fn negative_monitor_positions_crop_and_route_the_same_desktop() {
        let targets = vec![
            target(0, 0, 0, 1920, 1080),
            target(1, -1280, -200, 1280, 1024),
        ];
        let uv = monitor_uv(&targets, 1).unwrap();
        assert_eq!(uv.min, egui::Pos2::ZERO);
        assert!((uv.width() - 0.4).abs() < 0.0001);
        assert!((uv.height() - 0.8).abs() < 0.0001);
        let mapped = map_pointer_to_desktop(
            vec![
                InputEvent::MouseMove { x: 65535, y: 65535 },
                InputEvent::Key {
                    vk: 0x41,
                    down: true,
                },
            ],
            uv,
        );
        assert_eq!(mapped[0], InputEvent::MouseMove { x: 26214, y: 52428 });
        assert_eq!(
            mapped[1],
            InputEvent::Key {
                vk: 0x41,
                down: true
            }
        );
        assert!(monitor_uv(&targets, 2).is_none());
    }
    #[test]
    fn closing_a_detached_monitor_does_not_stop_its_shared_remote_session() {
        let (backend, mut receive) = Backend::for_ui_test(Default::default());
        let mut app = App::new(backend, None, None, Preferences::default());
        app.borrowed_view = true;
        app.viewed = Some(7);
        app.remote_child = true;
        app.exit_remote(&egui::Context::default(), 7);
        drop(app);
        while let Some(command) = receive() {
            assert!(!matches!(command, Command::StopVideo { .. }));
        }
    }

    /// A view with one physical and one virtual monitor, for toolbar tests.
    fn two_monitor_view() -> (crate::backend::Model, u64) {
        let viewing = Viewing {
            local_id: 7,
            peer: "WIN11".into(),
            quality: Quality {
                max_width: 0,
                fps: 30,
                bitrate_kbps: 8000,
            },
            wanted_display: 0,
            displays: vec![
                tsremote_protocol::message::DisplayDesc {
                    width: 3838,
                    height: 1858,
                    primary: true,
                },
                tsremote_protocol::message::DisplayDesc {
                    width: 1920,
                    height: 1080,
                    primary: false,
                },
            ],
            display: 0,
            cursor: 0,
            restored_audio: None,
        };
        let mut model = crate::backend::Model::default();
        model.viewing = Some(viewing);
        model.host_display_state = Some((
            7,
            tsremote_protocol::message::HostDisplayState {
                targets: vec![
                    HostDisplayTarget {
                        device: r"\\.\DISPLAY1".into(),
                        name: "physical".into(),
                        active: true,
                        is_virtual: false,
                        scale_percent: Some(100),
                        index: Some(0),
                        left: 0,
                        top: 0,
                        width: 3838,
                        height: 1858,
                    },
                    HostDisplayTarget {
                        device: r"\\.\DISPLAY9".into(),
                        name: "virtual".into(),
                        active: true,
                        is_virtual: true,
                        scale_percent: Some(100),
                        index: Some(1),
                        left: 3838,
                        top: 0,
                        width: 1920,
                        height: 1080,
                    },
                ],
                only_virtual: false,
                virtual_limit: 4,
            },
        ));
        (model, 7)
    }

    fn render_remote_screen(app: &mut App) -> egui::FullOutput {
        let ctx = egui::Context::default();
        let input = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            focused: true,
            ..Default::default()
        };
        // Areas settle their size on the second frame; textures must be
        // consumed or the delta panics on drop.
        let mut warmup = ctx.run_ui(input(), |ui| app.render_ui(ui));
        warmup.textures_delta.clear();
        let mut output = ctx.run_ui(input(), |ui| app.render_ui(ui));
        output.textures_delta.clear();
        output
    }

    fn texts(output: &egui::FullOutput) -> Vec<String> {
        let mut found = Vec::new();
        let mut stack: Vec<&egui::Shape> = output.shapes.iter().map(|shape| &shape.shape).collect();
        while let Some(shape) = stack.pop() {
            match shape {
                egui::Shape::Text(text) => found.push(text.galley.job.text.clone()),
                egui::Shape::Vec(shapes) => stack.extend(shapes.iter()),
                _ => {}
            }
        }
        found
    }

    fn text_top(output: &egui::FullOutput, label: &str) -> f32 {
        fn find(shape: &egui::Shape, label: &str) -> Option<egui::Pos2> {
            match shape {
                egui::Shape::Text(text) if text.galley.job.text == label => Some(text.pos),
                egui::Shape::Vec(shapes) => shapes.iter().find_map(|shape| find(shape, label)),
                _ => None,
            }
        }
        output
            .shapes
            .iter()
            .find_map(|shape| find(&shape.shape, label))
            .unwrap_or_else(|| panic!("the toolbar did not show {label}"))
            .y
    }

    #[test]
    fn fullscreen_keeps_only_the_floating_button_and_the_picture() {
        let (model, local_id) = two_monitor_view();
        let (backend, _) = Backend::for_ui_test(model);
        let mut app = App::new(backend, None, None, Preferences::default());
        app.viewed = Some(local_id);
        app.tab = Tab::Screen;
        app.fullscreen = true;
        let output = render_remote_screen(&mut app);
        let shown = texts(&output);
        assert!(
            !shown.iter().any(|text| text == "控制中心 ▾"),
            "fullscreen must not keep the connection toolbar: {shown:?}"
        );
        assert!(
            shown.iter().any(|text| text == "☰"),
            "fullscreen keeps the floating button: {shown:?}"
        );
        assert!(
            !shown.iter().any(|text| text.starts_with("显示屏 1")),
            "fullscreen must not keep the monitor tabs: {shown:?}"
        );
        let picture = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Rect(rect) if rect.fill == Color32::BLACK => Some(rect.rect),
                _ => None,
            })
            .expect("the remote picture is always painted");
        assert_eq!(
            picture.top(),
            0.0,
            "fullscreen keeps no room for a toolbar above the picture"
        );
        assert_eq!(picture.width(), 1280.0);
    }

    #[test]
    fn monitor_tabs_and_connection_controls_share_one_toolbar_row() {
        let (model, local_id) = two_monitor_view();
        let (backend, _) = Backend::for_ui_test(model);
        let mut app = App::new(backend, None, None, Preferences::default());
        app.viewed = Some(local_id);
        app.tab = Tab::Screen;
        let output = render_remote_screen(&mut app);
        let physical = text_top(&output, "显示屏 1 · 3838×1858");
        let virtual_tab = text_top(&output, "虚拟屏 2 · 1920×1080");
        let center = text_top(&output, "控制中心 ▾");
        // One row: the monitor tabs sit at the same height as the connection
        // controls, and are not repeated in a second strip below.
        assert!(
            (physical - center).abs() < 30.0,
            "monitor tabs and connection controls split into two rows"
        );
        assert!((virtual_tab - center).abs() < 30.0);
        assert_eq!(
            texts(&output)
                .iter()
                .filter(|text| *text == "显示屏 1 · 3838×1858")
                .count(),
            1,
            "the monitor tabs must be drawn exactly once"
        );
    }

    #[test]
    fn a_virtual_monitor_takes_the_controlled_computers_resolution() {
        use tsremote_protocol::message::{DesktopState, HostDisplayState};
        let viewing = Viewing {
            local_id: 7,
            peer: "WIN11".into(),
            quality: Quality {
                max_width: 0,
                fps: 30,
                bitrate_kbps: 8000,
            },
            wanted_display: 1,
            displays: vec![
                tsremote_protocol::message::DisplayDesc {
                    width: 3840,
                    height: 2160,
                    primary: true,
                },
                tsremote_protocol::message::DisplayDesc {
                    width: 1920,
                    height: 1080,
                    primary: false,
                },
            ],
            display: 1,
            cursor: 0,
            restored_audio: None,
        };
        let target = |index: u8, virtual_display: bool, width: u32, height: u32, left: i32| {
            HostDisplayTarget {
                device: format!(r"\\.\DISPLAY{}", index + 1),
                name: format!("monitor {index}"),
                active: true,
                is_virtual: virtual_display,
                scale_percent: Some(100),
                index: Some(index),
                left,
                top: 0,
                width,
                height,
            }
        };
        let targets = vec![
            target(0, false, 3840, 2160, 0),
            target(1, true, 1920, 1080, 3840),
        ];
        let mut model = crate::backend::Model::default();
        model.viewing = Some(viewing.clone());
        model.host_display_state = Some((
            7,
            HostDisplayState {
                targets: targets.clone(),
                only_virtual: false,
                virtual_limit: 4,
            },
        ));
        model.desktop_states.insert(
            (7, 1),
            DesktopState {
                display: 1,
                current: DesktopMode {
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60,
                },
                supported: vec![
                    DesktopMode {
                        width: 1920,
                        height: 1080,
                        refresh_hz: 60,
                    },
                    DesktopMode {
                        width: 3840,
                        height: 2160,
                        refresh_hz: 60,
                    },
                ],
                changed: false,
                prevent_sleep: true,
            },
        );
        let (backend, mut receive) = Backend::for_ui_test(model);
        let mut app = App::new(backend, None, None, Preferences::default());
        app.viewed = Some(7);
        app.tab = Tab::Screen;
        app.virtual_follow = Some(super::VirtualFollow {
            local_id: 7,
            started: Instant::now(),
            before: 0,
            display: Some(1),
        });
        app.maintain_virtual_follow(&viewing, &targets);
        assert!(
            app.virtual_follow.is_none(),
            "the request settles once the mode is known"
        );
        let mut configured = None;
        while let Some(command) = receive() {
            if let Command::ConfigureDesktop {
                local_id,
                display,
                mode,
                ..
            } = command
            {
                configured = Some((local_id, display, mode));
            }
        }
        assert_eq!(
            configured,
            Some((
                7,
                1,
                Some(DesktopMode {
                    width: 3840,
                    height: 2160,
                    refresh_hz: 60
                })
            )),
            "the virtual monitor takes the controlled computer's own size"
        );
    }

    #[test]
    fn a_new_virtual_monitor_waits_for_the_next_topology_report() {
        let (model, local_id) = two_monitor_view();
        let (backend, _) = Backend::for_ui_test(model);
        let mut app = App::new(backend, None, None, Preferences::default());
        app.viewed = Some(local_id);
        app.tab = Tab::Screen;
        let viewing = app.backend.read(|m| m.viewing.clone()).unwrap();
        let targets = app
            .backend
            .read(|m| m.host_display_state.clone().unwrap().1.targets);
        // One virtual monitor existed when "＋ 虚拟屏" was clicked; nothing new
        // has arrived yet, so the request stays pending.
        app.request_virtual_follow(local_id, 1);
        app.maintain_virtual_follow(&viewing, &targets);
        assert!(app.virtual_follow.is_some());
        // A second virtual monitor appears.
        let mut more = targets.clone();
        more.push(HostDisplayTarget {
            device: r"\\.\DISPLAY10".into(),
            name: "virtual 2".into(),
            active: true,
            is_virtual: true,
            scale_percent: Some(100),
            index: Some(2),
            left: 5758,
            top: 0,
            width: 1920,
            height: 1080,
        });
        app.maintain_virtual_follow(&viewing, &more);
        // Its modes are unknown, so the window selects it and keeps waiting.
        assert!(app.virtual_follow.is_some());
    }

    #[test]
    fn remote_screen_render_processes_monitor_detach_requests() {
        let viewing = Viewing {
            local_id: 7,
            peer: "peer".into(),
            quality: Quality {
                max_width: 0,
                fps: 30,
                bitrate_kbps: 8000,
            },
            wanted_display: 0,
            displays: vec![],
            display: 0,
            cursor: 0,
            restored_audio: None,
        };
        let mut model = crate::backend::Model::default();
        model.viewing = Some(viewing);
        let (backend, mut receive) = Backend::for_ui_test(model);
        let mut app = App::new(backend, None, None, Preferences::default());
        app.viewed = Some(7);
        app.tab = Tab::Screen;
        app.display_detach_request = Some((0, None));
        let mut output = egui::Context::default().run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 800.0),
                )),
                ..Default::default()
            },
            |ui| app.render_ui(ui),
        );
        output.textures_delta.clear();
        assert!(
            app.display_detach_request.is_none(),
            "the remote-screen branch must handle detach requests"
        );
        let mut refresh = false;
        while let Some(command) = receive() {
            refresh |= matches!(
                command,
                Command::ConfigureHostDisplay {
                    local_id: 7,
                    request: tsremote_protocol::message::HostDisplayConfigure {
                        action: HostDisplayAction::Refresh
                    }
                }
            );
        }
        assert!(
            refresh,
            "detaching without geometry requests a current monitor report"
        );
    }
}
