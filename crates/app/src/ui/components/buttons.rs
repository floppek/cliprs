//! Shared buttons and icon actions.

use egui::{Color32, CursorIcon, Pos2, Rect, Response, Sense, Stroke, StrokeKind, Ui, Vec2};

use crate::ui::components::icons::{paint_icon, Icon};
use crate::ui::theme::{
    font_medium, font_mono, ACCENT, ACCENT_ACTIVE, ACCENT_BORDER, ACCENT_HOVER, ACCENT_SOFT,
    BG_CONTROL, BG_CONTROL_ACTIVE, BG_CONTROL_HOVER, BORDER_FOCUS, BORDER_HOVER, BORDER_SUBTLE,
    CORNER_CONTROL, CORNER_SM, DESTRUCTIVE, DESTRUCTIVE_BORDER, DESTRUCTIVE_HOVER,
    DESTRUCTIVE_SOFT, TEXT_PRIMARY, TEXT_SECONDARY,
};

const BUTTON_HEIGHT: f32 = 32.0;
const ICON_SIZE_BTN: f32 = 14.5;
const ICON_BTN_SIZE: f32 = 30.0;

#[derive(Clone, Copy)]
enum ButtonVariant {
    Primary,
    Secondary,
    Ghost,
    Destructive,
}

pub fn primary_button(ui: &mut Ui, icon: Option<Icon>, label: &str) -> Response {
    render_button(ui, ButtonVariant::Primary, icon, label, None)
}

/// Filled primary CTA button with a trailing translucent monospace hotkey keycap (e.g. `F8`).
pub fn primary_button_with_hotkey(
    ui: &mut Ui,
    icon: Option<Icon>,
    label: &str,
    hotkey: &str,
) -> Response {
    let hk = (!hotkey.trim().is_empty()).then_some(hotkey.trim());
    render_button(ui, ButtonVariant::Primary, icon, label, hk)
}

pub fn secondary_button(ui: &mut Ui, icon: Option<Icon>, label: &str) -> Response {
    render_button(ui, ButtonVariant::Secondary, icon, label, None)
}

/// Borderless quiet ghost button that reveals its hover surface on pointer hover.
pub fn ghost_button(ui: &mut Ui, icon: Option<Icon>, label: &str) -> Response {
    render_button(ui, ButtonVariant::Ghost, icon, label, None)
}

/// High-emphasis destructive confirmation button (`#EF4444` -> `#DC2626` on hover).
pub fn destructive_button(ui: &mut Ui, icon: Option<Icon>, label: &str) -> Response {
    render_button(ui, ButtonVariant::Destructive, icon, label, None)
}

/// Crisp `30×30` square icon-only button with hover surface, active state, optional danger hover,
/// and verb-first hover tooltip.
pub fn icon_button(
    ui: &mut Ui,
    icon: Icon,
    tooltip: &str,
    active: bool,
    danger_hover: bool,
) -> Response {
    let enabled = ui.is_enabled();
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, mut response) = ui.allocate_exact_size(Vec2::splat(ICON_BTN_SIZE), sense);
    if enabled && response.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }

    if ui.is_rect_visible(rect) {
        let hover_t = ui
            .ctx()
            .animate_bool_responsive(response.id.with("hover"), enabled && response.hovered());
        let pressed = enabled && response.is_pointer_button_down_on();

        let (bg, border, fg) = if !enabled {
            (Color32::TRANSPARENT, Color32::TRANSPARENT, TEXT_SECONDARY)
        } else if active {
            let fill = if pressed {
                ACCENT_SOFT.lerp_to_gamma(ACCENT, 0.22)
            } else {
                ACCENT_SOFT.lerp_to_gamma(ACCENT, hover_t * 0.12)
            };
            (fill, ACCENT_BORDER, ACCENT_HOVER)
        } else if danger_hover {
            let fill = if pressed {
                DESTRUCTIVE_SOFT.lerp_to_gamma(DESTRUCTIVE, 0.25)
            } else {
                Color32::TRANSPARENT.lerp_to_gamma(DESTRUCTIVE_SOFT, hover_t)
            };
            let stroke = Color32::TRANSPARENT.lerp_to_gamma(DESTRUCTIVE_BORDER, hover_t);
            let icon_col = TEXT_SECONDARY.lerp_to_gamma(DESTRUCTIVE, hover_t);
            (fill, stroke, icon_col)
        } else {
            let fill = if pressed {
                BG_CONTROL_ACTIVE
            } else {
                Color32::TRANSPARENT.lerp_to_gamma(BG_CONTROL_HOVER, hover_t)
            };
            let stroke = Color32::TRANSPARENT.lerp_to_gamma(BORDER_SUBTLE, hover_t);
            let icon_col = TEXT_SECONDARY.lerp_to_gamma(TEXT_PRIMARY, hover_t);
            (fill, stroke, icon_col)
        };

        let painter = ui.painter();
        painter.rect(
            rect,
            CORNER_CONTROL,
            bg,
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );
        if response.has_focus() {
            painter.rect_stroke(
                rect,
                CORNER_CONTROL,
                Stroke::new(1.5, BORDER_FOCUS),
                StrokeKind::Inside,
            );
        }

        let icon_rect = Rect::from_center_size(rect.center(), Vec2::splat(15.5));
        paint_icon(painter, icon_rect, icon, fg, 1.6);
    }

    if !tooltip.is_empty() {
        response = response.on_hover_text(tooltip);
    }
    response
}

fn render_button(
    ui: &mut Ui,
    variant: ButtonVariant,
    icon: Option<Icon>,
    label: &str,
    hotkey: Option<&str>,
) -> Response {
    let enabled = ui.is_enabled();
    let font = font_medium(12.5);
    let label_galley_measure =
        ui.painter()
            .layout_no_wrap(label.to_owned(), font.clone(), TEXT_PRIMARY);

    let justify = ui.layout().horizontal_justify();
    let avail_w = ui.available_width();
    let compact_justified_hk = justify && hotkey.is_some();

    let hk_font = font_mono(if compact_justified_hk { 10.0 } else { 10.5 });
    let hk_galley_measure = hotkey.map(|hk| {
        ui.painter()
            .layout_no_wrap(hk.to_owned(), hk_font.clone(), Color32::WHITE)
    });

    // Optical padding: shave 2px off leading edge when an icon leads (`better-ui`).
    let pad_left = if compact_justified_hk {
        8.0
    } else if icon.is_some() {
        10.0
    } else {
        13.0
    };
    let icon_gap = if icon.is_some() && !label.is_empty() {
        if compact_justified_hk {
            5.0
        } else {
            6.0
        }
    } else {
        0.0
    };
    let icon_w = if icon.is_some() { ICON_SIZE_BTN } else { 0.0 };
    let content_w = icon_w + icon_gap + label_galley_measure.size().x;
    let cap_pad_x = if compact_justified_hk { 6.0 } else { 10.0 };
    let hk_gap = if compact_justified_hk { 6.0 } else { 8.0 };
    let hk_w = hk_galley_measure
        .as_ref()
        .map_or(0.0, |g| hk_gap + g.size().x + cap_pad_x);

    // If justified inside a narrow container and an oversized custom hotkey
    // would overflow, gracefully drop the inline keycap rather than clipping the card border.
    let hk_pad_right = if compact_justified_hk { 6.0 } else { 8.0 };
    let show_hotkey =
        hotkey.is_some() && (!justify || (pad_left + content_w + hk_w + hk_pad_right) <= avail_w);
    let effective_hotkey = show_hotkey.then_some(hotkey).flatten();
    let pad_right = if effective_hotkey.is_some() {
        hk_pad_right
    } else {
        13.0
    };
    let intrinsic_w = pad_left
        + content_w
        + if effective_hotkey.is_some() {
            hk_w
        } else {
            0.0
        }
        + pad_right;
    let total_w = if justify {
        avail_w.max(intrinsic_w)
    } else {
        intrinsic_w
    };

    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(Vec2::new(total_w, BUTTON_HEIGHT), sense);
    if enabled && response.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }

    if ui.is_rect_visible(rect) {
        let hover_t = ui
            .ctx()
            .animate_bool_responsive(response.id.with("hover"), enabled && response.hovered());
        let pressed = enabled && response.is_pointer_button_down_on();

        let (bg, border, fg) = resolve_button_colors(variant, enabled, hover_t, pressed);

        let painter = ui.painter();
        painter.rect(
            rect,
            CORNER_CONTROL,
            bg,
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );
        if response.has_focus() {
            painter.rect_stroke(
                rect,
                CORNER_CONTROL,
                Stroke::new(1.5, BORDER_FOCUS),
                StrokeKind::Inside,
            );
        }

        let mut x = if justify && effective_hotkey.is_none() {
            rect.center().x - content_w * 0.5
        } else {
            rect.left() + pad_left
        };

        if let Some(ic) = icon {
            let icon_rect = Rect::from_center_size(
                Pos2::new(x + ICON_SIZE_BTN * 0.5, rect.center().y),
                Vec2::splat(ICON_SIZE_BTN),
            );
            paint_icon(painter, icon_rect, ic, fg, 1.6);
            x += ICON_SIZE_BTN + icon_gap;
        }

        if !label.is_empty() {
            let galley = painter.layout_no_wrap(label.to_owned(), font, fg);
            let h = galley.size().y;
            let w = galley.size().x;
            painter.galley(Pos2::new(x, rect.center().y - h * 0.5), galley, fg);
            x += w;
        }

        if let Some(hk) = effective_hotkey {
            let hk_fg = fg;
            let hk_bg = Color32::from_black_alpha(24);
            let hk_galley = painter.layout_no_wrap(hk.to_owned(), hk_font, hk_fg);
            let cap_size = Vec2::new(hk_galley.size().x + cap_pad_x, 19.0);
            let cap_cx = if justify {
                rect.right() - pad_right - cap_size.x * 0.5
            } else {
                x + hk_gap + cap_size.x * 0.5
            };
            let cap_rect = Rect::from_center_size(Pos2::new(cap_cx, rect.center().y), cap_size);
            painter.rect_filled(cap_rect, CORNER_SM, hk_bg);
            painter.galley(cap_rect.center() - hk_galley.size() * 0.5, hk_galley, hk_fg);
        }
    }

    response
}

fn resolve_button_colors(
    variant: ButtonVariant,
    enabled: bool,
    hover_t: f32,
    pressed: bool,
) -> (Color32, Color32, Color32) {
    if !enabled {
        // `egui` already applies `disabled_alpha` (~0.5) inside `add_enabled_ui(false, ...)`,
        // so avoid double-dimming foreground text and button fills.
        return match variant {
            ButtonVariant::Primary => (
                ACCENT.gamma_multiply(0.72),
                Color32::TRANSPARENT,
                crate::ui::theme::BG_CANVAS,
            ),
            ButtonVariant::Destructive => (
                DESTRUCTIVE.gamma_multiply(0.72),
                Color32::TRANSPARENT,
                Color32::WHITE.gamma_multiply(0.90),
            ),
            ButtonVariant::Secondary => (BG_CONTROL, BORDER_SUBTLE, TEXT_SECONDARY),
            ButtonVariant::Ghost => (Color32::TRANSPARENT, Color32::TRANSPARENT, TEXT_SECONDARY),
        };
    }

    match variant {
        ButtonVariant::Primary => {
            let fill = if pressed {
                ACCENT_ACTIVE
            } else {
                ACCENT.lerp_to_gamma(ACCENT_HOVER, hover_t)
            };
            let top_edge = Color32::from_rgba_unmultiplied_const(255, 255, 255, 24);
            (fill, top_edge, crate::ui::theme::BG_CANVAS)
        }
        ButtonVariant::Secondary => {
            let fill = if pressed {
                BG_CONTROL_ACTIVE
            } else {
                BG_CONTROL.lerp_to_gamma(BG_CONTROL_HOVER, hover_t)
            };
            let border = BORDER_SUBTLE.lerp_to_gamma(BORDER_HOVER, hover_t);
            let fg = TEXT_PRIMARY.lerp_to_gamma(Color32::WHITE, hover_t);
            (fill, border, fg)
        }
        ButtonVariant::Ghost => {
            let fill = if pressed {
                BG_CONTROL_ACTIVE
            } else {
                Color32::TRANSPARENT.lerp_to_gamma(BG_CONTROL_HOVER, hover_t)
            };
            let border = Color32::TRANSPARENT.lerp_to_gamma(BORDER_SUBTLE, hover_t);
            let fg = TEXT_SECONDARY.lerp_to_gamma(TEXT_PRIMARY, hover_t);
            (fill, border, fg)
        }
        ButtonVariant::Destructive => {
            let fill = if pressed {
                DESTRUCTIVE_HOVER
            } else {
                DESTRUCTIVE.lerp_to_gamma(DESTRUCTIVE_HOVER, hover_t)
            };
            let edge = Color32::from_rgba_unmultiplied_const(255, 255, 255, 20);
            (fill, edge, Color32::WHITE)
        }
    }
}
