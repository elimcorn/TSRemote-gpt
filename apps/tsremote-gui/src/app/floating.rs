//! Independent control button and explicitly opened control center.
use super::control_center::{Icon, elapsed_text, menu_row};
use super::*;

const BALL: f32 = 48.0;
const SAMPLE_GRID: usize = 16;

#[derive(Clone)]
pub(super) struct PictureSamples {
    grid: [[u8; 3]; SAMPLE_GRID * SAMPLE_GRID],
}

impl PictureSamples {
    pub(super) fn from_image(image: &egui::ColorImage) -> Option<Self> {
        let [w, h] = image.size;
        if w == 0 || h == 0 || image.pixels.is_empty() {
            return None;
        }
        let mut grid = [[0u8; 3]; SAMPLE_GRID * SAMPLE_GRID];
        for gy in 0..SAMPLE_GRID {
            let py = ((gy * 2 + 1) * h / (SAMPLE_GRID * 2)).min(h - 1);
            for gx in 0..SAMPLE_GRID {
                let px = ((gx * 2 + 1) * w / (SAMPLE_GRID * 2)).min(w - 1);
                let pixel = image.pixels[py * w + px];
                grid[gy * SAMPLE_GRID + gx] = [pixel.r(), pixel.g(), pixel.b()];
            }
        }
        Some(Self { grid })
    }

    pub(super) fn sample_under(
        &self,
        ball: egui::Rect,
        layout: Option<(egui::Rect, egui::Rect)>,
    ) -> [u8; 3] {
        let Some((visible, uv)) = layout else {
            return [24, 34, 48];
        };
        let overlap = ball.intersect(visible);
        if overlap.width() <= 0.0
            || overlap.height() <= 0.0
            || visible.width() <= 0.0
            || visible.height() <= 0.0
        {
            return [24, 34, 48];
        }
        let map_x = |x: f32| {
            let t = ((x - visible.left()) / visible.width()).clamp(0.0, 1.0);
            (uv.left() + t * uv.width()).clamp(0.0, 0.999)
        };
        let map_y = |y: f32| {
            let t = ((y - visible.top()) / visible.height()).clamp(0.0, 1.0);
            (uv.top() + t * uv.height()).clamp(0.0, 0.999)
        };
        let x0 = ((map_x(overlap.left()) * SAMPLE_GRID as f32).floor() as usize)
            .min(SAMPLE_GRID - 1);
        let x1 = ((map_x(overlap.right()) * SAMPLE_GRID as f32).floor() as usize)
            .min(SAMPLE_GRID - 1);
        let y0 = ((map_y(overlap.top()) * SAMPLE_GRID as f32).floor() as usize)
            .min(SAMPLE_GRID - 1);
        let y1 = ((map_y(overlap.bottom()) * SAMPLE_GRID as f32).floor() as usize)
            .min(SAMPLE_GRID - 1);
        let (mut sr, mut sg, mut sb, mut count) = (0u32, 0u32, 0u32, 0u32);
        for gy in y0..=y1 {
            for gx in x0..=x1 {
                let [r, g, b] = self.grid[gy * SAMPLE_GRID + gx];
                sr += u32::from(r);
                sg += u32::from(g);
                sb += u32::from(b);
                count += 1;
            }
        }
        if count == 0 {
            return [24, 34, 48];
        }
        [(sr / count) as u8, (sg / count) as u8, (sb / count) as u8]
    }
}

pub(super) fn complementary_rgb(bg: [u8; 3]) -> [u8; 3] {
    let comp = [255 - bg[0], 255 - bg[1], 255 - bg[2]];
    let diff = u16::from(comp[0].abs_diff(bg[0]))
        + u16::from(comp[1].abs_diff(bg[1]))
        + u16::from(comp[2].abs_diff(bg[2]));
    if diff < 120 {
        // Near mid-gray, RGB inversion has low contrast; pick a crisp neutral opposite.
        let luma = (u16::from(bg[0]) * 299 + u16::from(bg[1]) * 587 + u16::from(bg[2]) * 114)
            / 1000;
        if luma < 128 {
            [236, 240, 246]
        } else {
            [28, 34, 44]
        }
    } else {
        comp
    }
}

fn ball_bounds(screen: egui::Rect, position: egui::Pos2, reveal: bool) -> egui::Rect {
    let mut p = position;
    p.y = p.y.clamp(
        screen.top() - BALL * 2.0 / 3.0,
        (screen.bottom() - BALL / 3.0).max(screen.top()),
    );
    p.x = p.x.clamp(
        screen.left() - BALL * 2.0 / 3.0,
        (screen.right() - BALL / 3.0).max(screen.left()),
    );
    if reveal {
        p.x =
            p.x.clamp(screen.left(), (screen.right() - BALL).max(screen.left()));
        p.y =
            p.y.clamp(screen.top(), (screen.bottom() - BALL).max(screen.top()));
    }
    egui::Rect::from_min_size(p, egui::vec2(BALL, BALL))
}

impl App {
    pub(super) fn floating_controls(
        &mut self,
        ctx: &egui::Context,
        screen: egui::Rect,
        viewing: &Viewing,
    ) -> egui::Rect {
        let compact = self.fullscreen;
        let mut occupied;
        if compact {
            let stored = self
                .ball_position
                .unwrap_or(egui::pos2(screen.right() - BALL / 3.0, screen.top() + 80.0));
            let small = ball_bounds(screen, stored, false);
            let hover_zone = small.union(ball_bounds(screen, stored, true)).expand(5.0);
            let hovered = ctx.input(|i| {
                i.pointer
                    .hover_pos()
                    .is_some_and(|p| hover_zone.contains(p))
            });
            let reveal = hovered || self.control_center_open;
            let rect = ball_bounds(screen, stored, reveal);
            let opacity = if reveal {
                0.96
            } else {
                self.preferences.overlay_opacity.clamp(0.08, 1.0)
            };
            let area = egui::Area::new(egui::Id::unique((
                "remote-floating-button",
                viewing.local_id,
                ctx.viewport_id(),
            )))
            .fixed_pos(rect.min)
            .order(egui::Order::Foreground)
            .constrain(false)
            .show(ctx, |ui| {
                let (rect, response) =
                    ui.allocate_exact_size(egui::vec2(BALL, BALL), egui::Sense::click_and_drag());
                ui.set_opacity(opacity);
                let [r, g, b] = if self.preferences.overlay_color[..3] == [0, 0, 0] {
                    let bg = self
                        .picture_samples
                        .as_ref()
                        .map_or([24, 34, 48], |samples| {
                            samples.sample_under(rect, self.last_picture_layout)
                        });
                    complementary_rgb(bg)
                } else {
                    let [r, g, b, _] = self.preferences.overlay_color;
                    [r, g, b]
                };
                let ball_color = Color32::from_rgb(r, g, b);
                let glyph_color =
                    if (u16::from(r) * 299 + u16::from(g) * 587 + u16::from(b) * 114) / 1000 < 128
                    {
                        Color32::WHITE
                    } else {
                        Color32::from_rgb(24, 34, 48)
                    };
                let ring_color = Color32::from_rgba_unmultiplied(
                    glyph_color.r(),
                    glyph_color.g(),
                    glyph_color.b(),
                    120,
                );
                ui.painter().circle_filled(rect.center(), 22.0, ball_color);
                ui.painter()
                    .circle_stroke(rect.center(), 22.0, egui::Stroke::new(1.5, ring_color));
                ui.painter().text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "☰",
                    egui::FontId::proportional(24.0),
                    glyph_color,
                );
                response.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::Role::Button, true, "控制中心悬浮按钮")
                });
                if response.dragged() {
                    let p = rect.min + ctx.input(|i| i.pointer.delta());
                    self.ball_position = Some(ball_bounds(screen, p, false).min);
                }
                if response.drag_stopped() {
                    let mut p = self.ball_position.unwrap_or(stored);
                    if p.x < screen.left() + 20.0 {
                        p.x = screen.left() - BALL * 2.0 / 3.0;
                    }
                    if p.x > screen.right() - BALL - 20.0 {
                        p.x = screen.right() - BALL / 3.0;
                    }
                    if p.y < screen.top() + 20.0 {
                        p.y = screen.top() - BALL * 2.0 / 3.0;
                    }
                    if p.y > screen.bottom() - BALL - 20.0 {
                        p.y = screen.bottom() - BALL / 3.0;
                    }
                    self.ball_position = Some(ball_bounds(screen, p, false).min);
                }
                if response.clicked() {
                    self.control_center_open = !self.control_center_open;
                    if self.control_center_open && self.screen_menu == ScreenMenu::None {
                        self.screen_menu = ScreenMenu::Display;
                    }
                }
            });
            occupied = area.response.rect.intersect(screen);
        } else {
            let session = self.backend.read(|m| {
                m.sessions
                    .iter()
                    .find(|s| s.session.local_id == viewing.local_id)
                    .map(|s| s.session.clone())
            });
            let seconds = session
                .as_ref()
                .map(|s| {
                    tsremote_core::timeutil::unix_now_secs()
                        .saturating_sub(s.connected_at_unix.unwrap_or(s.created_at_unix))
                })
                .unwrap_or(0);
            let area = egui::Area::new(egui::Id::unique((
                "remote-window-toolbar",
                viewing.local_id,
                ctx.viewport_id(),
            )))
            .fixed_pos(screen.left_top())
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(Color32::from_rgb(250, 252, 255))
                    .inner_margin(egui::Margin::symmetric(8, 4))
                    .show(ui, |ui| {
                        ui.set_width((screen.width() - 16.0).max(200.0));
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.horizontal(|ui| {
                            // Monitor tabs share this row with the controls, so
                            // the picture has exactly one line of chrome.
                            let tabs_width = (ui.available_width() - 360.0).max(120.0);
                            ui.allocate_ui_with_layout(
                                egui::vec2(tabs_width, 28.0),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    // Fill the reserved width so many monitors
                                    // scroll inside this row instead of pushing
                                    // the connection controls off the toolbar.
                                    egui::ScrollArea::horizontal()
                                        .id_salt("monitor-tabs")
                                        .auto_shrink([false, false])
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| self.display_tabs(ui, viewing));
                                        });
                                },
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .add_sized([96.0, 26.0], egui::Button::new("控制中心 ▾"))
                                        .clicked()
                                    {
                                        self.control_center_open = !self.control_center_open;
                                        if self.control_center_open
                                            && self.screen_menu == ScreenMenu::None
                                        {
                                            self.screen_menu = ScreenMenu::Display;
                                        }
                                    }
                                    ui.label(
                                        RichText::new(elapsed_text(seconds))
                                            .monospace()
                                            .color(Color32::GRAY),
                                    );
                                    ui.label(
                                        RichText::new("● 已连接")
                                            .color(Color32::from_rgb(28, 143, 94)),
                                    );
                                    if !self.borrowed_view
                                        && ui
                                            .small_button("✕")
                                            .on_hover_text("退出远控并断开连接")
                                            .clicked()
                                    {
                                        self.exit_remote(ctx, viewing.local_id);
                                    }
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&viewing.peer)
                                                .strong()
                                                .color(Color32::from_rgb(35, 45, 60)),
                                        )
                                        .truncate(),
                                    );
                                },
                            );
                        });
                    });
            });
            occupied = area.response.rect;
        }
        if self.control_center_open {
            // Reserve the detail pane from the first frame. Hovering a menu
            // item only changes its content and never shifts the center.
            if self.screen_menu == ScreenMenu::None {
                self.screen_menu = ScreenMenu::Display;
            }
            let detail = true;
            let width = 620.0;
            let at = egui::pos2(
                (screen.right() - width - 12.0).max(screen.left() + 6.0),
                screen.top() + if compact { 64.0 } else { 58.0 },
            );
            let area = egui::Area::new(egui::Id::unique((
                "remote-control-center-panel",
                viewing.local_id,
                ctx.viewport_id(),
            )))
            .fixed_pos(at)
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style())
                    .fill(Color32::from_rgb(250, 252, 255))
                    .inner_margin(10)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.strong("控制中心");
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.small_button("关闭 ×").clicked() {
                                        self.control_center_open = false;
                                    }
                                },
                            );
                        });
                        ui.separator();
                        ui.horizontal_top(|ui| {
                            if detail {
                                ui.vertical(|ui| {
                                    ui.set_width(330.0);
                                    egui::ScrollArea::vertical()
                                        .id_salt("control-detail")
                                        .max_height((screen.height() - 125.0).max(180.0))
                                        .show(ui, |ui| {
                                            ui.set_width(320.0);
                                            match self.screen_menu {
                                                ScreenMenu::Display => {
                                                    self.desktop_controls(ui, viewing)
                                                }
                                                ScreenMenu::Picture => {
                                                    self.quality_menu(ui, viewing)
                                                }
                                                ScreenMenu::CustomQuality => {
                                                    if ui.button("‹ 返回画质").clicked() {
                                                        self.screen_menu = ScreenMenu::Picture;
                                                    }
                                                    ui.strong("自定义画质");
                                                    self.source_controls(ui, Some(viewing));
                                                }
                                                ScreenMenu::Window => self.window_menu(ui),
                                                ScreenMenu::Sound => self.sound_menu(ui, viewing),
                                                ScreenMenu::Security => {
                                                    self.security_menu(ui, viewing)
                                                }
                                                ScreenMenu::Peripherals => {
                                                    self.peripherals_menu(ui, viewing)
                                                }
                                                ScreenMenu::Tools => self.tools_menu(ui, viewing),
                                                ScreenMenu::More => self.more_menu(ui),
                                                ScreenMenu::None => {}
                                            }
                                        });
                                });
                                ui.separator();
                            }
                            ui.vertical(|ui| {
                                ui.set_width(240.0);
                                for (menu, icon, label) in [
                                    (ScreenMenu::Display, Icon::Display, "显示屏"),
                                    (ScreenMenu::Picture, Icon::Picture, "画质"),
                                    (ScreenMenu::Window, Icon::Window, "窗口"),
                                    (ScreenMenu::Sound, Icon::Sound, "声音"),
                                    (ScreenMenu::Security, Icon::Security, "安全"),
                                    (ScreenMenu::Peripherals, Icon::Peripherals, "外设"),
                                    (ScreenMenu::Tools, Icon::Tools, "工具"),
                                    (ScreenMenu::More, Icon::More, "更多"),
                                ] {
                                    let response = menu_row(
                                        ui,
                                        icon,
                                        label,
                                        self.screen_menu == menu,
                                        true,
                                        false,
                                    );
                                    if response.hovered() || response.clicked() {
                                        self.screen_menu = menu;
                                    }
                                }
                                ui.separator();
                                if menu_row(
                                    ui,
                                    Icon::Fullscreen,
                                    if self.fullscreen {
                                        "退出全屏"
                                    } else {
                                        "全屏"
                                    },
                                    false,
                                    false,
                                    false,
                                )
                                .clicked()
                                {
                                    self.release_remote_input(viewing.local_id);
                                    self.set_fullscreen(ctx, !self.fullscreen);
                                    self.control_center_open = false;
                                }
                                if menu_row(ui, Icon::Exit, "退出远控", false, false, true)
                                    .clicked()
                                {
                                    self.exit_remote(ctx, viewing.local_id);
                                }
                            });
                        });
                    });
            });
            // The panel is an ordinary persistent Area. Nested combo boxes can
            // close themselves without accidentally closing the entire center.
            let outside = ctx.input(|i| {
                i.pointer.any_pressed()
                    && i.pointer
                        .interact_pos()
                        .is_some_and(|p| !area.response.rect.contains(p) && !occupied.contains(p))
            });
            if outside && !egui::Popup::is_any_open(ctx) {
                self.control_center_open = false;
            }
            occupied = occupied.union(area.response.rect);
        }
        if self.show_shortcut_config {
            self.shortcut_dialog(ctx, viewing);
        }
        occupied
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn docked_button_exposes_one_third_and_reveals_on_hover() {
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1920.0, 1080.0));
        for x in [-32.0, 1904.0] {
            let rect = ball_bounds(screen, egui::pos2(x, 100.0), false);
            assert_eq!(rect.intersect(screen).width(), 16.0);
            assert!(screen.contains_rect(ball_bounds(screen, rect.min, true)));
        }
    }

    #[test]
    fn complementary_ball_inverts_colors_and_avoids_mid_gray_blend() {
        assert_eq!(complementary_rgb([0, 0, 0]), [255, 255, 255]);
        assert_eq!(complementary_rgb([255, 255, 255]), [0, 0, 0]);
        assert_eq!(complementary_rgb([30, 120, 230]), [225, 135, 25]);
        assert_eq!(complementary_rgb([128, 128, 128]), [28, 34, 44]);
        assert_eq!(complementary_rgb([120, 120, 120]), [236, 240, 246]);

        let image = egui::ColorImage::filled([32, 32], Color32::from_rgb(10, 40, 200));
        let samples = PictureSamples::from_image(&image).unwrap();
        let visible = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
        let sampled = samples.sample_under(
            egui::Rect::from_min_size(egui::pos2(100.0, 100.0), egui::vec2(48.0, 48.0)),
            Some((visible, uv)),
        );
        assert_eq!(sampled, [10, 40, 200]);
        assert_eq!(complementary_rgb(sampled), [245, 215, 55]);
    }
}
