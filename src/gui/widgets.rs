//! 澄明原生工具风（Clear UI）五态自绘控件与布局容器。
//! 遵循 D:\codex\_specs\egui-clear-ui.md 第 4、5、6、9 节规范：
//! - 交互控件完整五态闭环（Default / Hover / Pressed / Disabled / Keyboard Focused）且禁拖选
//! - 非交互展示文本全部使用 selectable egui::Label
//! - 单行文字按实际 galley 外接框精确居中
//! - 容器内置 ui.vertical 保护，防止横向布局污染

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, CursorIcon, FontId, Id, Layout, Margin, Order,
    Pos2, Rect, Response, RichText, Sense, Shadow, Stroke, StrokeKind, Ui, UiBuilder, Vec2,
};

use super::theme::{
    DensityMetrics, Palette, RADIUS_CARD, RADIUS_CONTROL, RADIUS_ITEM, RADIUS_MODAL,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonVariant {
    Primary,
    Secondary,
    Ghost,
    Danger,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusKind {
    Info,
    Success,
    Warning,
    Danger,
}

impl StatusKind {
    pub fn prefix(self) -> &'static str {
        match self {
            Self::Info => "[信息]",
            Self::Success => "[成功]",
            Self::Warning => "[警告]",
            Self::Danger => "[错误]",
        }
    }

    pub fn colors(self, p: &Palette) -> (Color32, Color32, Color32) {
        match self {
            Self::Info => (p.status_info, p.status_info_bg, p.status_info_border),
            Self::Success => (
                p.status_success,
                p.status_success_bg,
                p.status_success_border,
            ),
            Self::Warning => (
                p.status_warning,
                p.status_warning_bg,
                p.status_warning_border,
            ),
            Self::Danger => (p.status_danger, p.status_danger_bg, p.status_danger_border),
        }
    }
}

pub fn ease_out_cubic(t: f32) -> f32 {
    let inv = 1.0 - t.clamp(0.0, 1.0);
    1.0 - inv * inv * inv
}

/// 五态语义按钮：严格 m.control_height，精确 galley 几何居中，禁拖选。
pub fn styled_button(
    ui: &mut Ui,
    label: &str,
    variant: ButtonVariant,
    p: &Palette,
    m: &DensityMetrics,
) -> Response {
    styled_button_min_width(ui, label, variant, 0.0, p, m)
}

pub fn styled_button_min_width(
    ui: &mut Ui,
    label: &str,
    variant: ButtonVariant,
    min_w: f32,
    p: &Palette,
    m: &DensityMetrics,
) -> Response {
    let enabled = ui.is_enabled();
    let font = FontId::proportional(m.body_size);
    let galley_measure = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font.clone(), p.text_primary);
    let pad_x = if m.control_height >= 34.0 { 16.0 } else { 12.0 };
    let desired = Vec2::new(
        (galley_measure.size().x + pad_x * 2.0).max(min_w),
        m.control_height,
    );
    let (rect, mut resp) = ui.allocate_exact_size(desired, Sense::click());
    if enabled && resp.hovered() {
        resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    }

    if ui.is_rect_visible(rect) {
        let hovered = enabled && resp.hovered();
        let pressed = enabled && resp.is_pointer_button_down_on();
        let focused = enabled && resp.has_focus();

        let (bg, border, fg) = if !enabled {
            (p.bg_disabled, Stroke::new(1.0, p.border_subtle), p.text_disabled)
        } else {
            match variant {
                ButtonVariant::Primary => {
                    let fill = if pressed {
                        p.accent_pressed
                    } else if hovered {
                        p.accent_hover
                    } else {
                        p.accent_primary
                    };
                    (fill, Stroke::NONE, p.text_on_accent)
                }
                ButtonVariant::Secondary => {
                    let (fill, bc) = if pressed {
                        (p.bg_pressed, p.border_strong)
                    } else if hovered {
                        (p.bg_hover, p.border_strong)
                    } else {
                        (p.bg_control, p.border_control)
                    };
                    (fill, Stroke::new(1.0, bc), p.text_primary)
                }
                ButtonVariant::Ghost => {
                    let (fill, bc) = if pressed {
                        (p.bg_pressed, Some(p.border_control))
                    } else if hovered {
                        (p.bg_hover, Some(p.border_subtle))
                    } else {
                        (Color32::TRANSPARENT, None)
                    };
                    let stroke = bc.map(|c| Stroke::new(1.0, c)).unwrap_or(Stroke::NONE);
                    (fill, stroke, p.text_primary)
                }
                ButtonVariant::Danger => {
                    let fill = if pressed || hovered {
                        p.status_danger_hover
                    } else {
                        p.status_danger_btn
                    };
                    (fill, Stroke::NONE, Color32::WHITE)
                }
            }
        };

        let painter = ui.painter();
        painter.rect(rect, RADIUS_CONTROL, bg, border, StrokeKind::Inside);
        if focused {
            painter.rect_stroke(
                rect.expand(1.5),
                CornerRadius::same(5),
                Stroke::new(2.0, p.focus_ring),
                StrokeKind::Outside,
            );
        }

        let galley = painter.layout_no_wrap(label.to_owned(), font, fg);
        let pos = Pos2::new(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        );
        painter.galley(pos, galley, fg);
    }

    resp
}

/// 左侧分栏导航项（含完整五态；窄栏居中简称 + 悬停完整提示）。
pub fn nav_item(
    ui: &mut Ui,
    full_label: &str,
    short_label: &str,
    compact: bool,
    selected: bool,
    p: &Palette,
    m: &DensityMetrics,
) -> Response {
    let enabled = ui.is_enabled();
    let width = ui.available_width().max(48.0);
    let desired = Vec2::new(width, m.nav_item_height);
    let (rect, mut resp) = ui.allocate_exact_size(desired, Sense::click());
    if enabled && resp.hovered() {
        resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    }
    if compact {
        resp = resp.on_hover_text(full_label);
    }

    if ui.is_rect_visible(rect) {
        let hovered = enabled && resp.hovered();
        let pressed = enabled && resp.is_pointer_button_down_on();
        let focused = enabled && resp.has_focus();

        let (bg, fg) = if !enabled {
            (Color32::TRANSPARENT, p.text_disabled)
        } else if selected {
            (p.bg_selected, p.text_primary)
        } else if pressed {
            (p.bg_pressed, p.text_primary)
        } else if hovered {
            (p.bg_hover, p.text_primary)
        } else {
            (Color32::TRANSPARENT, p.text_secondary)
        };

        let painter = ui.painter();
        if bg != Color32::TRANSPARENT {
            painter.rect_filled(rect, RADIUS_ITEM, bg);
        }
        if focused {
            painter.rect_stroke(
                rect.expand(1.0),
                RADIUS_ITEM,
                Stroke::new(2.0, p.focus_ring),
                StrokeKind::Outside,
            );
        }

        let display_text = if compact { short_label } else { full_label };
        let font = FontId::proportional(if compact { m.secondary_size } else { m.body_size });
        let galley = painter.layout_no_wrap(display_text.to_owned(), font, fg);
        let pos = if compact {
            Pos2::new(
                rect.center().x - galley.size().x * 0.5,
                rect.center().y - galley.size().y * 0.5,
            )
        } else {
            Pos2::new(rect.left() + 14.0, rect.center().y - galley.size().y * 0.5)
        };
        painter.galley(pos, galley, fg);
    }

    resp
}

/// 分段切换控件（五态闭环，单行精确居中，无溢出）。
pub fn segment_bar<T: Copy + PartialEq>(
    ui: &mut Ui,
    id_salt: &str,
    current: &mut T,
    options: &[(T, &str)],
    p: &Palette,
    m: &DensityMetrics,
) -> bool {
    let mut changed = false;
    let enabled = ui.is_enabled();
    let font = FontId::proportional(m.secondary_size);
    let item_pad_x = 12.0;
    let inner_pad = 3.0;
    let h = m.control_height;

    let widths: Vec<f32> = options
        .iter()
        .map(|(_, text)| {
            let g = ui
                .painter()
                .layout_no_wrap((*text).to_owned(), font.clone(), p.text_primary);
            (g.size().x + item_pad_x * 2.0).max(52.0)
        })
        .collect();
    let total_w = widths.iter().sum::<f32>() + inner_pad * 2.0;
    let (track_rect, _) = ui.allocate_exact_size(Vec2::new(total_w, h), Sense::hover());

    if ui.is_rect_visible(track_rect) {
        let track_bg = if enabled {
            p.bg_control_alt
        } else {
            p.bg_disabled
        };
        ui.painter().rect(
            track_rect,
            RADIUS_ITEM,
            track_bg,
            Stroke::new(1.0, p.border_subtle),
            StrokeKind::Inside,
        );
    }

    let mut x = track_rect.left() + inner_pad;
    let item_h = (h - inner_pad * 2.0).max(20.0);
    for (idx, ((val, label), w)) in options.iter().zip(widths.iter()).enumerate() {
        let item_rect = Rect::from_min_size(
            Pos2::new(x, track_rect.top() + inner_pad),
            Vec2::new(*w, item_h),
        );
        x += *w;

        let resp = ui.interact(
            item_rect,
            Id::new(id_salt).with(idx),
            if enabled {
                Sense::click()
            } else {
                Sense::hover()
            },
        );
        let resp = if enabled && resp.hovered() {
            resp.on_hover_cursor(CursorIcon::PointingHand)
        } else {
            resp
        };
        if enabled && resp.clicked() && *current != *val {
            *current = *val;
            changed = true;
        }

        if ui.is_rect_visible(item_rect) {
            let active = *current == *val;
            let hovered = enabled && resp.hovered();
            let pressed = enabled && resp.is_pointer_button_down_on();
            let focused = enabled && resp.has_focus();

            let (fill, stroke, fg) = if !enabled {
                (Color32::TRANSPARENT, Stroke::NONE, p.text_disabled)
            } else if active {
                (
                    p.bg_surface,
                    Stroke::new(1.0, p.border_control),
                    p.text_primary,
                )
            } else if pressed {
                (
                    p.bg_pressed,
                    Stroke::new(1.0, p.border_strong),
                    p.text_primary,
                )
            } else if hovered {
                (p.bg_hover, Stroke::NONE, p.text_primary)
            } else {
                (Color32::TRANSPARENT, Stroke::NONE, p.text_secondary)
            };

            let painter = ui.painter();
            if fill != Color32::TRANSPARENT || stroke != Stroke::NONE {
                painter.rect(item_rect, RADIUS_CONTROL, fill, stroke, StrokeKind::Inside);
            }
            if focused {
                painter.rect_stroke(
                    item_rect.expand(1.0),
                    RADIUS_CONTROL,
                    Stroke::new(2.0, p.focus_ring),
                    StrokeKind::Outside,
                );
            }
            let galley = painter.layout_no_wrap((*label).to_owned(), font.clone(), fg);
            let pos = Pos2::new(
                item_rect.center().x - galley.size().x * 0.5,
                item_rect.center().y - galley.size().y * 0.5,
            );
            painter.galley(pos, galley, fg);
        }
    }

    changed
}

/// 五态拨动开关（100ms 平滑位移，尊重减少动画设置）。
pub fn toggle_switch(
    ui: &mut Ui,
    id_salt: &str,
    on: &mut bool,
    reduced_motion: bool,
    p: &Palette,
) -> bool {
    let enabled = ui.is_enabled();
    let desired = Vec2::new(42.0, 22.0);
    let (rect, mut resp) = ui.allocate_exact_size(desired, Sense::click());
    if enabled && resp.hovered() {
        resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    }
    let mut changed = false;
    if enabled && resp.clicked() {
        *on = !*on;
        changed = true;
    }

    let anim_t = if reduced_motion {
        if *on { 1.0 } else { 0.0 }
    } else {
        ui.ctx()
            .animate_bool_with_time(Id::new(id_salt), *on, 0.10)
    };

    if ui.is_rect_visible(rect) {
        let hovered = enabled && resp.hovered();
        let pressed = enabled && resp.is_pointer_button_down_on();
        let focused = enabled && resp.has_focus();

        let (track_bg, track_stroke, knob_color) = if !enabled {
            (p.bg_disabled, Stroke::new(1.0, p.border_subtle), p.text_disabled)
        } else if *on {
            let fill = if pressed {
                p.accent_pressed
            } else if hovered {
                p.accent_hover
            } else {
                p.accent_primary
            };
            (fill, Stroke::NONE, p.text_on_accent)
        } else {
            let fill = if pressed {
                p.bg_pressed
            } else if hovered {
                p.bg_hover
            } else {
                p.bg_control_alt
            };
            (fill, Stroke::new(1.0, p.border_strong), p.text_secondary)
        };

        let painter = ui.painter();
        let r = CornerRadius::same((rect.height() * 0.5).round() as u8);
        painter.rect(rect, r, track_bg, track_stroke, StrokeKind::Inside);
        if focused {
            painter.rect_stroke(
                rect.expand(1.5),
                r,
                Stroke::new(2.0, p.focus_ring),
                StrokeKind::Outside,
            );
        }

        let base_radius = rect.height() * 0.5 - 3.5;
        let radius = if pressed {
            base_radius + 0.5
        } else {
            base_radius
        };
        let cx = egui::lerp(
            (rect.left() + rect.height() * 0.5)..=(rect.right() - rect.height() * 0.5),
            anim_t,
        );
        painter.circle_filled(Pos2::new(cx, rect.center().y), radius, knob_color);
    }

    changed
}

/// 澄明表面卡片（1px border_subtle + 8pt 圆角 + 零阴影 + 内置纵向保护）。
pub fn surface_card<R>(
    ui: &mut Ui,
    p: &Palette,
    m: &DensityMetrics,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> R {
    egui::Frame::new()
        .fill(p.bg_surface)
        .stroke(Stroke::new(1.0, p.border_subtle))
        .corner_radius(RADIUS_CARD)
        .shadow(Shadow::NONE)
        .inner_margin(Margin::same(m.card_pad))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.vertical(add_contents).inner
        })
        .inner
}

/// 非交互语义状态徽章（可选中复制，精确居中）。
pub fn status_badge(ui: &mut Ui, kind: StatusKind, text: &str, p: &Palette, m: &DensityMetrics) {
    let (fg, bg, border) = kind.colors(p);
    let full = format!("{} {}", kind.prefix(), text);
    egui::Frame::new()
        .fill(bg)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(RADIUS_CONTROL)
        .inner_margin(Margin::symmetric(8, 3))
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(RichText::new(full).size(m.caption_size).color(fg))
                    .selectable(true),
            );
        });
}

/// 语义反馈横幅（统一附带中文前缀，内置纵向保护，文本可选中复制）。
pub fn status_banner(ui: &mut Ui, kind: StatusKind, text: &str, p: &Palette, m: &DensityMetrics) {
    let (fg, bg, border) = kind.colors(p);
    egui::Frame::new()
        .fill(bg)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(RADIUS_ITEM)
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.vertical(|ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("{} {}", kind.prefix(), text))
                            .size(m.secondary_size)
                            .color(fg),
                    )
                    .selectable(true)
                    .wrap(),
                );
            });
        });
}

/// 响应式设置表单行（宽屏左右排布、窄窗自动上下堆叠，严禁控件侵入左侧说明）。
pub fn responsive_setting_row(
    ui: &mut Ui,
    title: &str,
    desc: &str,
    control_reserve: f32,
    p: &Palette,
    m: &DensityMetrics,
    add_control: impl FnOnce(&mut Ui),
) {
    let avail = ui.available_width();
    if avail < control_reserve + 240.0 {
        ui.vertical(|ui| {
            ui.add(
                egui::Label::new(RichText::new(title).size(m.body_size).color(p.text_primary))
                    .selectable(true)
                    .wrap(),
            );
            if !desc.is_empty() {
                ui.add(
                    egui::Label::new(
                        RichText::new(desc)
                            .size(m.caption_size)
                            .color(p.text_secondary),
                    )
                    .selectable(true)
                    .wrap(),
                );
            }
            ui.add_space(6.0);
            ui.horizontal_wrapped(add_control);
        });
    } else {
        let left_w = (avail - control_reserve - 16.0).max(160.0);
        ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(
                Vec2::new(left_w, 0.0),
                Layout::top_down(Align::LEFT),
                |ui| {
                    ui.set_min_width(left_w);
                    ui.set_max_width(left_w);
                    ui.add(
                        egui::Label::new(
                            RichText::new(title).size(m.body_size).color(p.text_primary),
                        )
                        .selectable(true)
                        .wrap(),
                    );
                    if !desc.is_empty() {
                        ui.add(
                            egui::Label::new(
                                RichText::new(desc)
                                    .size(m.caption_size)
                                    .color(p.text_secondary),
                            )
                            .selectable(true)
                            .wrap(),
                        );
                    }
                },
            );
            ui.add_space(16.0);
            ui.allocate_ui_with_layout(
                Vec2::new(control_reserve, 0.0),
                Layout::right_to_left(Align::Center),
                |ui| {
                    add_control(ui);
                },
            );
        });
    }
}

/// 全站统一居中模态弹窗：支持 0.88->1.0 缩放 + 淡入 160ms、Esc、遮罩点击与右上角「关闭」。
pub fn centered_modal(
    ctx: &egui::Context,
    id_salt: &str,
    title: &str,
    target_size: Vec2,
    open: &mut bool,
    open_progress: f32,
    p: &Palette,
    m: &DensityMetrics,
    body: impl FnOnce(&mut Ui),
) {
    if !*open {
        return;
    }
    if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
        *open = false;
        return;
    }

    let screen = ctx.content_rect();
    let eased = ease_out_cubic(open_progress);
    let scale = egui::lerp(0.88..=1.0, eased);
    let max_w = (screen.width() - 48.0).max(320.0);
    let max_h = (screen.height() - 48.0).max(240.0);
    let modal_size = Vec2::new(
        (target_size.x.min(max_w) * scale).round(),
        (target_size.y.min(max_h) * scale).round(),
    );

    // 半透明遮罩
    let backdrop_alpha = (if p.dark { 150.0 } else { 96.0 } * eased).round() as u8;
    egui::Area::new(Id::new(id_salt).with("backdrop"))
        .order(Order::Middle)
        .fixed_pos(screen.min)
        .show(ctx, |ui| {
            let resp = ui.allocate_response(screen.size(), Sense::click());
            ui.painter().rect_filled(
                screen,
                CornerRadius::ZERO,
                Color32::from_black_alpha(backdrop_alpha),
            );
            if resp.clicked() {
                *open = false;
            }
        });

    let mut close_clicked = false;
    egui::Area::new(Id::new(id_salt).with("dialog"))
        .order(Order::Foreground)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            ui.multiply_opacity(eased.clamp(0.05, 1.0));
            egui::Frame::new()
                .fill(p.bg_surface)
                .stroke(Stroke::new(1.0, p.border_control))
                .corner_radius(RADIUS_MODAL)
                .shadow(Shadow::NONE)
                .inner_margin(Margin::same(m.card_pad))
                .show(ui, |ui| {
                    ui.set_min_size(modal_size);
                    ui.set_max_size(modal_size);
                    ui.vertical(|ui| {
                        // 标题栏：标题相对弹窗宽度水平居中，右侧固定关闭按钮
                        let header_h = m.control_height;
                        let (header_rect, _) = ui.allocate_exact_size(
                            Vec2::new(ui.available_width(), header_h),
                            Sense::hover(),
                        );
                        let close_w = 64.0;
                        let title_rect = Rect::from_min_max(
                            Pos2::new(header_rect.left() + close_w, header_rect.top()),
                            Pos2::new(header_rect.right() - close_w, header_rect.bottom()),
                        );
                        let mut title_ui = ui.new_child(
                            UiBuilder::new()
                                .max_rect(title_rect)
                                .layout(Layout::centered_and_justified(egui::Direction::LeftToRight)),
                        );
                        title_ui.add(
                            egui::Label::new(
                                RichText::new(title)
                                    .size(m.h2_size)
                                    .strong()
                                    .color(p.text_primary),
                            )
                            .selectable(true),
                        );

                        let close_rect = Rect::from_min_size(
                            Pos2::new(header_rect.right() - close_w, header_rect.top()),
                            Vec2::new(close_w, header_h),
                        );
                        let mut close_ui = ui.new_child(
                            UiBuilder::new()
                                .max_rect(close_rect)
                                .layout(Layout::right_to_left(Align::Center)),
                        );
                        if styled_button_min_width(
                            &mut close_ui,
                            "关闭",
                            ButtonVariant::Ghost,
                            56.0,
                            p,
                            m,
                        )
                        .clicked()
                        {
                            close_clicked = true;
                        }

                        ui.add_space(8.0);
                        let sep_rect = ui.allocate_space(Vec2::new(ui.available_width(), 1.0)).1;
                        ui.painter()
                            .rect_filled(sep_rect, CornerRadius::ZERO, p.border_subtle);
                        ui.add_space(12.0);

                        egui::ScrollArea::vertical()
                            .id_salt(format!("{id_salt}_scroll"))
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                body(ui);
                            });
                    });
                });
        });

    if close_clicked {
        *open = false;
    }
}
