//! Monitor selection and temporary desktop modes, independent of menu lifetime.
use super::*;

fn local_pixels(ctx: &egui::Context) -> Option<(u32, u32)> {
    // egui-winit reports the current monitor in points using pixels_per_point,
    // including Windows DPI and egui zoom. Multiplying recovers physical pixels.
    let size = ctx.input(|i| i.viewport().monitor_size)? * ctx.pixels_per_point();
    let pixels = (size.x.round() as u32, size.y.round() as u32);
    ((320..=16384).contains(&pixels.0) && (200..=16384).contains(&pixels.1)).then_some(pixels)
}

/// Exact mode when the device offers it, otherwise the closest real mode.
pub(super) fn matching_mode(
    modes: &[DesktopMode],
    target: (u32, u32),
    hz: u32,
) -> Option<DesktopMode> {
    mode_for_resolution(modes, target.0, target.1, hz).or_else(|| {
        // Avoid falling back to tiny legacy modes (e.g. 800x600 for 2160x1440)
        // merely because 4:3 is numerically closer to 3:2 than 16:9.
        let target_area = u64::from(target.0) * u64::from(target.1);
        modes.iter().copied().min_by_key(|m| {
            let mode_area = u64::from(m.width) * u64::from(m.height);
            let too_small = mode_area.saturating_mul(4) < target_area;
            let cross = (u64::from(m.width) * u64::from(target.1))
                .abs_diff(u64::from(target.0) * u64::from(m.height));
            let denom = (u64::from(m.width) * u64::from(target.1)
                + u64::from(target.0) * u64::from(m.height))
            .max(1);
            let aspect_bucket = (cross * 200) / denom;
            let area_diff = mode_area.abs_diff(target_area);
            (
                too_small,
                aspect_bucket,
                area_diff,
                m.refresh_hz.abs_diff(hz),
            )
        })
    })
}

fn desktop_mode_picker(
    ui: &mut egui::Ui,
    supported: &[DesktopMode],
    current: DesktopMode,
) -> Option<DesktopMode> {
    let mut resolutions: Vec<_> = supported
        .iter()
        .map(|mode| (mode.width, mode.height))
        .collect();
    resolutions.sort_unstable_by(|a, b| b.cmp(a));
    resolutions.dedup();
    let mut resolution = (current.width, current.height);
    ui.label("被控端分辨率");
    egui::ComboBox::from_id_salt("remote-desktop-resolution")
        .width(220.0)
        .selected_text(format!("{} × {}", resolution.0, resolution.1))
        .show_ui(ui, |ui| {
            for size in resolutions {
                ui.selectable_value(&mut resolution, size, format!("{} × {}", size.0, size.1));
            }
        });
    let mut selected =
        mode_for_resolution(supported, resolution.0, resolution.1, current.refresh_hz)?;
    let mut rates: Vec<_> = supported
        .iter()
        .filter(|mode| (mode.width, mode.height) == resolution)
        .map(|mode| mode.refresh_hz)
        .collect();
    rates.sort_unstable_by(|a, b| b.cmp(a));
    rates.dedup();
    ui.label("被控端刷新率");
    egui::ComboBox::from_id_salt("remote-desktop-refresh")
        .width(220.0)
        .selected_text(format!("{} Hz", selected.refresh_hz))
        .show_ui(ui, |ui| {
            for hz in rates {
                ui.selectable_value(&mut selected.refresh_hz, hz, format!("{hz} Hz"));
            }
        });
    (selected != current).then_some(selected)
}

impl App {
    /// Size of the controlled computer's own screen: the physical monitor at
    /// the desktop origin, or the first physical one.
    fn host_primary_size(&self, local_id: u64) -> Option<(u32, u32)> {
        self.backend.read(|m| {
            let (_, state) = m
                .host_display_state
                .as_ref()
                .filter(|(id, _)| *id == local_id)?;
            let physical: Vec<_> = state
                .targets
                .iter()
                .filter(|t| t.active && !t.is_virtual && t.width > 0 && t.height > 0)
                .collect();
            let target = physical
                .iter()
                .find(|t| t.left == 0 && t.top == 0)
                .or_else(|| physical.first())?;
            Some((target.width, target.height))
        })
    }

    /// Applies the controlled computer's own screen resolution to one virtual
    /// monitor. `true` means the request is settled: applied, already matching,
    /// or impossible; `false` means that monitor's modes are not known yet.
    pub(super) fn follow_host_resolution(&mut self, viewing: &Viewing, display: u8) -> bool {
        let Some((width, height)) = self.host_primary_size(viewing.local_id) else {
            self.backend.notify(
                false,
                "被控端没有报告物理显示屏，无法把虚拟屏调整为被控端分辨率。",
            );
            return true;
        };
        let state = self.backend.read(|m| {
            m.desktop_states
                .get(&(viewing.local_id, display))
                .cloned()
                .or_else(|| {
                    m.desktop_state
                        .as_ref()
                        .filter(|(id, s)| *id == viewing.local_id && s.display == display)
                        .map(|(_, s)| s.clone())
                })
        });
        let Some(state) = state else {
            // Selecting the monitor makes the agent report its supported modes.
            // Ask once: the report arrives with the next desktop state.
            if viewing.wanted_display != display {
                self.select_remote_display(viewing, display);
            }
            return false;
        };
        if mode_for_resolution(&state.supported, width, height, state.current.refresh_hz).is_none()
            && self.remote_target_is_virtual(viewing.local_id, display)
        {
            // The driver was installed with a fixed resolution list. Offer the
            // controlled computer's own size to it, then apply it once the
            // adapter has restarted and the list is refreshed.
            self.backend.send(Command::ConfigureHostDisplay {
                local_id: viewing.local_id,
                request: tsremote_protocol::message::HostDisplayConfigure {
                    action: tsremote_protocol::message::HostDisplayAction::EnsureVirtualMode {
                        width: width.min(u32::from(u16::MAX)) as u16,
                        height: height.min(u32::from(u16::MAX)) as u16,
                    },
                },
            });
            self.backend.notify(
                true,
                format!("正在为被控端虚拟屏添加 {width}×{height} 分辨率，显示设备会短暂重启…"),
            );
            return false;
        }
        let Some(mode) = matching_mode(&state.supported, (width, height), state.current.refresh_hz)
        else {
            self.backend.notify(
                false,
                "被控端虚拟屏没有报告可用的分辨率；请刷新显示屏列表后重试。",
            );
            return true;
        };
        if mode == state.current {
            return true;
        }
        self.backend.send(Command::ConfigureDesktop {
            local_id: viewing.local_id,
            display,
            mode: Some(mode),
            restore_mode: false,
            prevent_sleep: state.prevent_sleep,
        });
        self.backend.notify(
            true,
            if (mode.width, mode.height) == (width, height) {
                format!("虚拟屏已跟随被控端分辨率 {}×{}。", width, height)
            } else {
                format!(
                    "虚拟屏驱动没有 {}×{}，已使用最接近的 {}×{}。",
                    width, height, mode.width, mode.height
                )
            },
        );
        true
    }

    /// Runs one pending follow request. A monitor that has not appeared yet or
    /// whose modes are still unknown keeps the request alive until it expires.
    pub(super) fn maintain_virtual_follow(
        &mut self,
        viewing: &Viewing,
        targets: &[HostDisplayTarget],
    ) {
        let Some(follow) = self.virtual_follow.take() else {
            return;
        };
        if follow.local_id != viewing.local_id {
            return;
        }
        let virtuals: Vec<u8> = targets
            .iter()
            .filter(|t| t.active && t.is_virtual)
            .filter_map(|t| t.index)
            .collect();
        let mut keep = true;
        if follow.started.elapsed() > Duration::from_secs(45) {
            if follow.display.is_none() && virtuals.len() <= follow.before {
                // The driver was changed but Windows never enumerated it.
                self.backend.notify(
                    false,
                    "驱动已修改，但 Windows 没有枚举到新的虚拟屏。请在被控端设备管理器查看虚拟显示设备，或重启被控端后刷新列表。",
                );
            }
            keep = false;
        } else {
            let wanted = match follow.display {
                Some(display) => virtuals.contains(&display).then_some(display),
                None => {
                    if virtuals.len() > follow.before {
                        virtuals.iter().max().copied()
                    } else {
                        None
                    }
                }
            };
            if let Some(display) = wanted
                && self.follow_host_resolution(viewing, display)
            {
                keep = false;
            }
        }
        if keep {
            self.virtual_follow = Some(follow);
        }
    }

    /// Asks for the next virtual monitor to take the controlled resolution.
    pub(super) fn request_virtual_follow(&mut self, local_id: u64, before: usize) {
        self.virtual_follow = Some(VirtualFollow {
            local_id,
            started: Instant::now(),
            before,
            display: None,
        });
    }

    /// Whether one remote monitor is a virtual display of the pinned driver.
    fn remote_target_is_virtual(&self, local_id: u64, display: u8) -> bool {
        self.backend.read(|m| {
            m.host_display_state
                .as_ref()
                .filter(|(id, _)| *id == local_id)
                .and_then(|(_, state)| {
                    state
                        .targets
                        .iter()
                        .find(|target| target.index == Some(display))
                        .map(|target| target.is_virtual)
                })
                .unwrap_or(false)
        })
    }

    fn active_display(&self, viewing: &Viewing) -> u8 {
        if viewing.wanted_display == VideoRequest::ALL_DISPLAYS || self.borrowed_view {
            self.selected_display.unwrap_or(0)
        } else {
            viewing.wanted_display
        }
    }

    pub(super) fn sync_local_display(&mut self, ctx: &egui::Context, viewing: &Viewing) {
        let display = self.active_display(viewing);
        // Only the monitors explicitly set to follow change; other monitors of
        // the same device keep their own resolution.
        if !self
            .follow_local_display
            .get(&(viewing.local_id, display))
            .copied()
            .unwrap_or(false)
        {
            return;
        }
        ctx.request_repaint_after(Duration::from_millis(250));
        let Some(target) = local_pixels(ctx) else {
            return;
        };
        let candidate = self
            .follow_candidate
            .get_or_insert((target, Instant::now()));
        if candidate.0 != target {
            *candidate = (target, Instant::now());
        }
        // Wait for a stable current_monitor while dragging across display edges.
        if candidate.1.elapsed() < Duration::from_millis(600) {
            return;
        }
        let state = self.backend.read(|m| {
            m.desktop_states
                .get(&(viewing.local_id, display))
                .cloned()
                .or_else(|| {
                    m.desktop_state
                        .as_ref()
                        .filter(|(id, s)| *id == viewing.local_id && s.display == display)
                        .map(|(_, s)| s.clone())
                })
        });
        let Some(state) = state else {
            return;
        };
        let key = (viewing.local_id, display, target.0, target.1);
        if (state.current.width, state.current.height) == target {
            // The monitor already has this computer's size.
            if self.follow_attempt == Some(key) {
                self.follow_attempt = None;
            }
            if self.virtual_mode_requested == Some(key) {
                self.virtual_mode_requested = None;
            }
            return;
        }
        if self.follow_attempt == Some(key) {
            return;
        }
        if let Some(mode) = mode_for_resolution(
            &state.supported,
            target.0,
            target.1,
            state.current.refresh_hz,
        ) {
            self.follow_attempt = Some(key);
            self.virtual_mode_requested = None;
            self.backend.send(Command::ConfigureDesktop {
                local_id: viewing.local_id,
                display: state.display,
                mode: Some(mode),
                restore_mode: false,
                prevent_sleep: state.prevent_sleep,
            });
            return;
        }
        if self.remote_target_is_virtual(viewing.local_id, display) {
            if self.virtual_mode_requested == Some(key) {
                return;
            }
            self.virtual_mode_requested = Some(key);
            // The driver only offers the resolutions it was installed with.
            // Ask the controlled computer to add this exact one, then apply it
            // on a later frame once the refreshed list arrives.
            self.backend.send(Command::ConfigureHostDisplay {
                local_id: viewing.local_id,
                request: tsremote_protocol::message::HostDisplayConfigure {
                    action: tsremote_protocol::message::HostDisplayAction::EnsureVirtualMode {
                        width: target.0.min(u32::from(u16::MAX)) as u16,
                        height: target.1.min(u32::from(u16::MAX)) as u16,
                    },
                },
            });
            self.backend.notify(
                true,
                format!(
                    "正在为被控端虚拟屏添加 {}×{} 分辨率，显示设备会短暂重启…",
                    target.0, target.1
                ),
            );
            return;
        }
        self.follow_attempt = Some(key);
        let Some(mode) = matching_mode(&state.supported, target, state.current.refresh_hz) else {
            return;
        };
        if mode != state.current {
            self.backend.send(Command::ConfigureDesktop {
                local_id: viewing.local_id,
                display: state.display,
                mode: Some(mode),
                restore_mode: false,
                prevent_sleep: state.prevent_sleep,
            });
        }
        self.backend.notify(
            false,
            format!(
                "被控显示器不支持 {}×{}，已选择最接近的 {}×{}；精确匹配需要显示器支持该分辨率。",
                target.0, target.1, mode.width, mode.height
            ),
        );
    }

    pub(super) fn desktop_controls(&mut self, ui: &mut egui::Ui, viewing: &Viewing) {
        let active_display = self.active_display(viewing);
        ui.strong("被控端显示设置");
        if viewing.displays.len() > 1 {
            ui.label("选择被控显示屏");
            for (index, display) in viewing.displays.iter().enumerate() {
                if ui
                    .radio(
                        active_display as usize == index,
                        format!(
                            "显示屏 {} · {}×{}{}",
                            index + 1,
                            display.width,
                            display.height,
                            if display.primary { " · 主屏" } else { "" }
                        ),
                    )
                    .clicked()
                {
                    self.select_remote_display(viewing, index as u8);
                }
            }
            ui.separator();
        }
        let state = self.backend.read(|m| {
            m.desktop_states
                .get(&(viewing.local_id, active_display))
                .cloned()
                .or_else(|| {
                    m.desktop_state
                        .as_ref()
                        .filter(|(id, s)| *id == viewing.local_id && s.display == active_display)
                        .map(|(_, s)| s.clone())
                })
        });
        let Some(state) = state else {
            ui.small("等待被控端报告显示模式；请确认两端均为新版。");
            ui.separator();
            self.virtual_display_controls(ui, viewing);
            return;
        };
        ui.small(format!(
            "当前：{} × {} · {} Hz",
            state.current.width, state.current.height, state.current.refresh_hz
        ));
        let mode = desktop_mode_picker(ui, &state.supported, state.current);
        let following = self
            .follow_local_display
            .get(&(viewing.local_id, active_display))
            .copied()
            .unwrap_or(false);
        if mode.is_some() && following {
            self.follow_local_display
                .insert((viewing.local_id, active_display), false);
            self.follow_attempt = None;
            self.virtual_mode_requested = None;
            self.follow_candidate = None;
        }
        let mut follow = following;
        if ui
            .checkbox(&mut follow, "跟随本机（控制端）屏幕分辨率")
            .on_hover_text("只作用于当前这块被控显示屏；切换显示屏不会影响其它屏幕。")
            .changed()
        {
            self.follow_local_display
                .insert((viewing.local_id, active_display), follow);
            self.follow_attempt = None;
            self.virtual_mode_requested = None;
            self.follow_candidate = None;
        }
        ui.small("这里修改被控端实际屏幕；只列出该屏幕支持的模式。");
        ui.separator();
        let mut prevent_sleep = state.prevent_sleep;
        let sleep_changed = ui
            .checkbox(&mut prevent_sleep, "远控期间防止被控电脑休眠")
            .changed();
        let restore = ui
            .add_enabled(
                state.changed,
                egui::Button::new("跟随被控端 · 恢复原显示设置"),
            )
            .clicked();
        if restore {
            if following {
                self.follow_local_display
                    .insert((viewing.local_id, active_display), false);
            }
            self.follow_attempt = None;
            self.virtual_mode_requested = None;
        }
        if sleep_changed || restore || mode.is_some() {
            self.release_remote_input(viewing.local_id);
            self.backend.send(Command::ConfigureDesktop {
                local_id: viewing.local_id,
                display: state.display,
                mode: if restore { None } else { mode },
                restore_mode: restore,
                prevent_sleep,
            });
        }
        ui.small("视频帧率在“画质”中设置。");
        ui.separator();
        self.virtual_display_controls(ui, viewing);
    }

    fn virtual_display_controls(&mut self, ui: &mut egui::Ui, viewing: &Viewing) {
        let (state, installing, pending) = self.backend.read(|m| {
            (
                m.host_devices_state
                    .as_ref()
                    .filter(|(id, _)| *id == viewing.local_id)
                    .map(|(_, s)| s.clone()),
                m.virtual_display_installing == Some(viewing.local_id),
                m.host_display_pending
                    .as_ref()
                    .filter(|(id, _, _)| *id == viewing.local_id)
                    .map(|(_, _, label)| label.clone()),
            )
        });
        ui.strong("被控端虚拟显示屏");
        ui.small("“＋ 虚拟屏”与“删除此虚拟屏”由被控端后台执行，会短暂重启显示设备；安装驱动仍需下面的按钮。");
        if ui
            .add_enabled(!installing, egui::Button::new("在被控端安装 / 修复虚拟屏…"))
            .clicked()
        {
            self.backend.send(Command::InstallVirtualDisplay {
                local_id: viewing.local_id,
            });
        }
        if installing {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("被控端正在安装并创建设备，请稍候…");
            });
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        } else if let Some(label) = &pending {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(label);
            });
            ui.small("被控端会重启显示设备；结果会显示在通知中。");
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        }
        if ui.button("刷新被控端显示屏列表").clicked() {
            self.backend.send(Command::RefreshVideo {
                local_id: viewing.local_id,
            });
            self.backend.send(Command::ConfigureHostDevices {
                local_id: viewing.local_id,
                request: tsremote_protocol::message::HostDevicesConfigure {
                    mute_speakers: None,
                    virtual_display: None,
                    disable_virtual_display: false,
                },
            });
        }
        let only_virtual = self.backend.read(|m| {
            m.host_display_state
                .as_ref()
                .is_some_and(|(id, state)| *id == viewing.local_id && state.only_virtual)
        });
        let mut only_virtual_checked = only_virtual;
        if ui
            .checkbox(
                &mut only_virtual_checked,
                "仅使用虚拟屏（关闭物理屏，退出时恢复）",
            )
            .on_hover_text(
                "开启后将先保存物理屏拓扑再仅保留虚拟屏活动；关闭或退出远控时会先恢复物理屏。",
            )
            .changed()
        {
            self.host_display_command(
                viewing.local_id,
                tsremote_protocol::message::HostDisplayAction::OnlyVirtual {
                    enabled: only_virtual_checked,
                },
            );
        }
        let Some(state) = state else {
            ui.small("等待被控端报告虚拟屏状态；安装结果会显示在通知中。");
            return;
        };
        if let Some(mode) = state.virtual_display {
            ui.small(format!(
                "已检测到活动虚拟屏：{} × {} · {} Hz。可从上方显示屏列表选择。",
                mode.width, mode.height, mode.refresh_hz
            ));
        }
        if let Some(reason) = &state.virtual_display_reason {
            ui.small(reason);
        }
        ui.small("安装包已内置。若被控端后台未以管理员身份运行，请在被控端首页安装；驱动保留为 Windows 设备。");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A session whose second monitor is a virtual display at 1920x1080.
    fn following_model(display: u8) -> (crate::backend::Model, Viewing) {
        use tsremote_protocol::message::{DesktopState, DisplayDesc, HostDisplayState};
        let viewing = Viewing {
            local_id: 7,
            peer: "WIN11".into(),
            quality: Quality {
                max_width: 0,
                fps: 30,
                bitrate_kbps: 8000,
            },
            wanted_display: display,
            displays: vec![
                DisplayDesc {
                    width: 2160,
                    height: 1440,
                    primary: true,
                },
                DisplayDesc {
                    width: 1920,
                    height: 1080,
                    primary: false,
                },
            ],
            display,
            cursor: 0,
            restored_audio: None,
        };
        let mut model = crate::backend::Model::default();
        model.viewing = Some(viewing.clone());
        model.host_display_state = Some((
            7,
            HostDisplayState {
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
                        width: 2160,
                        height: 1440,
                    },
                    HostDisplayTarget {
                        device: r"\\.\DISPLAY9".into(),
                        name: "virtual".into(),
                        active: true,
                        is_virtual: true,
                        scale_percent: Some(100),
                        index: Some(1),
                        left: 2160,
                        top: 0,
                        width: 1920,
                        height: 1080,
                    },
                ],
                only_virtual: false,
                virtual_limit: 4,
            },
        ));
        model.desktop_states.insert(
            (7, display),
            DesktopState {
                display,
                current: DesktopMode {
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60,
                },
                supported: vec![DesktopMode {
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60,
                }],
                changed: false,
                prevent_sleep: true,
            },
        );
        (model, viewing)
    }

    fn follow_context() -> egui::Context {
        let ctx = egui::Context::default();
        let mut input = egui::RawInput::default();
        input
            .viewports
            .get_mut(&egui::ViewportId::ROOT)
            .unwrap()
            .monitor_size = Some(egui::vec2(2160.0, 1440.0));
        let mut output = ctx.run_ui(input, |_| {});
        output.textures_delta.clear();
        ctx
    }

    #[test]
    fn following_one_monitor_never_changes_another() {
        let (model, viewing) = following_model(1);
        let (backend, mut receive) = Backend::for_ui_test(model);
        let mut app = App::new(backend, None, None, Preferences::default());
        app.viewed = Some(7);
        app.tab = Tab::Screen;
        // Display 1 follows this window; display 0 must stay untouched.
        app.follow_local_display.insert((7, 1), true);
        app.follow_candidate = Some(((2160, 1440), Instant::now() - Duration::from_secs(2)));
        let other = Viewing {
            wanted_display: 0,
            display: 0,
            ..viewing.clone()
        };
        app.sync_local_display(&follow_context(), &other);
        assert_eq!(
            receive(),
            None,
            "a monitor that does not follow must not receive a mode change"
        );
    }

    #[test]
    fn a_virtual_monitor_without_the_size_asks_the_driver_to_add_it() {
        use tsremote_protocol::message::HostDisplayAction;
        let (model, viewing) = following_model(1);
        let (backend, mut receive) = Backend::for_ui_test(model);
        let mut app = App::new(backend, None, None, Preferences::default());
        app.viewed = Some(7);
        app.tab = Tab::Screen;
        app.follow_local_display.insert((7, 1), true);
        app.follow_candidate = Some(((2160, 1440), Instant::now() - Duration::from_secs(2)));
        app.sync_local_display(&follow_context(), &viewing);
        let mut requested = None;
        while let Some(command) = receive() {
            if let Command::ConfigureHostDisplay { local_id, request } = command {
                requested = Some((local_id, request.action));
            }
        }
        assert_eq!(
            requested,
            Some((
                7,
                HostDisplayAction::EnsureVirtualMode {
                    width: 2160,
                    height: 1440
                }
            )),
            "the driver is asked for the exact size instead of a wrong fallback"
        );
    }

    fn render_picker(
        ctx: &egui::Context,
        modes: &[DesktopMode],
        current: DesktopMode,
        events: Vec<egui::Event>,
    ) -> (egui::FullOutput, Option<DesktopMode>) {
        let mut selected = None;
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                focused: true,
                events,
                ..Default::default()
            },
            |ui| {
                selected = desktop_mode_picker(ui, modes, current);
            },
        );
        output.textures_delta.clear();
        (output, selected)
    }

    fn text_position(output: &egui::FullOutput, label: &str) -> Option<egui::Pos2> {
        fn find(shape: &egui::Shape, label: &str) -> Option<egui::Pos2> {
            match shape {
                egui::Shape::Text(text) if text.galley.job.text == label => {
                    Some(text.pos + text.galley.size() / 2.0)
                }
                egui::Shape::Vec(shapes) => shapes.iter().find_map(|shape| find(shape, label)),
                _ => None,
            }
        }
        output
            .shapes
            .iter()
            .find_map(|shape| find(&shape.shape, label))
    }

    fn text_center(output: &egui::FullOutput, label: &str) -> egui::Pos2 {
        text_position(output, label).unwrap_or_else(|| panic!("picker did not display {label}"))
    }

    fn click_picker(
        ctx: &egui::Context,
        modes: &[DesktopMode],
        current: DesktopMode,
        point: egui::Pos2,
    ) -> (egui::FullOutput, Option<DesktopMode>) {
        let _ = render_picker(ctx, modes, current, vec![egui::Event::PointerMoved(point)]);
        let mut changed = None;
        for pressed in [true, false] {
            let (_, selected) = render_picker(
                ctx,
                modes,
                current,
                vec![
                    egui::Event::PointerMoved(point),
                    egui::Event::PointerButton {
                        pos: point,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
            changed = selected.or(changed);
        }
        let (output, selected) = render_picker(ctx, modes, current, Vec::new());
        (output, selected.or(changed))
    }

    #[test]
    fn resolution_and_refresh_controls_can_be_opened_and_selected() {
        let modes = [
            DesktopMode {
                width: 1920,
                height: 1080,
                refresh_hz: 60,
            },
            DesktopMode {
                width: 1280,
                height: 720,
                refresh_hz: 60,
            },
            DesktopMode {
                width: 1280,
                height: 720,
                refresh_hz: 120,
            },
        ];
        let ctx = egui::Context::default();
        let (output, selected) = render_picker(&ctx, &modes, modes[0], Vec::new());
        assert_eq!(selected, None);
        let (output, _) = click_picker(&ctx, &modes, modes[0], text_center(&output, "1920 × 1080"));
        let (_, selected) =
            click_picker(&ctx, &modes, modes[0], text_center(&output, "1280 × 720"));
        assert_eq!(selected, Some(modes[1]));
        let (output, selected) = render_picker(&ctx, &modes, modes[1], Vec::new());
        assert_eq!(selected, None);
        let (output, _) = click_picker(&ctx, &modes, modes[1], text_center(&output, "60 Hz"));
        let (_, selected) = click_picker(&ctx, &modes, modes[1], text_center(&output, "120 Hz"));
        assert_eq!(selected, Some(modes[2]));
    }

    fn render_screen(
        ctx: &egui::Context,
        app: &mut App,
        viewing: &Viewing,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 800.0),
                )),
                focused: true,
                events,
                ..Default::default()
            },
            |ui| app.screen_tab(ui, viewing),
        );
        output.textures_delta.clear();
        output
    }

    fn click_screen(
        ctx: &egui::Context,
        app: &mut App,
        viewing: &Viewing,
        point: egui::Pos2,
    ) -> egui::FullOutput {
        let _ = render_screen(ctx, app, viewing, vec![egui::Event::PointerMoved(point)]);
        for pressed in [true, false] {
            let _ = render_screen(
                ctx,
                app,
                viewing,
                vec![
                    egui::Event::PointerMoved(point),
                    egui::Event::PointerButton {
                        pos: point,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        render_screen(ctx, app, viewing, Vec::new())
    }

    fn remote_view() -> Viewing {
        Viewing {
            local_id: 73,
            peer: "controlled-computer".into(),
            quality: Quality::PRESETS[Quality::DEFAULT_PRESET].1,
            wanted_display: 1,
            display: 1,
            cursor: 0,
            restored_audio: None,
            displays: vec![
                tsremote_protocol::message::DisplayDesc {
                    width: 2560,
                    height: 1440,
                    primary: true,
                },
                tsremote_protocol::message::DisplayDesc {
                    width: 1920,
                    height: 1080,
                    primary: false,
                },
            ],
        }
    }

    #[test]
    fn screen_control_center_routes_resolution_to_the_selected_remote_display() {
        let current = DesktopMode {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
        };
        let wanted = DesktopMode {
            width: 1280,
            height: 720,
            refresh_hz: 60,
        };
        let viewing = remote_view();
        let mut model = crate::backend::Model::default();
        model.connected = true;
        model.viewing = Some(viewing.clone());
        model.desktop_state = Some((
            viewing.local_id,
            tsremote_protocol::message::DesktopState {
                display: viewing.wanted_display,
                current,
                supported: vec![current, wanted],
                changed: false,
                prevent_sleep: true,
            },
        ));
        let (backend, mut receive_command) = Backend::for_ui_test(model);
        let mut app = App::new(backend, None, None, Preferences::default());
        let ctx = egui::Context::default();
        let _ = render_screen(&ctx, &mut app, &viewing, Vec::new());
        let output = render_screen(&ctx, &mut app, &viewing, Vec::new());
        let output = click_screen(&ctx, &mut app, &viewing, text_center(&output, "控制中心 ▾"));
        assert!(app.control_center_open);
        assert_eq!(app.screen_menu, ScreenMenu::Display);
        assert!(text_position(&output, "被控端分辨率").is_some());
        assert!(text_position(&output, "被控端刷新率").is_some());
        let output = click_screen(
            &ctx,
            &mut app,
            &viewing,
            text_center(&output, "1920 × 1080"),
        );
        let _ = click_screen(&ctx, &mut app, &viewing, text_center(&output, "1280 × 720"));
        assert_eq!(
            receive_command(),
            Some(Command::ConfigureDesktop {
                local_id: 73,
                display: 1,
                mode: Some(wanted),
                restore_mode: false,
                prevent_sleep: true,
            })
        );
        assert_eq!(receive_command(), None);
        assert!(
            app.control_center_open,
            "selecting a mode must leave the center open"
        );
    }

    #[test]
    fn screen_control_center_never_uses_another_devices_or_displays_modes() {
        let current = DesktopMode {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
        };
        let viewing = remote_view();
        for (reported_id, reported_display) in [(74, 1), (73, 0)] {
            let mut model = crate::backend::Model::default();
            model.connected = true;
            model.viewing = Some(viewing.clone());
            model.desktop_state = Some((
                reported_id,
                tsremote_protocol::message::DesktopState {
                    display: reported_display,
                    current,
                    supported: vec![current],
                    changed: false,
                    prevent_sleep: true,
                },
            ));
            let (backend, mut receive_command) = Backend::for_ui_test(model);
            let mut app = App::new(backend, None, None, Preferences::default());
            app.control_center_open = true;
            app.screen_menu = ScreenMenu::Display;
            let ctx = egui::Context::default();
            let _ = render_screen(&ctx, &mut app, &viewing, Vec::new());
            let output = render_screen(&ctx, &mut app, &viewing, Vec::new());
            assert!(text_position(&output, "被控端分辨率").is_none());
            assert!(text_position(&output, "被控端刷新率").is_none());
            assert_eq!(receive_command(), None);
        }
    }

    #[test]
    fn follows_new_monitor_exact_pixels_and_preserves_nearest_refresh() {
        let modes = [
            DesktopMode {
                width: 3840,
                height: 2400,
                refresh_hz: 60,
            },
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
        ];
        assert_eq!(matching_mode(&modes, (3840, 2400), 144), Some(modes[0]));
        assert_eq!(matching_mode(&modes, (1920, 1080), 120), Some(modes[2]));
        assert_eq!(matching_mode(&modes, (2880, 1800), 60), Some(modes[0]));
    }
}
