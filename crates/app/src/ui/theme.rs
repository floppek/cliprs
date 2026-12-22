//! macOS-inspired neutral-dark design system, bundled typography, semantic color tokens,
//! spacing/radius constants, and tabular numeric formatters for `cliprs`.
//!
//! Built around Inter (Regular 400 / Medium 500 / SemiBold 600) and JetBrains Mono (400),
//! crisp translucent white hairlines, concentric corner radii, and zero stock `egui` chrome.

use std::sync::Arc;

use egui::style::{HandleShape, ScrollStyle, Selection, TextCursorStyle, WidgetVisuals, Widgets};
use egui::{
    Color32, Context, CornerRadius, CursorIcon, FontData, FontDefinitions, FontFamily, FontId, Id,
    Margin, RichText, Shadow, Stroke, TextStyle, Theme, ThemePreference, Vec2,
};

// ============================================================================
// Bundled Open-Source OFL Static Fonts
// ============================================================================

/// Inter v4.1 Regular (400) — primary UI body font.
pub const FONT_INTER_REGULAR: &[u8] = include_bytes!("../../assets/fonts/Inter-Regular.ttf");
/// Inter v4.1 Medium (500) — interactive controls, nav items, and badges.
pub const FONT_INTER_MEDIUM: &[u8] = include_bytes!("../../assets/fonts/Inter-Medium.ttf");
/// Inter v4.1 SemiBold (600) — headings, section titles, and primary emphasis.
pub const FONT_INTER_SEMIBOLD: &[u8] = include_bytes!("../../assets/fonts/Inter-SemiBold.ttf");
/// JetBrains Mono v2.304 Regular (400) — tabular timestamps, bitrates, RAM, hotkeys, dimensions.
pub const FONT_JETBRAINS_MONO: &[u8] =
    include_bytes!("../../assets/fonts/JetBrainsMono-Regular.ttf");
/// Lucide v1.93.0 icon font (ISC/MIT) — crisp vector iconography across all UI controls.
pub const FONT_LUCIDE_ICONS: &[u8] = include_bytes!("../../assets/fonts/lucide.ttf");

/// Custom `FontFamily::Name` identifier for Inter Medium (500).
pub const FONT_FAMILY_MEDIUM: &str = "medium";
/// Custom `FontFamily::Name` identifier for Inter SemiBold (600).
pub const FONT_FAMILY_SEMIBOLD: &str = "semibold";
/// Custom `FontFamily::Name` identifier for the bundled Lucide icon font.
pub const FONT_FAMILY_ICONS: &str = "icons";

const FONTS_INSTALLED_KEY: &str = "cliprs_fonts_installed_v1";

/// Build the [`FontDefinitions`] registering all bundled `cliprs` typography and icon font
/// families while keeping `egui`'s built-in fallback glyphs for rare Unicode coverage.
pub fn build_font_definitions() -> FontDefinitions {
    let mut fonts = FontDefinitions::default();

    fonts.font_data.insert(
        "inter-regular".to_owned(),
        Arc::new(FontData::from_static(FONT_INTER_REGULAR)),
    );
    fonts.font_data.insert(
        "inter-medium".to_owned(),
        Arc::new(FontData::from_static(FONT_INTER_MEDIUM)),
    );
    fonts.font_data.insert(
        "inter-semibold".to_owned(),
        Arc::new(FontData::from_static(FONT_INTER_SEMIBOLD)),
    );
    fonts.font_data.insert(
        "jetbrains-mono".to_owned(),
        Arc::new(FontData::from_static(FONT_JETBRAINS_MONO)),
    );
    fonts.font_data.insert(
        "lucide-icons".to_owned(),
        Arc::new(FontData::from_static(FONT_LUCIDE_ICONS)),
    );

    // Preserve built-in fallback chain (e.g. egui-icons, emoji) behind Inter.
    let prop_fallbacks: Vec<String> = fonts
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();

    let mut regular_stack = Vec::with_capacity(1 + prop_fallbacks.len());
    regular_stack.push("inter-regular".to_owned());
    regular_stack.extend(prop_fallbacks.iter().cloned());
    fonts
        .families
        .insert(FontFamily::Proportional, regular_stack);

    let mut medium_stack = Vec::with_capacity(2 + prop_fallbacks.len());
    medium_stack.push("inter-medium".to_owned());
    medium_stack.push("inter-regular".to_owned());
    medium_stack.extend(prop_fallbacks.iter().cloned());
    fonts
        .families
        .insert(FontFamily::Name(FONT_FAMILY_MEDIUM.into()), medium_stack);

    let mut semibold_stack = Vec::with_capacity(3 + prop_fallbacks.len());
    semibold_stack.push("inter-semibold".to_owned());
    semibold_stack.push("inter-medium".to_owned());
    semibold_stack.push("inter-regular".to_owned());
    semibold_stack.extend(prop_fallbacks);
    fonts.families.insert(
        FontFamily::Name(FONT_FAMILY_SEMIBOLD.into()),
        semibold_stack,
    );

    let mono_fallbacks: Vec<String> = fonts
        .families
        .get(&FontFamily::Monospace)
        .cloned()
        .unwrap_or_default();
    let mut mono_stack = Vec::with_capacity(1 + mono_fallbacks.len());
    mono_stack.push("jetbrains-mono".to_owned());
    mono_stack.extend(mono_fallbacks);
    fonts.families.insert(FontFamily::Monospace, mono_stack);

    // Dedicated Lucide icon family (no fallback fonts so missing icon codepoints are caught).
    fonts.families.insert(
        FontFamily::Name(FONT_FAMILY_ICONS.into()),
        vec!["lucide-icons".to_owned()],
    );

    fonts
}

/// Install the bundled `cliprs` typography and icon font families into `ctx` (idempotent per context).
pub fn install_fonts(ctx: &Context) {
    let key = Id::unique(FONTS_INSTALLED_KEY);
    let already_installed = ctx.data(|d| d.get_temp::<bool>(key).unwrap_or(false));
    if !already_installed {
        ctx.set_fonts(build_font_definitions());
        ctx.data_mut(|d| d.insert_temp(key, true));
    }
}

// ============================================================================
// Typography Helpers
// ============================================================================

/// Inter Regular (400) [`FontId`].
#[inline]
pub fn font_regular(size: f32) -> FontId {
    FontId::new(size, FontFamily::Proportional)
}

/// Inter Medium (500) [`FontId`].
#[inline]
pub fn font_medium(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(FONT_FAMILY_MEDIUM.into()))
}

/// Inter SemiBold (600) [`FontId`].
#[inline]
pub fn font_semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(FONT_FAMILY_SEMIBOLD.into()))
}

/// JetBrains Mono Regular (400) [`FontId`] for tabular metrics, timestamps, and hotkeys.
#[inline]
pub fn font_mono(size: f32) -> FontId {
    FontId::new(size, FontFamily::Monospace)
}

/// Bundled Lucide icon font [`FontId`] (`FontFamily::Name("icons")`).
#[inline]
pub fn font_icon(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(FONT_FAMILY_ICONS.into()))
}

/// View heading (`18px` Inter SemiBold, [`TEXT_PRIMARY`]).
#[inline]
pub fn text_title(text: impl Into<String>) -> RichText {
    RichText::new(text.into())
        .font(font_semibold(18.0))
        .color(TEXT_PRIMARY)
}

/// Section or card header (`13.5px` Inter SemiBold, [`TEXT_PRIMARY`]).
#[inline]
pub fn text_section(text: impl Into<String>) -> RichText {
    RichText::new(text.into())
        .font(font_semibold(13.5))
        .color(TEXT_PRIMARY)
}

/// Interactive label or emphasized row title (`13px` Inter Medium, [`TEXT_PRIMARY`]).
#[inline]
pub fn text_label(text: impl Into<String>) -> RichText {
    RichText::new(text.into())
        .font(font_medium(13.0))
        .color(TEXT_PRIMARY)
}

/// Primary body copy (`13px` Inter Regular, [`TEXT_PRIMARY`]).
#[inline]
pub fn text_body(text: impl Into<String>) -> RichText {
    RichText::new(text.into())
        .font(font_regular(13.0))
        .color(TEXT_PRIMARY)
}

/// Supporting secondary copy (`12.5px` Inter Regular, [`TEXT_SECONDARY`]).
#[inline]
pub fn text_secondary(text: impl Into<String>) -> RichText {
    RichText::new(text.into())
        .font(font_regular(12.5))
        .color(TEXT_SECONDARY)
}

/// Quiet helper / metadata caption (`11.5px` Inter Regular, [`TEXT_MUTED`]).
#[inline]
pub fn text_muted(text: impl Into<String>) -> RichText {
    RichText::new(text.into())
        .font(font_regular(11.5))
        .color(TEXT_MUTED)
}

/// Compact badge or overline caption (`11.5px` Inter Medium, [`TEXT_SECONDARY`]).
#[inline]
pub fn text_caption(text: impl Into<String>) -> RichText {
    RichText::new(text.into())
        .font(font_medium(11.5))
        .color(TEXT_SECONDARY)
}

/// Tabular monospace text (`JetBrains Mono`) for timers, bitrates, RAM, hotkeys, and dimensions.
#[inline]
pub fn text_mono(text: impl Into<String>, size: f32, color: Color32) -> RichText {
    RichText::new(text.into())
        .font(font_mono(size))
        .color(color)
}

// ============================================================================
// Neutral-Dark macOS Color Tokens
// ============================================================================

pub const BG_CANVAS: Color32 = Color32::from_rgb(17, 18, 19);
pub const BG_SIDEBAR: Color32 = Color32::from_rgb(25, 27, 28);
pub const BG_SURFACE: Color32 = Color32::from_rgb(25, 27, 28);
pub const BG_CONTROL: Color32 = Color32::from_rgb(37, 40, 41);
pub const BG_CARD: Color32 = Color32::from_rgb(31, 33, 34);
pub const BG_CONTROL_HOVER: Color32 = Color32::from_rgb(52, 56, 57);
pub const BG_CONTROL_ACTIVE: Color32 = Color32::from_rgb(65, 70, 70);
pub const BG_INPUT: Color32 = Color32::from_rgb(19, 21, 22);
pub const BG_LETTERBOX: Color32 = Color32::from_rgb(0x09, 0x0A, 0x0D);
pub const TOGGLE_TRACK_OFF: Color32 = Color32::from_rgb(70, 75, 76);

/// Hairline structural border (`rgba(255, 255, 255, 0.07)`).
pub const BORDER_SUBTLE: Color32 = Color32::from_rgba_unmultiplied_const(255, 255, 255, 18);
/// Interactive hover border (`rgba(255, 255, 255, 0.14)`).
pub const BORDER_HOVER: Color32 = Color32::from_rgba_unmultiplied_const(255, 255, 255, 36);
/// Focused input / control border (`rgba(255, 255, 255, 0.24)`).
pub const BORDER_FOCUS: Color32 = Color32::from_rgba_unmultiplied_const(255, 255, 255, 61);
/// Subtle horizontal row divider inside settings groups (`rgba(255, 255, 255, 0.06)`).
pub const BORDER_DIVIDER: Color32 = Color32::from_rgba_unmultiplied_const(255, 255, 255, 15);
/// Pure white 10% inset outline around thumbnails and video frames (`rgba(255, 255, 255, 0.10)`).
pub const IMAGE_OUTLINE: Color32 = Color32::from_rgba_unmultiplied_const(255, 255, 255, 26);

pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(0xF3, 0xF4, 0xF6);
pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(173, 179, 180);
pub const TEXT_MUTED: Color32 = Color32::from_rgb(146, 153, 155);

pub const ACCENT: Color32 = Color32::from_rgb(124, 228, 191);
pub const ACCENT_HOVER: Color32 = Color32::from_rgb(162, 242, 214);
pub const ACCENT_ACTIVE: Color32 = Color32::from_rgb(89, 203, 165);
pub const ACCENT_SOFT: Color32 = Color32::from_rgba_unmultiplied_const(124, 228, 191, 36);
pub const ACCENT_BORDER: Color32 = Color32::from_rgba_unmultiplied_const(124, 228, 191, 89);

/// Live / active healthy status (`#22C55E`).
pub const STATUS_LIVE: Color32 = Color32::from_rgb(0x22, 0xC5, 0x5E);
/// Soft translucent live status surface (`rgba(34, 197, 94, 0.14)`).
pub const STATUS_LIVE_SOFT: Color32 = Color32::from_rgba_unmultiplied_const(34, 197, 94, 36);
/// Soft live status border (`rgba(34, 197, 94, 0.35)`).
pub const STATUS_LIVE_BORDER: Color32 = Color32::from_rgba_unmultiplied_const(34, 197, 94, 89);

/// Recording indicator dot / active game capture (`#EF4444`).
pub const STATUS_REC: Color32 = Color32::from_rgb(0xEF, 0x44, 0x44);
/// Soft translucent recording status surface (`rgba(239, 68, 68, 0.16)`).
pub const STATUS_REC_SOFT: Color32 = Color32::from_rgba_unmultiplied_const(239, 68, 68, 41);

/// Destructive action fill / error text (`#EF4444`).
pub const DESTRUCTIVE: Color32 = Color32::from_rgb(0xEF, 0x44, 0x44);
/// Destructive hover fill (`#DC2626`).
pub const DESTRUCTIVE_HOVER: Color32 = Color32::from_rgb(0xDC, 0x26, 0x26);
/// Soft translucent destructive surface (`rgba(239, 68, 68, 0.14)`).
pub const DESTRUCTIVE_SOFT: Color32 = Color32::from_rgba_unmultiplied_const(239, 68, 68, 36);
/// Soft destructive border (`rgba(239, 68, 68, 0.35)`).
pub const DESTRUCTIVE_BORDER: Color32 = Color32::from_rgba_unmultiplied_const(239, 68, 68, 89);

/// Warning / unsaved indicator (`#F59E0B`).
pub const STATUS_WARNING: Color32 = Color32::from_rgb(0xF5, 0x9E, 0x0B);
/// Soft translucent warning fill (`rgba(245, 158, 11, 0.14)`).
pub const STATUS_WARNING_SOFT: Color32 = Color32::from_rgba_unmultiplied_const(245, 158, 11, 36);
/// Soft warning border (`rgba(245, 158, 11, 0.35)`).
pub const STATUS_WARNING_BORDER: Color32 = Color32::from_rgba_unmultiplied_const(245, 158, 11, 89);

/// Translucent dark pill background over thumbnails and video (`rgba(14, 15, 18, 0.80)`).
pub const OVERLAY_PILL_BG: Color32 = Color32::from_rgba_unmultiplied_const(14, 15, 18, 204);
/// Translucent mask over trimmed-out timeline regions (`rgba(14, 15, 18, 0.68)`).
pub const TIMELINE_DIM_MASK: Color32 = Color32::from_rgba_unmultiplied_const(14, 15, 18, 173);
/// Dimmed backdrop scrim behind modal dialogs (`rgba(9, 10, 13, 0.72)`).
pub const MODAL_BACKDROP: Color32 = Color32::from_rgba_unmultiplied_const(9, 10, 13, 184);

// ============================================================================
// Spacing (4px / 8px Grid) & Concentric Corner Radii
// ============================================================================

/// 4px tight spacing step.
pub const SPACE_1: f32 = 4.0;
/// 8px compact spacing step.
pub const SPACE_2: f32 = 8.0;
/// 12px default element gap / row padding.
pub const SPACE_3: f32 = 12.0;
/// 16px card inner padding / section gutter.
pub const SPACE_4: f32 = 16.0;
/// 20px generous group gap.
pub const SPACE_5: f32 = 20.0;
/// 24px page margin / major section separation.
pub const SPACE_6: f32 = 24.0;

pub const RADIUS_CARD: f32 = 8.0;
pub const RADIUS_PANEL: f32 = 7.0;
pub const RADIUS_CONTROL: f32 = 6.0;
pub const RADIUS_SM: f32 = 4.0;
pub const RADIUS_PILL: f32 = 999.0;

pub const CORNER_CARD: CornerRadius = CornerRadius::same(8);
pub const CORNER_PANEL: CornerRadius = CornerRadius::same(7);
pub const CORNER_CONTROL: CornerRadius = CornerRadius::same(6);
pub const CORNER_SM: CornerRadius = CornerRadius::same(4);
pub const CORNER_PILL: CornerRadius = CornerRadius::same(255);

// ============================================================================
// Context Theme & Visuals Configuration
// ============================================================================

/// Apply the `cliprs` neutral-dark macOS theme and install bundled fonts once per context.
pub fn apply_cliprs_theme(ctx: &Context) {
    install_fonts(ctx);
    ctx.set_theme(ThemePreference::Dark);

    let visuals = build_cliprs_visuals();
    ctx.style_mut_of(Theme::Dark, |style| {
        style.visuals = visuals.clone();
        style.animation_time = 0.14;

        // Clean 4px/8px grid spacing defaults.
        style.spacing.item_spacing = Vec2::new(SPACE_2, SPACE_2);
        style.spacing.button_padding = Vec2::new(SPACE_3, 6.0);
        style.spacing.window_margin = Margin::same(SPACE_4 as i8);
        style.spacing.menu_margin = Margin::same(6);
        style.spacing.interact_size = Vec2::new(32.0, 28.0);
        style.spacing.slider_width = 160.0;
        style.spacing.slider_rail_height = 4.0;
        style.spacing.combo_width = 160.0;
        style.spacing.icon_width = 16.0;
        style.spacing.icon_width_inner = 8.0;
        style.spacing.icon_spacing = 6.0;

        // Thin floating macOS-style overlay scrollbars (zero permanent gutter).
        style.spacing.scroll = build_overlay_scroll_style();

        // Semantic typographic defaults using real loaded Inter weights & JetBrains Mono.
        style
            .text_styles
            .insert(TextStyle::Heading, font_semibold(18.0));
        style
            .text_styles
            .insert(TextStyle::Body, font_regular(13.0));
        style
            .text_styles
            .insert(TextStyle::Button, font_medium(13.0));
        style
            .text_styles
            .insert(TextStyle::Small, font_regular(11.5));
        style
            .text_styles
            .insert(TextStyle::Monospace, font_mono(12.0));
    });
    ctx.set_visuals(visuals);
}

/// Thin floating overlay scrollbar matching native macOS scroll behavior.
pub fn build_overlay_scroll_style() -> ScrollStyle {
    ScrollStyle {
        floating: true,
        bar_width: 6.0,
        floating_width: 3.0,
        floating_allocated_width: 0.0,
        handle_min_length: 28.0,
        bar_inner_margin: 4.0,
        bar_outer_margin: 2.0,
        foreground_color: true,
        dormant_background_opacity: 0.0,
        active_background_opacity: 0.0,
        interact_background_opacity: 0.10,
        dormant_handle_opacity: 0.0,
        active_handle_opacity: 0.35,
        interact_handle_opacity: 0.65,
        ..ScrollStyle::floating()
    }
}

/// Construct the neutral-dark [`egui::Visuals`] eliminating stock `egui` shadows and harsh borders.
pub fn build_cliprs_visuals() -> egui::Visuals {
    let mut visuals = egui::Visuals::dark();
    visuals.dark_mode = true;
    visuals.override_text_color = Some(TEXT_PRIMARY);
    visuals.weak_text_color = Some(TEXT_SECONDARY);
    visuals.hyperlink_color = ACCENT;
    visuals.warn_fg_color = STATUS_WARNING;
    visuals.error_fg_color = DESTRUCTIVE;

    visuals.panel_fill = BG_CANVAS;
    visuals.window_fill = BG_SURFACE;
    visuals.faint_bg_color = BG_SURFACE;
    visuals.extreme_bg_color = BG_INPUT;
    visuals.text_edit_bg_color = Some(BG_INPUT);

    visuals.window_corner_radius = CORNER_CARD;
    visuals.menu_corner_radius = CORNER_PANEL;
    visuals.window_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.window_shadow = Shadow::NONE;
    visuals.popup_shadow = Shadow::NONE;
    visuals.window_highlight_topmost = false;

    visuals.slider_trailing_fill = true;
    visuals.handle_shape = HandleShape::Circle;
    visuals.interact_cursor = Some(CursorIcon::PointingHand);
    visuals.button_frame = true;

    visuals.selection = Selection {
        bg_fill: Color32::from_rgba_unmultiplied_const(124, 228, 191, 68),
        stroke: Stroke::new(1.0, ACCENT),
    };
    visuals.text_cursor = TextCursorStyle {
        stroke: Stroke::new(1.5, ACCENT),
        ..Default::default()
    };

    visuals.widgets = Widgets {
        noninteractive: WidgetVisuals {
            bg_fill: BG_SURFACE,
            weak_bg_fill: BG_SURFACE,
            bg_stroke: Stroke::new(1.0, BORDER_SUBTLE),
            corner_radius: CORNER_CONTROL,
            fg_stroke: Stroke::new(1.0, TEXT_PRIMARY),
            expansion: 0.0,
        },
        inactive: WidgetVisuals {
            bg_fill: BG_CONTROL,
            weak_bg_fill: BG_CONTROL,
            bg_stroke: Stroke::new(1.0, BORDER_SUBTLE),
            corner_radius: CORNER_CONTROL,
            fg_stroke: Stroke::new(1.0, TEXT_PRIMARY),
            expansion: 0.0,
        },
        hovered: WidgetVisuals {
            bg_fill: BG_CONTROL_HOVER,
            weak_bg_fill: BG_CONTROL_HOVER,
            bg_stroke: Stroke::new(1.0, BORDER_HOVER),
            corner_radius: CORNER_CONTROL,
            fg_stroke: Stroke::new(1.0, Color32::WHITE),
            expansion: 0.0,
        },
        active: WidgetVisuals {
            bg_fill: BG_CONTROL_ACTIVE,
            weak_bg_fill: BG_CONTROL_ACTIVE,
            bg_stroke: Stroke::new(1.0, BORDER_FOCUS),
            corner_radius: CORNER_CONTROL,
            fg_stroke: Stroke::new(1.0, Color32::WHITE),
            expansion: 0.0,
        },
        open: WidgetVisuals {
            bg_fill: BG_CONTROL_HOVER,
            weak_bg_fill: BG_CONTROL_HOVER,
            bg_stroke: Stroke::new(1.0, BORDER_FOCUS),
            corner_radius: CORNER_CONTROL,
            fg_stroke: Stroke::new(1.0, TEXT_PRIMARY),
            expansion: 0.0,
        },
    };

    visuals
}

// ============================================================================
// Color & Contrast Utilities
// ============================================================================

/// Compute WCAG 2.1 relative luminance for an opaque sRGB [`Color32`].
pub fn relative_luminance(c: Color32) -> f64 {
    fn channel(v: u8) -> f64 {
        let s = f64::from(v) / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * channel(c.r()) + 0.7152 * channel(c.g()) + 0.0722 * channel(c.b())
}

/// Compute WCAG 2.1 contrast ratio (`1.0..=21.0`) between two opaque sRGB colors.
pub fn contrast_ratio(a: Color32, b: Color32) -> f64 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

// ============================================================================
// Tabular Numeric Formatting Helpers
// ============================================================================

/// Format a clip duration cleanly for card overlays (`M:SS` or `H:MM:SS`).
pub fn format_duration_short(secs: f64) -> String {
    let clamped = if secs.is_finite() && secs > 0.0 {
        secs.round() as u64
    } else {
        0
    };
    let hours = clamped / 3600;
    let mins = (clamped % 3600) / 60;
    let rem_secs = clamped % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{rem_secs:02}")
    } else {
        format!("{mins}:{rem_secs:02}")
    }
}

/// Format a precise timeline timestamp (`MM:SS.cc`).
pub fn format_timestamp_precise(secs: f64) -> String {
    let clamped = if secs.is_finite() && secs > 0.0 {
        secs
    } else {
        0.0
    };
    let total_centis = (clamped * 100.0).round() as u64;
    let centis = total_centis % 100;
    let total_secs = total_centis / 100;
    let mins = total_secs / 60;
    let rem_secs = total_secs % 60;
    format!("{mins:02}:{rem_secs:02}.{centis:02}")
}

/// Format a byte count into a crisp tabular string (`11.4 MB`, `840 KB`, `1.25 GB`).
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MB", b / MIB)
    } else if b >= KIB {
        format!("{:.0} KB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Format a bitrate in bits-per-second into a readable tabular string (`2.4 Mbps`, `96 kbps`).
pub fn format_bitrate_bps(bps: u64) -> String {
    if bps >= 1_000_000 {
        format!("{:.2} Mbps", bps as f64 / 1_000_000.0)
    } else if bps >= 1_000 {
        format!("{} kbps", bps / 1_000)
    } else {
        format!("{bps} bps")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_durations_and_timestamps_tabularly() {
        assert_eq!(format_duration_short(0.0), "0:00");
        assert_eq!(format_duration_short(30.4), "0:30");
        assert_eq!(format_duration_short(125.0), "2:05");
        assert_eq!(format_duration_short(3661.0), "1:01:01");

        assert_eq!(format_timestamp_precise(0.0), "00:00.00");
        assert_eq!(format_timestamp_precise(12.345), "00:12.35");
        assert_eq!(format_timestamp_precise(90.5), "01:30.50");
        assert_eq!(format_timestamp_precise(-3.0), "00:00.00");
    }

    #[test]
    fn formats_byte_sizes_and_bitrates() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(128 * 1024), "128 KB");
        assert_eq!(format_bytes(11_953_766), "11.4 MB");
        assert_eq!(format_bytes(2_147_483_648), "2.00 GB");

        assert_eq!(format_bitrate_bps(96_000), "96 kbps");
        assert_eq!(format_bitrate_bps(2_450_000), "2.45 Mbps");
    }

    #[test]
    fn visuals_are_strictly_flat_with_no_shadows() {
        let visuals = build_cliprs_visuals();
        assert!(visuals.dark_mode);
        assert_eq!(visuals.panel_fill, BG_CANVAS);
        assert_eq!(visuals.window_fill, BG_SURFACE);
        assert_eq!(visuals.window_shadow, Shadow::NONE);
        assert_eq!(visuals.popup_shadow, Shadow::NONE);
        assert_eq!(visuals.window_corner_radius, CORNER_CARD);
        assert_eq!(visuals.menu_corner_radius, CORNER_PANEL);
    }

    #[test]
    fn bundled_fonts_are_valid_truetype_and_register_all_four_families() {
        // Verify TrueType SFNT magic header (0x00010000) for all 5 embedded fonts.
        for bytes in [
            FONT_INTER_REGULAR,
            FONT_INTER_MEDIUM,
            FONT_INTER_SEMIBOLD,
            FONT_JETBRAINS_MONO,
            FONT_LUCIDE_ICONS,
        ] {
            assert!(bytes.len() > 100_000, "font asset unexpectedly small");
            assert_eq!(
                &bytes[..4],
                &[0x00, 0x01, 0x00, 0x00],
                "expected valid TrueType SFNT header"
            );
        }

        let defs = build_font_definitions();
        for key in [
            "inter-regular",
            "inter-medium",
            "inter-semibold",
            "jetbrains-mono",
            "lucide-icons",
        ] {
            assert!(defs.font_data.contains_key(key), "missing font data {key}");
        }

        assert_eq!(
            defs.families
                .get(&FontFamily::Proportional)
                .and_then(|v| v.first())
                .map(String::as_str),
            Some("inter-regular")
        );
        assert_eq!(
            defs.families
                .get(&FontFamily::Name(FONT_FAMILY_MEDIUM.into()))
                .and_then(|v| v.first())
                .map(String::as_str),
            Some("inter-medium")
        );
        assert_eq!(
            defs.families
                .get(&FontFamily::Name(FONT_FAMILY_SEMIBOLD.into()))
                .and_then(|v| v.first())
                .map(String::as_str),
            Some("inter-semibold")
        );
        assert_eq!(
            defs.families
                .get(&FontFamily::Monospace)
                .and_then(|v| v.first())
                .map(String::as_str),
            Some("jetbrains-mono")
        );
        assert_eq!(
            defs.families
                .get(&FontFamily::Name(FONT_FAMILY_ICONS.into()))
                .and_then(|v| v.first())
                .map(String::as_str),
            Some("lucide-icons")
        );

        // Verify epaint can parse & rasterize glyphs from every single registered family.
        let mut fonts = egui::epaint::Fonts::new(egui::epaint::text::TextOptions::default(), defs);
        for fid in [
            font_regular(13.0),
            font_medium(13.0),
            font_semibold(18.0),
            font_mono(12.0),
        ] {
            assert!(
                fonts.has_glyphs(&fid, "cliprs 00:12.35 MB"),
                "failed to load glyphs for family {:?}",
                fid.family
            );
        }
        // Verify Lucide icon glyphs (layout-grid, settings, bell) resolve in the "icons" family.
        assert!(
            fonts.has_glyphs(&font_icon(16.0), "\u{E0FF}\u{E154}\u{E059}"),
            "failed to load Lucide glyphs for icons family"
        );
    }

    #[test]
    fn palette_tokens_meet_readability_and_idempotent_theme_install() {
        // Primary text on all dark surfaces exceeds WCAG AAA (> 12:1).
        assert!(contrast_ratio(TEXT_PRIMARY, BG_CANVAS) > 15.0);
        assert!(contrast_ratio(TEXT_PRIMARY, BG_SURFACE) > 14.0);
        assert!(contrast_ratio(TEXT_PRIMARY, BG_CONTROL) > 13.0);
        // Secondary text on dark surfaces passes WCAG AA (> 6:1).
        assert!(contrast_ratio(TEXT_SECONDARY, BG_CANVAS) > 7.0);
        assert!(contrast_ratio(TEXT_SECONDARY, BG_SURFACE) > 6.5);
        assert!(contrast_ratio(TEXT_SECONDARY, BG_CONTROL) > 6.0);
        assert!(contrast_ratio(TEXT_MUTED, BG_CONTROL) > 4.5);
        for fill in [ACCENT, ACCENT_ACTIVE, ACCENT_HOVER] {
            assert!(contrast_ratio(BG_CANVAS, fill) > 7.0);
        }

        let ctx = Context::default();
        apply_cliprs_theme(&ctx);
        // Calling a second time stays idempotent.
        apply_cliprs_theme(&ctx);
        let scroll = ctx.global_style().spacing.scroll;
        assert!(scroll.floating);
        assert_eq!(scroll.bar_width, 6.0);
    }
}
