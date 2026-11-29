//! One native remote window, with independently owned device tabs.
use super::*;

struct RemoteTab {
    target: String,
    app: App,
}

#[derive(Default)]
pub(super) struct RemoteWorkspace {
    tabs: Vec<RemoteTab>,
    active: usize,
    focus_requested: bool,
}

fn target_index<'a>(mut targets: impl Iterator<Item = &'a str>, target: &str) -> Option<usize> {
    targets.position(|known| known.eq_ignore_ascii_case(target))
}

impl App {
    pub(super) fn maintain_remote_workspace_activity(&mut self, ctx: &egui::Context) {
        let id = egui::ViewportId::from_hash_of("tsremote-remote-workspace");
        let viewport = ctx.input(|input| input.raw.viewports.get(&id).cloned());
        if let Some(viewport) = viewport
            && let Some(workspace) = &mut self.remote_workspace
            && let Some(tab) = workspace.tabs.get_mut(workspace.active)
        {
            // The root may be hidden while this native viewer is focused.
            // Use this viewer's own state rather than the main window's.
            tab.app.maintain_viewport_activity(&viewport);
        }
    }

    pub(super) fn open_remote_workspace(&mut self, ctx: &egui::Context, target: String) {
        if ctx.embed_viewports() {
            if let Err(error) = crate::local::open_remote_window(self.instance.as_deref(), &target)
            {
                self.backend.notify(false, error);
            }
            return;
        }
        let mut workspace = self.remote_workspace.take().unwrap_or_default();
        if let Some(index) = target_index(
            workspace.tabs.iter().map(|tab| tab.target.as_str()),
            &target,
        ) {
            workspace.select(index, ctx);
        } else {
            workspace.deactivate(ctx);
            let repaint = ctx.clone();
            let backend = Backend::spawn(self.instance.clone(), move || repaint.request_repaint());
            let preferences = crate::settings::Preferences::load(self.instance.as_deref())
                .unwrap_or_else(|_| self.preferences.clone());
            let mut app = App::new(
                backend,
                Some(target.clone()),
                self.instance.clone(),
                preferences,
            );
            app.remote_child = true;
            workspace.tabs.push(RemoteTab { target, app });
            workspace.active = workspace.tabs.len() - 1;
        }
        workspace.focus_requested = true;
        self.remote_workspace = Some(workspace);
    }

    pub(super) fn show_remote_workspace(&mut self, ctx: &egui::Context) {
        let Some(mut workspace) = self.remote_workspace.take() else {
            return;
        };
        let mut close = false;
        ctx.show_viewport_immediate(
            egui::ViewportId::from_hash_of("tsremote-remote-workspace"),
            egui::ViewportBuilder::default()
                .with_title("TS Remote · 远程控制")
                .with_inner_size([1280.0, 800.0])
                .with_min_inner_size([720.0, 520.0]),
            |ui, _class| {
                let ctx = ui.ctx().clone();
                if ctx.input(|i| i.viewport().close_requested()) {
                    close = true;
                    workspace.deactivate(&ctx);
                    for tab in &mut workspace.tabs {
                        let local_id = tab.app.viewed.or_else(|| {
                            tab.app
                                .backend
                                .read(|m| m.viewing.as_ref().map(|v| v.local_id))
                        });
                        if let Some(local_id) = local_id {
                            tab.app.release_remote_input(local_id);
                            tab.app.stop_microphone(local_id);
                            tab.app.backend.send(Command::StopVideo { local_id });
                            tab.app.backend.send(Command::Disconnect { local_id });
                        }
                    }
                    return;
                }
                if workspace.focus_requested {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    workspace.focus_requested = false;
                }
                let mut select = None;
                let mut remove = None;
                let mut add_device = false;
                // A picture-only window keeps no device bar either: only the
                // floating button stays, and Ctrl+Alt+F or F8 brings it back.
                let picture_only = workspace
                    .tabs
                    .get(workspace.active)
                    .is_some_and(|tab| tab.app.fullscreen);
                // One device needs no tab bar: the toolbar already names it.
                // Only a second device makes the row worth its space.
                let single_device = workspace.tabs.len() <= 1;
                if !picture_only && !single_device {
                    egui::Panel::top("remote-device-tabs").show(ui, |ui| {
                        egui::ScrollArea::horizontal().show(ui, |ui| {
                            ui.horizontal(|ui| {
                                for (index, tab) in workspace.tabs.iter().enumerate() {
                                    let name = tab
                                        .app
                                        .backend
                                        .read(|m| m.viewing.as_ref().map(|v| v.peer.clone()))
                                        .filter(|name| !name.is_empty())
                                        .unwrap_or_else(|| tab.target.clone());
                                    if ui
                                        .selectable_label(workspace.active == index, name)
                                        .clicked()
                                    {
                                        select = Some(index);
                                    }
                                    if ui
                                        .small_button("×")
                                        .on_hover_text("结束此设备的远控")
                                        .clicked()
                                    {
                                        remove = Some(index);
                                    }
                                    ui.separator();
                                }
                                add_device = ui.button("＋ 添加设备").clicked();
                            });
                        });
                    });
                }
                if let Some(index) = select {
                    workspace.select(index, &ctx);
                }
                if let Some(index) = remove {
                    workspace.remove(index, &ctx);
                }
                if add_device {
                    ctx.send_viewport_cmd_to(
                        egui::ViewportId::ROOT,
                        egui::ViewportCommand::Visible(true),
                    );
                    ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Focus);
                }
                let mut ended = None;
                if let Some(tab) = workspace.tabs.get_mut(workspace.active) {
                    // Popup, keyboard focus and edit state belong to this device.
                    ui.push_id(&tab.target, |ui| tab.app.render_ui(ui));
                    if tab.app.remote_closed {
                        ended = Some(workspace.active);
                    }
                }
                if let Some(index) = ended {
                    workspace.remove(index, &ctx);
                }
                close |= workspace.tabs.is_empty();
            },
        );
        if !close {
            self.remote_workspace = Some(workspace);
        }
    }
}

impl RemoteWorkspace {
    fn deactivate(&mut self, ctx: &egui::Context) {
        if let Some(tab) = self.tabs.get_mut(self.active) {
            if let Some(id) = tab.app.viewed {
                tab.app.release_remote_input(id);
                tab.app.stop_microphone(id);
                tab.app.backend.send(Command::SetAudio {
                    local_id: id,
                    enabled: false,
                });
            }
            tab.app.clipboard = None;
            tab.app.pending_clipboard = None;
            tab.app.control_center_open = false;
            tab.app.show_shortcut_config = false;
            tab.app.show_custom_quality = false;
            tab.app.screen_menu = ScreenMenu::None;
        }
        egui::Popup::close_all(ctx);
    }
    fn select(&mut self, index: usize, ctx: &egui::Context) {
        if index == self.active || index >= self.tabs.len() {
            return;
        }
        self.deactivate(ctx);
        self.active = index;
        if let Some(tab) = self.tabs.get(index)
            && let Some(id) = tab.app.viewed
        {
            tab.app.backend.send(Command::SetAudio {
                local_id: id,
                enabled: tab.app.sound,
            });
        }
    }
    fn remove(&mut self, index: usize, ctx: &egui::Context) {
        if index >= self.tabs.len() {
            return;
        }
        let active_removed = index == self.active;
        if active_removed {
            self.deactivate(ctx);
        }
        // Closing a device tab ends its session, not only its picture.
        if let Some(tab) = self.tabs.get(index)
            && let Some(local_id) = tab.app.viewed.or_else(|| {
                tab.app
                    .backend
                    .read(|m| m.viewing.as_ref().map(|v| v.local_id))
            })
        {
            tab.app.backend.send(Command::StopVideo { local_id });
            tab.app.backend.send(Command::Disconnect { local_id });
        }
        self.tabs.remove(index);
        self.active = if index < self.active {
            self.active - 1
        } else {
            self.active.min(self.tabs.len().saturating_sub(1))
        };
        if active_removed
            && let Some(tab) = self.tabs.get(self.active)
            && let Some(id) = tab.app.viewed
        {
            tab.app.backend.send(Command::SetAudio {
                local_id: id,
                enabled: tab.app.sound,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_root_keeps_a_focused_remote_viewer_and_suspends_it_when_minimized() {
        use tsremote_protocol::input::InputEvent;
        use tsremote_protocol::message::MicrophoneCommand;

        let (root_backend, _) = Backend::for_ui_test(Default::default());
        let mut root = App::new(root_backend, None, None, Preferences::default());
        let (backend, mut receive) = Backend::for_ui_test(Default::default());
        let mut child = App::new(backend, None, None, Preferences::default());
        child.viewed = Some(9);
        child.microphone_requested = true;
        let event = egui::Event::Key {
            key: egui::Key::A,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let _ = child.mapper.translate(&[event], egui::Rect::EVERYTHING);
        root.remote_workspace = Some(RemoteWorkspace {
            tabs: vec![RemoteTab {
                target: "node-a".into(),
                app: child,
            }],
            ..Default::default()
        });
        let ctx = egui::Context::default();
        let id = egui::ViewportId::from_hash_of("tsremote-remote-workspace");
        let mut input = egui::RawInput::default();
        input
            .viewports
            .get_mut(&egui::ViewportId::ROOT)
            .unwrap()
            .minimized = Some(true);
        input.viewports.insert(
            id,
            egui::ViewportInfo {
                minimized: Some(false),
                occluded: Some(false),
                focused: Some(true),
                ..Default::default()
            },
        );
        let mut frame = eframe::Frame::_new_kittest();
        let _ = ctx.run_logic(&input, |ctx| eframe::App::logic(&mut root, ctx, &mut frame));
        assert_eq!(
            receive(),
            None,
            "hidden main window interrupted its focused remote viewer"
        );
        input.viewports.get_mut(&id).unwrap().minimized = Some(true);
        let _ = ctx.run_logic(&input, |ctx| eframe::App::logic(&mut root, ctx, &mut frame));
        assert_eq!(
            receive(),
            Some(Command::Input {
                local_id: 9,
                events: vec![InputEvent::Key {
                    vk: 0x41,
                    down: false
                }]
            })
        );
        assert_eq!(
            receive(),
            Some(Command::ConfigureMicrophone {
                local_id: 9,
                command: MicrophoneCommand::Stop
            })
        );
        assert_eq!(receive(), None);
    }

    #[test]
    fn opening_a_known_device_selects_its_existing_tab() {
        assert_eq!(
            target_index(["node-a", "Node-B"].into_iter(), "node-b"),
            Some(1)
        );
        assert_eq!(target_index(["node-a"].into_iter(), "node-c"), None);
    }

    #[test]
    fn fullscreen_hides_the_device_bar_above_the_picture() {
        use tsremote_protocol::message::DisplayDesc;
        let viewing = Viewing {
            local_id: 9,
            peer: "WIN11".into(),
            quality: Quality {
                max_width: 0,
                fps: 30,
                bitrate_kbps: 8000,
            },
            wanted_display: 0,
            displays: vec![DisplayDesc {
                width: 1920,
                height: 1080,
                primary: true,
            }],
            display: 0,
            cursor: 0,
            restored_audio: None,
        };
        let mut model = crate::backend::Model::default();
        model.viewing = Some(viewing);
        let (root_backend, _) = Backend::for_ui_test(Default::default());
        let mut root = App::new(root_backend, None, None, Preferences::default());
        let (backend, _) = Backend::for_ui_test(model);
        let mut child = App::new(backend, None, None, Preferences::default());
        child.viewed = Some(9);
        child.tab = Tab::Screen;
        child.fullscreen = true;
        root.remote_workspace = Some(RemoteWorkspace {
            tabs: vec![RemoteTab {
                target: "node-a".into(),
                app: child,
            }],
            ..Default::default()
        });
        let ctx = egui::Context::default();
        let input = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            focused: true,
            ..Default::default()
        };
        let render = |root: &mut App, ctx: &egui::Context| {
            let mut output = ctx.run_ui(input(), |ui| {
                root.render_ui(ui);
                root.show_remote_workspace(ui.ctx());
            });
            output.textures_delta.clear();
            output
        };
        let _ = render(&mut root, &ctx);
        let output = render(&mut root, &ctx);
        let mut texts = Vec::new();
        let mut stack: Vec<&egui::Shape> = output.shapes.iter().map(|shape| &shape.shape).collect();
        while let Some(shape) = stack.pop() {
            match shape {
                egui::Shape::Text(text) => texts.push(text.galley.job.text.clone()),
                egui::Shape::Vec(shapes) => stack.extend(shapes.iter()),
                _ => {}
            }
        }
        assert!(
            !texts.iter().any(|text| text.contains("添加设备")),
            "fullscreen must hide the device bar: {texts:?}"
        );
        assert!(
            !texts.iter().any(|text| text == "WIN11"),
            "fullscreen must hide the device tab: {texts:?}"
        );
        assert!(
            texts.iter().any(|text| text == "☰"),
            "fullscreen keeps the floating button: {texts:?}"
        );
    }
    #[test]
    fn custom_megabytes_are_converted_to_protocol_bits_without_losing_other_settings() {
        let quality = Quality {
            max_width: 2880,
            fps: 90,
            bitrate_kbps: 8000,
        };
        let wanted = quality.with_bitrate_mb_per_sec(2.5);
        assert_eq!(
            wanted,
            Quality {
                max_width: 2880,
                fps: 90,
                bitrate_kbps: 20_000
            }
        );
        assert_eq!(wanted.bitrate_mb_per_sec(), 2.5);
        assert_eq!(quality.with_bitrate_mb_per_sec(f64::NAN), quality);
        assert_eq!(
            quality.with_bitrate_mb_per_sec(-1.0).bitrate_kbps,
            VideoRequest::MIN_BITRATE_KBPS
        );
        assert_eq!(
            quality.with_bitrate_mb_per_sec(1e9).bitrate_kbps,
            VideoRequest::MAX_BITRATE_KBPS
        );
    }
}
