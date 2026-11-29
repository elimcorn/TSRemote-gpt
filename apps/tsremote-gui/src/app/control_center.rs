//! Click-operated remote toolbar and its cascading control center.

use super::*;

const INK: Color32 = Color32::from_rgb(35, 45, 60);
const MUTED: Color32 = Color32::from_rgb(108, 120, 138);
const BLUE: Color32 = Color32::from_rgb(43, 105, 224);

#[derive(Clone, Copy)]
pub(super) enum Icon {
    Display,
    Picture,
    Window,
    Sound,
    Security,
    Peripherals,
    Tools,
    More,
    Fullscreen,
    Exit,
}

pub(super) fn paint_icon(painter: &egui::Painter, center: egui::Pos2, icon: Icon, color: Color32) {
    let stroke = egui::Stroke::new(1.5, color);
    let at = |x, y| center + egui::vec2(x, y);
    let line = |a, b| {
        painter.line_segment([a, b], stroke);
    };
    match icon {
        Icon::Display | Icon::Picture | Icon::Window => {
            painter.rect_stroke(
                egui::Rect::from_center_size(center, egui::vec2(17.0, 13.0)),
                2.0,
                stroke,
                egui::StrokeKind::Inside,
            );
            match icon {
                Icon::Display => {
                    line(at(0.0, 7.0), at(0.0, 10.0));
                    line(at(-4.0, 10.0), at(4.0, 10.0));
                }
                Icon::Picture => {
                    line(at(-6.0, 4.0), at(-1.0, -1.0));
                    line(at(-1.0, -1.0), at(3.0, 3.0));
                    line(at(3.0, 3.0), at(7.0, -2.0));
                    painter.circle_filled(at(-4.0, -3.0), 1.5, color);
                }
                _ => {
                    line(at(-5.0, -3.0), at(0.0, -3.0));
                    line(at(-5.0, -3.0), at(-5.0, 1.0));
                    line(at(5.0, 3.0), at(0.0, 3.0));
                    line(at(5.0, 3.0), at(5.0, -1.0));
                }
            }
        }
        Icon::Sound => {
            line(at(-8.0, -3.0), at(-4.0, -3.0));
            line(at(-8.0, -3.0), at(-8.0, 3.0));
            line(at(-8.0, 3.0), at(-4.0, 3.0));
            line(at(-4.0, -3.0), at(1.0, -7.0));
            line(at(1.0, -7.0), at(1.0, 7.0));
            line(at(1.0, 7.0), at(-4.0, 3.0));
            line(at(5.0, -4.0), at(7.0, 0.0));
            line(at(7.0, 0.0), at(5.0, 4.0));
        }
        Icon::Security => {
            let points = [
                at(0.0, -9.0),
                at(8.0, -5.0),
                at(6.0, 4.0),
                at(0.0, 9.0),
                at(-6.0, 4.0),
                at(-8.0, -5.0),
                at(0.0, -9.0),
            ];
            painter.add(egui::Shape::line(points.to_vec(), stroke));
            line(at(-3.0, 0.0), at(-1.0, 3.0));
            line(at(-1.0, 3.0), at(4.0, -3.0));
        }
        Icon::Peripherals => {
            line(at(0.0, 8.0), at(0.0, -8.0));
            line(at(0.0, -8.0), at(-3.0, -5.0));
            line(at(0.0, -8.0), at(3.0, -5.0));
            line(at(0.0, 3.0), at(-6.0, -1.0));
            line(at(-6.0, -1.0), at(-6.0, -5.0));
            line(at(0.0, 0.0), at(6.0, -3.0));
            painter.circle_stroke(at(0.0, 8.0), 2.0, stroke);
            painter.circle_stroke(at(-6.0, -7.0), 2.0, stroke);
        }
        Icon::Tools | Icon::More => {
            for x in [-5.0, 5.0] {
                for y in [-5.0, 5.0] {
                    painter.rect_stroke(
                        egui::Rect::from_center_size(at(x, y), egui::vec2(6.0, 6.0)),
                        1.5,
                        stroke,
                        egui::StrokeKind::Inside,
                    );
                }
            }
        }
        Icon::Fullscreen => {
            for (x, y) in [(-1.0, -1.0), (-1.0, 1.0), (1.0, -1.0), (1.0, 1.0)] {
                line(at(x * 3.0, y * 8.0), at(x * 8.0, y * 8.0));
                line(at(x * 8.0, y * 8.0), at(x * 8.0, y * 3.0));
            }
        }
        Icon::Exit => {
            line(at(-2.0, -8.0), at(-8.0, -8.0));
            line(at(-8.0, -8.0), at(-8.0, 8.0));
            line(at(-8.0, 8.0), at(-2.0, 8.0));
            line(at(-2.0, 0.0), at(9.0, 0.0));
            line(at(9.0, 0.0), at(5.0, -4.0));
            line(at(9.0, 0.0), at(5.0, 4.0));
        }
    }
}

pub(super) fn menu_row(
    ui: &mut egui::Ui,
    icon: Icon,
    text: &str,
    selected: bool,
    submenu: bool,
    danger: bool,
) -> egui::Response {
    let height = ((ui.ctx().content_rect().height() - 100.0) / 12.0).clamp(25.0, 37.0);
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), height),
        egui::Sense::click(),
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), text));
    if response.hovered() || selected {
        ui.painter()
            .rect_filled(rect, 6.0, Color32::from_rgb(236, 241, 249));
    }
    let color = if danger {
        Color32::from_rgb(191, 64, 60)
    } else if selected {
        BLUE
    } else {
        INK
    };
    paint_icon(
        ui.painter(),
        egui::pos2(rect.left() + 21.0, rect.center().y),
        icon,
        color,
    );
    ui.painter().text(
        egui::pos2(rect.left() + 46.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        text,
        egui::FontId::proportional(15.0),
        color,
    );
    if submenu {
        let center = egui::pos2(rect.right() - 16.0, rect.center().y);
        ui.painter().line_segment(
            [
                center + egui::vec2(-2.0, -4.0),
                center + egui::vec2(2.0, 0.0),
            ],
            egui::Stroke::new(1.4, MUTED),
        );
        ui.painter().line_segment(
            [
                center + egui::vec2(2.0, 0.0),
                center + egui::vec2(-2.0, 4.0),
            ],
            egui::Stroke::new(1.4, MUTED),
        );
    }
    response
}

pub(super) fn elapsed_text(seconds: u64) -> String {
    format!(
        "{:02}:{:02}:{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}

impl App {
    pub(super) fn set_small_window(&mut self, ctx: &egui::Context, enabled: bool) {
        if self.small_window == enabled {
            return;
        }
        if enabled {
            if !self.fullscreen {
                self.normal_window_size = Some(ctx.content_rect().size());
            }
            self.set_fullscreen(ctx, false);
            ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(egui::vec2(
                650.0, 520.0,
            )));
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(720.0, 520.0)));
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(egui::vec2(
                900.0, 600.0,
            )));
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(
                self.normal_window_size
                    .take()
                    .unwrap_or(egui::vec2(1200.0, 760.0)),
            ));
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(if enabled {
            egui::WindowLevel::AlwaysOnTop
        } else {
            egui::WindowLevel::Normal
        }));
        self.small_window = enabled;
    }

    pub(super) fn quality_menu(&mut self, ui: &mut egui::Ui, viewing: &Viewing) {
        ui.spacing_mut().interact_size.y = 24.0;
        ui.spacing_mut().button_padding.y = 2.0;
        ui.strong("画质");
        let before = self.quality();
        let mut quality = before;
        let mut selected = self.preferences.quality_preset;
        for (index, (label, preset)) in Quality::PRESETS.iter().enumerate() {
            let matches = selected == index
                && before.max_width == preset.max_width
                && before.bitrate_kbps == preset.bitrate_kbps;
            if ui.radio(matches, *label).clicked() {
                let fps = quality.fps;
                quality = *preset;
                quality.fps = fps;
                selected = index;
            }
        }
        if ui
            .radio(selected >= Quality::PRESETS.len(), "自定义…")
            .clicked()
        {
            self.quality_draft = Some(self.quality());
            self.screen_menu = ScreenMenu::CustomQuality;
        }
        ui.small("自动：当前按高清预设运行。");
        ui.separator();
        for fps in [144, 90, 60, 30] {
            ui.radio_value(&mut quality.fps, fps, format!("{fps} 帧"));
        }
        ui.small("实际帧率取决于屏幕刷新率、编码性能与网络。");
        ui.separator();
        ui.add_enabled(false, egui::RadioButton::new(false, "真彩"))
            .on_hover_text("当前 H.264 8 位 4:2:0 编码尚不支持 4:4:4 真彩。");
        let _ = ui.radio(true, "常规色彩");
        ui.add_enabled(false, egui::Checkbox::new(&mut false, "HDR"))
            .on_hover_text("当前采集和编码链路尚不支持 HDR。");
        if quality != before || selected != self.preferences.quality_preset {
            self.preferences.max_width = quality.max_width;
            self.preferences.bitrate_kbps = quality.bitrate_kbps;
            self.preferences.fps = quality.fps;
            self.preferences.quality_preset = selected;
            self.save_preferences();
            self.quality_draft = Some(self.quality());
            if quality != before {
                self.backend.send(Command::StartVideo {
                    local_id: viewing.local_id,
                    quality,
                });
            }
        }
    }

    pub(super) fn window_menu(&mut self, ui: &mut egui::Ui) {
        ui.strong("窗口");
        let before = self.preferences.scale_percent;
        ui.radio_value(&mut self.preferences.scale_percent, 0, "自适应");
        ui.radio_value(&mut self.preferences.scale_percent, 100, "实际大小 1:1");
        ui.separator();
        self.scale_controls(ui);
        if before != self.preferences.scale_percent {
            self.view_scale = scale_of(self.preferences.scale_percent);
            self.save_preferences();
        }
        ui.separator();
        if ui
            .selectable_label(self.small_window, "小窗模式 · 置顶")
            .clicked()
        {
            self.set_small_window(ui.ctx(), !self.small_window);
        }
        ui.add_enabled(false, egui::Button::new("小窗不透明度"))
            .on_hover_text("当前窗口渲染器暂不支持整窗透明度。");
    }

    pub(super) fn sound_menu(&mut self, ui: &mut egui::Ui, viewing: &Viewing) {
        ui.strong("声音");
        let host = self.backend.read(|m| {
            m.host_devices_state
                .as_ref()
                .filter(|(id, _)| *id == viewing.local_id)
                .map(|(_, s)| s.clone())
        });
        let mut muted = host.as_ref().is_some_and(|s| s.mute_active);
        if ui
            .add_enabled(
                host.is_some(),
                egui::Checkbox::new(&mut muted, "静音被控端扬声器"),
            )
            .changed()
        {
            self.backend.send(Command::ConfigureHostDevices {
                local_id: viewing.local_id,
                request: tsremote_protocol::message::HostDevicesConfigure {
                    mute_speakers: Some(muted),
                    virtual_display: None,
                    disable_virtual_display: false,
                },
            });
        }
        ui.small("结束远控后恢复被控端原来的静音状态。");
        ui.separator();
        if ui.checkbox(&mut self.sound, "播放被控端声音").changed() {
            self.backend.send(Command::SetAudio {
                local_id: viewing.local_id,
                enabled: self.sound,
            });
        }
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            paint_icon(
                ui.painter(),
                ui.cursor().min + egui::vec2(10.0, 12.0),
                Icon::Sound,
                MUTED,
            );
            ui.add_space(26.0);
            let volume = egui::Slider::new(&mut self.preferences.volume, 0.0..=1.0)
                .show_value(false)
                .handle_shape(egui::style::HandleShape::Circle);
            if ui.add(volume).changed() {
                self.backend.set_volume(self.preferences.volume);
                self.save_preferences();
            }
            ui.label(format!("{:.0}%", self.preferences.volume * 100.0));
        });
        ui.small("只调整本机播放音量。");
    }

    pub(super) fn security_menu(&mut self, ui: &mut egui::Ui, viewing: &Viewing) {
        ui.strong("安全");
        let state = self.backend.read(|m| {
            m.security_state
                .as_ref()
                .filter(|(id, _)| *id == viewing.local_id)
                .map(|(_, state)| *state)
        });
        let mut lock_on_end = state.is_some_and(|state| state.lock_on_end);
        if ui
            .add_enabled(
                state.is_some(),
                egui::Checkbox::new(&mut lock_on_end, "远程结束后，被控端自动锁屏"),
            )
            .changed()
        {
            self.backend.send(Command::ConfigureSecurity {
                local_id: viewing.local_id,
                lock_on_end,
            });
        }
        if state.is_none() {
            ui.small("等待被控端报告安全能力；两端需使用新版。");
        }
        ui.separator();
        ui.add_enabled(false, egui::Checkbox::new(&mut false, "被控端防窥模式"));
        ui.small("需要虚拟显示驱动；当前版本尚未接入。");
    }

    pub(super) fn peripherals_menu(&mut self, ui: &mut egui::Ui, viewing: &Viewing) {
        ui.strong("键盘");
        if ui
            .checkbox(
                &mut self.preferences.capture_system_shortcuts,
                "截获键盘输入并使用被控端输入法",
            )
            .changed()
        {
            self.release_remote_input(viewing.local_id);
            self.save_preferences();
        }
        ui.small(
            "开启后，所有物理按键（包括 Shift 与系统快捷键）均在被控端处理；关闭后由本机输入法处理。可通过「配置快捷键」配置例外的按键。",
        );
        if ui.button("配置快捷键…").clicked() {
            self.show_shortcut_config = true;
        }
        if self.keyboard.failed() {
            ui.colored_label(
                Color32::from_rgb(153, 101, 22),
                "系统快捷键捕获不可用，可在配置中点击发送。",
            );
        } else if self.keyboard.is_active() {
            ui.small("快捷键捕获已就绪，F8 释放键盘。");
        }
        ui.separator();
        ui.strong("鼠标");
        ui.menu_button("鼠标模式", |ui| {
            if ui
                .selectable_label(self.control, "直接控制 · 绝对坐标")
                .clicked()
            {
                self.control = true;
            }
            if ui.selectable_label(!self.control, "仅观看").clicked() {
                self.control = false;
                self.release_remote_input(viewing.local_id);
            }
            ui.add_enabled(false, egui::Button::new("相对鼠标 · 尚未接入"));
        });
        ui.separator();
        ui.strong("麦克风");
        self.microphone_controls(ui, viewing.local_id);
        ui.separator();
        if ui
            .checkbox(&mut self.preferences.clipboard_sync, "双向同步文本剪贴板")
            .changed()
        {
            self.clipboard = None;
            let _ = self.backend.take_remote_clipboard();
            self.save_preferences();
        }
        ui.small("仅当前获得焦点的控制窗口同步新复制的文本；图片和文件请用文件传输。");
    }

    pub(super) fn tools_menu(&mut self, ui: &mut egui::Ui, viewing: &Viewing) {
        ui.strong("工具");
        if ui.button("文件传输…").clicked() {
            self.backend
                .transfers()
                .pick(viewing.local_id, format!("发送文件到 {}", viewing.peer));
        }
        let mut watch_only = !self.control;
        if ui.checkbox(&mut watch_only, "启用观看模式").changed() {
            self.control = !watch_only;
            self.release_remote_input(viewing.local_id);
        }
        let fullscreen = self.fullscreen;
        if ui
            .add(egui::Button::selectable(
                fullscreen,
                if fullscreen {
                    "退出全屏（只保留悬浮球）"
                } else {
                    "全屏（只保留悬浮球）"
                },
            ))
            .clicked()
        {
            self.release_remote_input(viewing.local_id);
            self.set_fullscreen(ui.ctx(), !fullscreen);
            egui::Popup::close_all(ui.ctx());
        }
        ui.small("全屏隐藏标题栏、任务栏和工具栏，仅保留悬浮球；Ctrl+Alt+F 或 F8 退出。");
        ui.separator();
        if ui.button("刷新远程画面").clicked() {
            self.refresh_picture(viewing.local_id);
        }
        if ui.button("返回设备与会话").clicked() {
            self.release_remote_input(viewing.local_id);
            self.set_small_window(ui.ctx(), false);
            self.set_fullscreen(ui.ctx(), false);
            self.tab = Tab::Devices;
            self.control_center_open = false;
            egui::Popup::close_all(ui.ctx());
        }
        self.transfers_strip(ui);
    }

    pub(super) fn more_menu(&mut self, ui: &mut egui::Ui) {
        ui.strong("更多");
        ui.checkbox(&mut self.show_network, "显示网络状态");
        ui.small("全屏仅显示悬浮按钮；拖到屏幕边缘收起，移入恢复，点击打开控制中心。");
        ui.separator();
        ui.horizontal(|ui| {
            ui.label("悬浮球颜色");
            let [r, g, b, a] = self.preferences.overlay_color;
            let mut color = Color32::from_rgba_unmultiplied(r, g, b, a);
            if egui::color_picker::color_edit_button_srgba(
                ui,
                &mut color,
                egui::color_picker::Alpha::Opaque,
            )
            .changed()
            {
                self.preferences.overlay_color = [color.r(), color.g(), color.b(), 255];
                self.save_preferences();
            }
            if ui.small_button("自动互补").clicked() {
                self.preferences.overlay_color = [0, 0, 0, 255];
                self.save_preferences();
            }
        });
        ui.small("默认跟随背景互补色；点击色块可固定颜色。");
        if ui
            .add(
                egui::Slider::new(&mut self.preferences.overlay_opacity, 0.08..=1.0)
                    .text("悬浮球不透明度"),
            )
            .changed()
        {
            self.save_preferences();
        }
    }

    pub(super) fn shortcut_dialog(&mut self, ctx: &egui::Context, viewing: &Viewing) {
        let mut open = self.show_shortcut_config;
        egui::Window::new("配置快捷键")
            .open(&mut open)
            .default_width(370.0)
            .collapsible(false)
            .show(ctx, |ui| {
                ui.strong("以下快捷键保留在本机");
                let mut changed = false;
                for (vk, label) in [
                    (0x09, "Alt + Tab"),
                    (0x73, "Alt + F4"),
                    (0x1b, "Ctrl + Shift + Esc"),
                ] {
                    let mut local = self.preferences.local_shortcuts.contains(&vk);
                    if ui.checkbox(&mut local, label).changed() {
                        self.preferences.local_shortcuts.retain(|key| *key != vk);
                        if local {
                            self.preferences.local_shortcuts.push(vk);
                        }
                        changed = true;
                    }
                }
                if changed {
                    self.release_remote_input(viewing.local_id);
                    self.save_preferences();
                }
                ui.small("F8 始终用于释放键盘；Ctrl+Alt+Del 始终由本机处理。");
                ui.separator();
                ui.strong("立即发送到被控端");
                for (name, keys) in [
                    ("Windows + D", &[remote::VK_LWIN, 0x44][..]),
                    ("Alt + Tab", &[remote::VK_ALT_L, remote::VK_TAB][..]),
                    ("Alt + F4", &[remote::VK_ALT_L, remote::VK_F4][..]),
                    (
                        "任务管理器",
                        &[remote::VK_CONTROL_L, remote::VK_SHIFT_L, remote::VK_ESCAPE][..],
                    ),
                    ("Print Screen", &[remote::VK_SNAPSHOT][..]),
                ] {
                    if ui
                        .add_enabled(self.control, egui::Button::new(name))
                        .clicked()
                    {
                        self.send_input(viewing.local_id, remote::chord(keys));
                    }
                }
            });
        self.show_shortcut_config = open;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn connection_time_does_not_wrap_after_one_hour() {
        assert_eq!(elapsed_text(0), "00:00:00");
        assert_eq!(elapsed_text(3661), "01:01:01");
        assert_eq!(elapsed_text(360_000), "100:00:00");
    }
}
