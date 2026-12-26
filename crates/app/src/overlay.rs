//! Sleek, zero-focus-stealing custom HUD overlay notification engine for `cliprs`.
//!
//! Architecture:
//! - **Zero game hooking / zero DLL injection**: never attaches to any game process and carries
//!   zero anti-cheat risk.
//! - **Pure-Rust anti-aliased premultiplied BGRA bitmap renderer** ([`render_overlay_bitmap`])
//!   powered by `ab_glyph` with the bundled Inter SemiBold / Inter Regular / JetBrains Mono
//!   fonts, SDF rounded corners, crisp `1px` translucent hairline border, anti-aliased status
//!   emblem glyph, monospace keycap badge, and animated bottom countdown bar.
//! - **Windows 10/11 native layered topmost HUD** (`WS_EX_TOPMOST | WS_EX_LAYERED |
//!   WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`, `SW_SHOWNOACTIVATE`,
//!   `UpdateLayeredWindow` with `AC_SRC_ALPHA`): 100% click-through, never steals game focus,
//!   0% CPU when idle, coalesces rapid clip saves cleanly.
//! - **macOS native floating click-through `NSPanel` HUD** (`NSWindowStyleMaskBorderless |
//!   NSWindowStyleMaskNonactivatingPanel`, `NSScreenSaverWindowLevel`,
//!   `NSWindowCollectionBehaviorCanJoinAllSpaces | FullScreenAuxiliary`, `ignoresMouseEvents = YES`,
//!   `orderFrontRegardless`): renders the exact same premultiplied BGRA bitmap at 2x Retina DPI
//!   right above fullscreen games without stealing focus or switching Spaces.
//! - **Matching in-app `egui` corner HUD** ([`InAppOverlayState`] + [`paint_in_app_overlay`])
//!   with identical styling, smooth slide-in / countdown / fade-out animation, and one-click
//!   Settings preview support on every platform.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use ab_glyph::{point, Font, FontRef, PxScale, ScaleFont};
use cliprs_common::{OverlayConfig, OverlayPosition};
use egui::{
    Area, Color32, Context, CornerRadius, Id, Order, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2,
};

use crate::ui::components::{paint_icon, Icon};
use crate::ui::theme::{
    font_mono, font_regular, font_semibold, format_bytes, BG_CONTROL_HOVER, BORDER_HOVER,
    CORNER_PILL, CORNER_SM, DESTRUCTIVE, FONT_INTER_REGULAR, FONT_INTER_SEMIBOLD,
    FONT_JETBRAINS_MONO, STATUS_LIVE, STATUS_REC, TEXT_PRIMARY, TEXT_SECONDARY,
};

/// Logical HUD pill width in device-independent pixels.
pub const OVERLAY_LOGICAL_WIDTH: u32 = 320;
/// Logical HUD pill height in device-independent pixels.
pub const OVERLAY_LOGICAL_HEIGHT: u32 = 68;
/// Corner inset margin from monitor work-area / viewport edges in logical pixels.
pub const OVERLAY_MARGIN_PX: f32 = 20.0;
/// Slide-in entrance animation duration (cubic ease-out).
pub const OVERLAY_SLIDE_IN_MS: u64 = 180;
/// Fade-out exit animation duration (quadratic ease-in).
pub const OVERLAY_FADE_OUT_MS: u64 = 260;
/// Vertical entrance slide travel distance in logical pixels.
pub const OVERLAY_SLIDE_OFFSET_PX: f32 = 14.0;

/// Visual category and accent treatment for a HUD overlay notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OverlayKind {
    ClipSaved,
    BufferStarted,
    BufferPaused,
    Error,
}

/// Structured notification payload displayed by both the native desktop HUD and the in-app HUD.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayNotification {
    pub kind: OverlayKind,
    pub title: String,
    pub subtitle: String,
    pub badge: Option<String>,
}

impl OverlayNotification {
    /// Construct a `"Clip saved"` notification summarizing the game tag, duration, and file size.
    pub fn clip_saved(game_tag: Option<&str>, duration_secs: f64, size_bytes: u64) -> Self {
        let duration_str = format_overlay_duration(duration_secs);
        let size_str = format_bytes(size_bytes);
        let clean_tag = game_tag
            .map(str::trim)
            .filter(|t| !t.is_empty() && !t.eq_ignore_ascii_case("testpattern"));

        let subtitle = match clean_tag {
            Some(tag) => format!("{duration_str} · {size_str} · {tag}"),
            None => format!("{duration_str} · {size_str}"),
        };

        Self {
            kind: OverlayKind::ClipSaved,
            title: "Clip saved".to_string(),
            subtitle,
            badge: Some("MP4".to_string()),
        }
    }

    /// Construct an `"Uploaded to nest.rip"` confirmation notification.
    pub fn clip_uploaded(label: &str, copied_url: bool) -> Self {
        let trimmed = label.trim();
        let clean_label = if trimmed.is_empty() {
            "clip.mp4"
        } else {
            trimmed
        };
        let subtitle = if copied_url {
            format!("Link copied · {clean_label}")
        } else {
            clean_label.to_string()
        };
        Self {
            kind: OverlayKind::ClipSaved,
            title: "Uploaded to nest.rip".to_string(),
            subtitle,
            badge: copied_url.then(|| "URL".to_string()),
        }
    }

    /// Construct a replay-buffer state transition notification.
    pub fn buffer_state(running: bool) -> Self {
        if running {
            Self {
                kind: OverlayKind::BufferStarted,
                title: "Replay buffer active".to_string(),
                subtitle: "Instant replay ready · 0 B/s disk I/O".to_string(),
                badge: Some("LIVE".to_string()),
            }
        } else {
            Self {
                kind: OverlayKind::BufferPaused,
                title: "Replay buffer paused".to_string(),
                subtitle: "Background capture suspended".to_string(),
                badge: Some("PAUSED".to_string()),
            }
        }
    }

    /// Construct a concise error notification.
    pub fn error(message: impl Into<String>) -> Self {
        let msg = message.into();
        let subtitle = if msg.trim().is_empty() {
            "Unexpected error".to_string()
        } else {
            msg
        };
        Self {
            kind: OverlayKind::Error,
            title: "Clip save failed".to_string(),
            subtitle,
            badge: Some("ERR".to_string()),
        }
    }

    /// Attach or replace the right-aligned monospace badge (e.g., hotkey `"F8"` or `"Alt+F10"`).
    pub fn with_badge(mut self, badge: impl Into<String>) -> Self {
        let b = badge.into();
        let trimmed = b.trim();
        self.badge = (!trimmed.is_empty()).then(|| trimmed.to_string());
        self
    }

    /// Representative sample notification used by Settings `"Preview"` and visual verification.
    pub fn sample_clip_saved(hotkey: &str) -> Self {
        let base = Self::clip_saved(Some("Valorant"), 30.0, 14_889_779);
        if hotkey.trim().is_empty() {
            base.with_badge(crate::hotkey::DEFAULT_SAVE_CLIP_HOTKEY)
        } else {
            base.with_badge(hotkey)
        }
    }
}

/// Premultiplied 32-bit BGRA bitmap ready for Win32 `UpdateLayeredWindow` (`AC_SRC_ALPHA`).
#[derive(Debug, Clone)]
pub struct OverlayBitmap {
    pub width: u32,
    pub height: u32,
    /// Top-down row-major premultiplied BGRA pixel data (`len == width * height * 4`).
    pub bgra: Vec<u8>,
}

/// Evaluated motion and opacity parameters for a single animation frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverlayFrameState {
    /// Overall card opacity multiplier (`0.0..=1.0`).
    pub alpha: f32,
    /// Unsigned vertical entrance/exit slide offset magnitude in logical pixels.
    pub slide_offset_px: f32,
    /// Remaining steady-hold progress (`1.0` -> `0.0`) rendered by the bottom `2px` bar.
    pub progress: f32,
    /// `true` once the full entrance + hold + exit timeline has finished.
    pub finished: bool,
}

/// Evaluate the slide-in -> hold -> fade-out animation curve at `elapsed`.
pub fn compute_overlay_frame(elapsed: Duration, duration_ms: u32) -> OverlayFrameState {
    let slide_in = OVERLAY_SLIDE_IN_MS as f32 / 1000.0;
    let hold = duration_ms.clamp(500, 10_000) as f32 / 1000.0;
    let fade_out = OVERLAY_FADE_OUT_MS as f32 / 1000.0;
    let t = elapsed.as_secs_f32().max(0.0);

    if t < slide_in {
        let u = (t / slide_in).clamp(0.0, 1.0);
        // Smooth cubic ease-out: fast initial glide, gentle settle.
        let ease_out = 1.0 - (1.0 - u).powi(3);
        OverlayFrameState {
            alpha: ease_out,
            slide_offset_px: (1.0 - ease_out) * OVERLAY_SLIDE_OFFSET_PX,
            progress: 1.0,
            finished: false,
        }
    } else if t < slide_in + hold {
        let hold_t = ((t - slide_in) / hold).clamp(0.0, 1.0);
        OverlayFrameState {
            alpha: 1.0,
            slide_offset_px: 0.0,
            progress: (1.0 - hold_t).clamp(0.0, 1.0),
            finished: false,
        }
    } else if t < slide_in + hold + fade_out {
        let u = ((t - slide_in - hold) / fade_out).clamp(0.0, 1.0);
        // Smooth quadratic ease-in fade with subtle edge drift.
        let ease_in = u * u;
        OverlayFrameState {
            alpha: (1.0 - ease_in).clamp(0.0, 1.0),
            slide_offset_px: ease_in * (OVERLAY_SLIDE_OFFSET_PX * 0.45),
            progress: 0.0,
            finished: false,
        }
    } else {
        OverlayFrameState {
            alpha: 0.0,
            slide_offset_px: OVERLAY_SLIDE_OFFSET_PX * 0.45,
            progress: 0.0,
            finished: true,
        }
    }
}

/// Compute screen-space top-left `(x, y)` coordinates for placing the HUD inside a monitor
/// work area (`[work_left, work_right] × [work_top, work_bottom]`).
#[allow(clippy::too_many_arguments)]
pub fn compute_overlay_origin(
    work_left: i32,
    work_top: i32,
    work_right: i32,
    work_bottom: i32,
    width: i32,
    height: i32,
    position: OverlayPosition,
    margin: i32,
    slide_px: i32,
) -> (i32, i32) {
    let x = match position {
        OverlayPosition::TopRight | OverlayPosition::BottomRight => {
            (work_right - width - margin).max(work_left)
        }
        OverlayPosition::TopLeft | OverlayPosition::BottomLeft => work_left + margin,
    };
    let y = match position {
        OverlayPosition::TopRight | OverlayPosition::TopLeft => work_top + margin - slide_px,
        OverlayPosition::BottomRight | OverlayPosition::BottomLeft => {
            work_bottom - height - margin + slide_px
        }
    };
    (x, y)
}

fn format_overlay_duration(duration_secs: f64) -> String {
    if duration_secs.is_finite()
        && duration_secs > 0.0
        && (duration_secs - duration_secs.round()).abs() >= 0.05
    {
        return format!("{duration_secs:.1}s");
    }
    let secs = if duration_secs.is_finite() && duration_secs > 0.0 {
        duration_secs.round().max(1.0) as u64
    } else {
        0
    };
    format!("{secs}s")
}

fn accent_rgb(kind: OverlayKind) -> (u8, u8, u8) {
    match kind {
        OverlayKind::ClipSaved => (STATUS_LIVE.r(), STATUS_LIVE.g(), STATUS_LIVE.b()),
        OverlayKind::BufferStarted => (STATUS_REC.r(), STATUS_REC.g(), STATUS_REC.b()),
        OverlayKind::BufferPaused => (TEXT_SECONDARY.r(), TEXT_SECONDARY.g(), TEXT_SECONDARY.b()),
        OverlayKind::Error => (DESTRUCTIVE.r(), DESTRUCTIVE.g(), DESTRUCTIVE.b()),
    }
}

fn accent_color32(kind: OverlayKind) -> Color32 {
    match kind {
        OverlayKind::ClipSaved => STATUS_LIVE,
        OverlayKind::BufferStarted => STATUS_REC,
        OverlayKind::BufferPaused => TEXT_SECONDARY,
        OverlayKind::Error => DESTRUCTIVE,
    }
}

// ============================================================================
// Pure-Rust Anti-Aliased Premultiplied BGRA Bitmap Renderer
// ============================================================================

struct OverlayFonts {
    semibold: FontRef<'static>,
    regular: FontRef<'static>,
    mono: FontRef<'static>,
}

fn overlay_fonts() -> &'static OverlayFonts {
    static FONTS: OnceLock<OverlayFonts> = OnceLock::new();
    FONTS.get_or_init(|| OverlayFonts {
        semibold: FontRef::try_from_slice(FONT_INTER_SEMIBOLD)
            .expect("bundled Inter-SemiBold.ttf must be valid TrueType"),
        regular: FontRef::try_from_slice(FONT_INTER_REGULAR)
            .expect("bundled Inter-Regular.ttf must be valid TrueType"),
        mono: FontRef::try_from_slice(FONT_JETBRAINS_MONO)
            .expect("bundled JetBrainsMono-Regular.ttf must be valid TrueType"),
    })
}

/// Render a sleek DPI-scaled, anti-aliased premultiplied BGRA HUD notification bitmap.
///
/// - Logical size: `320×68` scaled by `scale` (`1.0..=3.0`).
/// - Output satisfies the strict Win32 `AC_SRC_ALPHA` premultiplied alpha invariant
///   (`b <= a`, `g <= a`, `r <= a`) for every pixel, with fully transparent corners outside the
///   `12px` rounded-rectangle silhouette.
/// - `progress` in `0.0..=1.0` controls the animated `2px` bottom countdown bar width.
pub fn render_overlay_bitmap(
    notification: &OverlayNotification,
    progress: f32,
    scale: f32,
) -> OverlayBitmap {
    let s = if scale.is_finite() && scale > 0.0 {
        scale.clamp(1.0, 3.0)
    } else {
        1.0
    };
    let width = ((OVERLAY_LOGICAL_WIDTH as f32) * s).round().max(64.0) as u32;
    let height = ((OVERLAY_LOGICAL_HEIGHT as f32) * s).round().max(24.0) as u32;
    let mut bgra = vec![0u8; (width as usize) * (height as usize) * 4];

    let w_f = width as f32;
    let h_f = height as f32;
    let cx = w_f * 0.5;
    let cy = h_f * 0.5;
    let hx = w_f * 0.5 - 0.5;
    let hy = h_f * 0.5 - 0.5;
    let corner_r = 12.0 * s;
    let border_w = 1.0 * s;
    let progress_clamped = if progress.is_finite() {
        progress.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let bar_h = (2.5 * s).max(2.0);
    let bar_top = h_f - bar_h;
    let bar_fill_x = w_f * progress_clamped;
    let (acc_r, acc_g, acc_b) = accent_rgb(notification.kind);

    // 1. Dark glass-style rounded-rect pill body, bottom 2px progress bar, and crisp 1px border.
    for y in 0..height {
        let py = y as f32 + 0.5;
        let grad_t = (py / h_f).clamp(0.0, 1.0);
        // Subtle top glass sheen fading cleanly into #15171C.
        let base_r = (25.0 - 4.0 * grad_t).round() as u8;
        let base_g = (27.0 - 4.0 * grad_t).round() as u8;
        let base_b = (33.0 - 5.0 * grad_t).round() as u8;
        let in_bar_band = py >= bar_top - 0.5;

        for x in 0..width {
            let px = x as f32 + 0.5;
            let d = sdf_rounded_rect(px - cx, py - cy, hx, hy, corner_r);
            let fill_cov = (0.5 - d).clamp(0.0, 1.0);
            if fill_cov <= 0.0 {
                continue;
            }

            let idx = ((y * width + x) * 4) as usize;
            let pixel: &mut [u8; 4] = (&mut bgra[idx..idx + 4]).try_into().unwrap();

            // Main frosted dark card fill (#15171C @ ~94% opacity).
            blend_over_premul_bgra(pixel, base_r, base_g, base_b, 0.94 * fill_cov);

            // Bottom 2px countdown progress track + accent bar clipped strictly to the pill SDF.
            if in_bar_band {
                let bar_v_cov = (py - bar_top + 0.5).clamp(0.0, 1.0) * fill_cov;
                if bar_v_cov > 0.0 {
                    blend_over_premul_bgra(pixel, 255, 255, 255, 0.06 * bar_v_cov);
                    if progress_clamped > 0.0 {
                        let bar_h_cov = (bar_fill_x - px + 0.5).clamp(0.0, 1.0);
                        if bar_h_cov > 0.0 {
                            blend_over_premul_bgra(
                                pixel,
                                acc_r,
                                acc_g,
                                acc_b,
                                0.90 * bar_v_cov * bar_h_cov,
                            );
                        }
                    }
                }
            }

            // Crisp 1px rgba(255, 255, 255, 0.13) hairline inner border.
            let inner_edge = (d + border_w + 0.5).clamp(0.0, 1.0);
            let border_cov = fill_cov * inner_edge;
            if border_cov > 0.0 {
                blend_over_premul_bgra(pixel, 255, 255, 255, 0.13 * border_cov);
            }
        }
    }

    // 2. Left status emblem circle + anti-aliased SDF icon glyph.
    let emblem_cx = 30.0 * s;
    let emblem_cy = 33.0 * s;
    let emblem_r = 15.5 * s;
    draw_status_emblem(
        &mut bgra,
        width,
        height,
        emblem_cx,
        emblem_cy,
        emblem_r,
        s,
        notification.kind,
    );

    // 3. Optional right-aligned monospace badge pill (JetBrains Mono).
    let fonts = overlay_fonts();
    let badge_clean = notification
        .badge
        .as_deref()
        .map(str::trim)
        .filter(|b| !b.is_empty());

    let text_left = 56.0 * s;
    let mut text_right = (OVERLAY_LOGICAL_WIDTH as f32 - 14.0) * s;

    if let Some(badge_text) = badge_clean {
        let badge_px = 10.5 * s;
        let max_badge_text_w = 68.0 * s;
        let fitted = fit_text_ab_glyph(&fonts.mono, badge_text, badge_px, max_badge_text_w);
        let measured_w = measure_text_ab_glyph(&fonts.mono, &fitted, badge_px);
        let pill_w = (measured_w + 14.0 * s).clamp(28.0 * s, 84.0 * s);
        let pill_h = 22.0 * s;
        let pill_right = (OVERLAY_LOGICAL_WIDTH as f32 - 14.0) * s;
        let pill_left = pill_right - pill_w;
        let pill_cx = (pill_left + pill_right) * 0.5;
        let pill_cy = 33.0 * s;

        draw_rounded_pill(
            &mut bgra,
            width,
            height,
            pill_cx,
            pill_cy,
            pill_w * 0.5,
            pill_h * 0.5,
            6.0 * s,
            (
                BG_CONTROL_HOVER.r(),
                BG_CONTROL_HOVER.g(),
                BG_CONTROL_HOVER.b(),
            ),
            0.94,
            (255, 255, 255),
            0.14,
            1.0 * s,
        );

        let scaled = fonts.mono.as_scaled(PxScale::from(badge_px));
        let glyph_h = scaled.ascent() + scaled.descent();
        let text_x = pill_cx - measured_w * 0.5;
        let baseline_y = pill_cy + glyph_h * 0.48;
        draw_text_ab_glyph(
            &mut bgra,
            width,
            height,
            &fonts.mono,
            &fitted,
            badge_px,
            text_x,
            baseline_y,
            (TEXT_PRIMARY.r(), TEXT_PRIMARY.g(), TEXT_PRIMARY.b()),
            0.96,
        );

        text_right = (pill_left - 10.0 * s).max(text_left + 40.0 * s);
    }

    // 4. Title (Inter SemiBold) + Subtitle (Inter Regular) with ellipsis truncation.
    let max_text_w = (text_right - text_left).max(40.0 * s);

    let title_px = 14.5 * s;
    let fitted_title =
        fit_text_ab_glyph(&fonts.semibold, &notification.title, title_px, max_text_w);
    draw_text_ab_glyph(
        &mut bgra,
        width,
        height,
        &fonts.semibold,
        &fitted_title,
        title_px,
        text_left,
        29.0 * s,
        (TEXT_PRIMARY.r(), TEXT_PRIMARY.g(), TEXT_PRIMARY.b()),
        1.0,
    );

    if !notification.subtitle.trim().is_empty() {
        let sub_px = 12.0 * s;
        let fitted_sub =
            fit_text_ab_glyph(&fonts.regular, &notification.subtitle, sub_px, max_text_w);
        draw_text_ab_glyph(
            &mut bgra,
            width,
            height,
            &fonts.regular,
            &fitted_sub,
            sub_px,
            text_left,
            46.5 * s,
            (TEXT_SECONDARY.r(), TEXT_SECONDARY.g(), TEXT_SECONDARY.b()),
            0.96,
        );
    }

    OverlayBitmap {
        width,
        height,
        bgra,
    }
}

#[inline]
fn sdf_rounded_rect(px: f32, py: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = px.abs() - (hx - r);
    let qy = py.abs() - (hy - r);
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
}

#[inline]
fn sdf_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let pax = px - ax;
    let pay = py - ay;
    let bax = bx - ax;
    let bay = by - ay;
    let denom = bax * bax + bay * bay;
    let h = if denom > 1e-6 {
        ((pax * bax + pay * bay) / denom).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (pax - bax * h).hypot(pay - bay * h)
}

/// Porter-Duff `source-over` compositing straight-alpha `(src_r, src_g, src_b, src_a)` onto
/// a premultiplied BGRA pixel while enforcing the strict `b <= a, g <= a, r <= a` invariant.
#[inline]
fn blend_over_premul_bgra(pixel: &mut [u8; 4], src_r: u8, src_g: u8, src_b: u8, src_a: f32) {
    let sa = src_a.clamp(0.0, 1.0);
    if sa <= 0.0 {
        return;
    }
    let da = f32::from(pixel[3]) / 255.0;
    let inv_sa = 1.0 - sa;
    let out_a = sa + da * inv_sa;
    if out_a <= 0.0 {
        *pixel = [0, 0, 0, 0];
        return;
    }
    let out_b = (f32::from(src_b) / 255.0) * sa + (f32::from(pixel[0]) / 255.0) * inv_sa;
    let out_g = (f32::from(src_g) / 255.0) * sa + (f32::from(pixel[1]) / 255.0) * inv_sa;
    let out_r = (f32::from(src_r) / 255.0) * sa + (f32::from(pixel[2]) / 255.0) * inv_sa;

    let a_u8 = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
    let max_ch = f32::from(a_u8);
    pixel[0] = (out_b * 255.0).round().clamp(0.0, max_ch) as u8;
    pixel[1] = (out_g * 255.0).round().clamp(0.0, max_ch) as u8;
    pixel[2] = (out_r * 255.0).round().clamp(0.0, max_ch) as u8;
    pixel[3] = a_u8;
}

#[allow(clippy::too_many_arguments)]
fn draw_rounded_pill(
    bgra: &mut [u8],
    width: u32,
    height: u32,
    cx: f32,
    cy: f32,
    hx: f32,
    hy: f32,
    radius: f32,
    fill_rgb: (u8, u8, u8),
    fill_alpha: f32,
    border_rgb: (u8, u8, u8),
    border_alpha: f32,
    border_w: f32,
) {
    let x0 = ((cx - hx - 2.0).floor().max(0.0) as u32).min(width);
    let x1 = ((cx + hx + 2.0).ceil().max(0.0) as u32).min(width);
    let y0 = ((cy - hy - 2.0).floor().max(0.0) as u32).min(height);
    let y1 = ((cy + hy + 2.0).ceil().max(0.0) as u32).min(height);

    for y in y0..y1 {
        let py = y as f32 + 0.5;
        for x in x0..x1 {
            let px = x as f32 + 0.5;
            let d = sdf_rounded_rect(px - cx, py - cy, hx, hy, radius);
            let fill_cov = (0.5 - d).clamp(0.0, 1.0);
            if fill_cov <= 0.0 {
                continue;
            }
            let idx = ((y * width + x) * 4) as usize;
            let pixel: &mut [u8; 4] = (&mut bgra[idx..idx + 4]).try_into().unwrap();
            blend_over_premul_bgra(
                pixel,
                fill_rgb.0,
                fill_rgb.1,
                fill_rgb.2,
                fill_alpha * fill_cov,
            );
            let border_cov = fill_cov * (d + border_w + 0.5).clamp(0.0, 1.0);
            if border_cov > 0.0 {
                blend_over_premul_bgra(
                    pixel,
                    border_rgb.0,
                    border_rgb.1,
                    border_rgb.2,
                    border_alpha * border_cov,
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_status_emblem(
    bgra: &mut [u8],
    width: u32,
    height: u32,
    cx: f32,
    cy: f32,
    radius: f32,
    s: f32,
    kind: OverlayKind,
) {
    let (acc_r, acc_g, acc_b) = accent_rgb(kind);
    let ring_w = 1.0 * s;
    let x0 = ((cx - radius - 2.0).floor().max(0.0) as u32).min(width);
    let x1 = ((cx + radius + 2.0).ceil().max(0.0) as u32).min(width);
    let y0 = ((cy - radius - 2.0).floor().max(0.0) as u32).min(height);
    let y1 = ((cy + radius + 2.0).ceil().max(0.0) as u32).min(height);

    for y in y0..y1 {
        let py = y as f32 + 0.5;
        for x in x0..x1 {
            let px = x as f32 + 0.5;
            let dx = px - cx;
            let dy = py - cy;
            let dist = dx.hypot(dy);
            let d_circle = dist - radius;
            let circle_cov = (0.5 - d_circle).clamp(0.0, 1.0);
            if circle_cov <= 0.0 {
                continue;
            }

            let idx = ((y * width + x) * 4) as usize;
            let pixel: &mut [u8; 4] = (&mut bgra[idx..idx + 4]).try_into().unwrap();

            // Soft tinted emblem disk + crisp 1px accent ring.
            blend_over_premul_bgra(pixel, acc_r, acc_g, acc_b, 0.16 * circle_cov);
            let ring_cov = circle_cov * (d_circle + ring_w + 0.5).clamp(0.0, 1.0);
            if ring_cov > 0.0 {
                blend_over_premul_bgra(pixel, acc_r, acc_g, acc_b, 0.36 * ring_cov);
            }

            // Anti-aliased SDF icon glyph centered inside the emblem.
            let glyph_d = match kind {
                OverlayKind::ClipSaved => {
                    // Crisp Lucide-proportioned checkmark.
                    let d1 = sdf_segment(
                        px,
                        py,
                        cx - 5.2 * s,
                        cy + 0.4 * s,
                        cx - 1.5 * s,
                        cy + 4.0 * s,
                    );
                    let d2 = sdf_segment(
                        px,
                        py,
                        cx - 1.5 * s,
                        cy + 4.0 * s,
                        cx + 5.6 * s,
                        cy - 3.6 * s,
                    );
                    d1.min(d2) - 1.15 * s
                }
                OverlayKind::BufferStarted => {
                    // Outer ring + filled center record dot.
                    let ring_d = (dist - 5.6 * s).abs() - 0.85 * s;
                    let dot_d = dist - 2.6 * s;
                    ring_d.min(dot_d)
                }
                OverlayKind::BufferPaused => {
                    // Twin rounded vertical pause bars.
                    let left_bar = sdf_segment(
                        px,
                        py,
                        cx - 2.6 * s,
                        cy - 4.0 * s,
                        cx - 2.6 * s,
                        cy + 4.0 * s,
                    ) - 1.15 * s;
                    let right_bar = sdf_segment(
                        px,
                        py,
                        cx + 2.6 * s,
                        cy - 4.0 * s,
                        cx + 2.6 * s,
                        cy + 4.0 * s,
                    ) - 1.15 * s;
                    left_bar.min(right_bar)
                }
                OverlayKind::Error => {
                    // Crisp exclamation stem + lower dot.
                    let stem = sdf_segment(px, py, cx, cy - 4.6 * s, cx, cy + 0.7 * s) - 1.1 * s;
                    let dot = dx.hypot(py - (cy + 4.1 * s)) - 1.25 * s;
                    stem.min(dot)
                }
            };

            let glyph_cov = (0.5 - glyph_d).clamp(0.0, 1.0);
            if glyph_cov > 0.0 {
                blend_over_premul_bgra(pixel, acc_r, acc_g, acc_b, glyph_cov);
            }
        }
    }
}

fn measure_text_ab_glyph(font: &FontRef<'_>, text: &str, px_size: f32) -> f32 {
    let scaled = font.as_scaled(PxScale::from(px_size));
    let mut width = 0.0f32;
    let mut prev = None;
    for ch in text.chars() {
        let id = scaled.glyph_id(ch);
        if let Some(prev_id) = prev {
            width += scaled.kern(prev_id, id);
        }
        width += scaled.h_advance(id);
        prev = Some(id);
    }
    width
}

fn fit_text_ab_glyph(font: &FontRef<'_>, text: &str, px_size: f32, max_width: f32) -> String {
    if text.is_empty() || measure_text_ab_glyph(font, text, px_size) <= max_width {
        return text.to_owned();
    }
    let ellipsis = '…';
    let chars: Vec<char> = text.chars().collect();
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let candidate: String = chars[..mid]
            .iter()
            .copied()
            .chain(std::iter::once(ellipsis))
            .collect();
        if measure_text_ab_glyph(font, &candidate, px_size) <= max_width {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if lo == 0 {
        ellipsis.to_string()
    } else {
        chars[..lo]
            .iter()
            .copied()
            .chain(std::iter::once(ellipsis))
            .collect()
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_text_ab_glyph(
    bgra: &mut [u8],
    width: u32,
    height: u32,
    font: &FontRef<'_>,
    text: &str,
    px_size: f32,
    start_x: f32,
    baseline_y: f32,
    color_rgb: (u8, u8, u8),
    alpha: f32,
) {
    let scale = PxScale::from(px_size);
    let scaled = font.as_scaled(scale);
    let mut caret_x = start_x;
    let mut prev = None;

    for ch in text.chars() {
        let id = scaled.glyph_id(ch);
        if let Some(prev_id) = prev {
            caret_x += scaled.kern(prev_id, id);
        }
        let glyph = id.with_scale_and_position(scale, point(caret_x, baseline_y));
        if let Some(outlined) = font.outline_glyph(glyph) {
            let bounds = outlined.px_bounds();
            let base_x = bounds.min.x.floor() as i32;
            let base_y = bounds.min.y.floor() as i32;
            outlined.draw(|gx, gy, coverage| {
                if coverage <= 0.004 {
                    return;
                }
                let px = base_x + gx as i32;
                let py = base_y + gy as i32;
                if px < 0 || py < 0 || px >= width as i32 || py >= height as i32 {
                    return;
                }
                let idx = ((py as u32 * width + px as u32) * 4) as usize;
                let pixel: &mut [u8; 4] = (&mut bgra[idx..idx + 4]).try_into().unwrap();
                blend_over_premul_bgra(
                    pixel,
                    color_rgb.0,
                    color_rgb.1,
                    color_rgb.2,
                    coverage * alpha,
                );
            });
        }
        caret_x += scaled.h_advance(id);
        prev = Some(id);
    }
}

// ============================================================================
// Cross-Platform Desktop Overlay Dispatcher
// ============================================================================

/// Display a non-blocking desktop HUD notification according to `config`.
///
/// - Respects `config.enabled` (immediate no-op when disabled or inside unit tests).
/// - On **Windows 10/11**: dispatches to the dedicated click-through, non-activating Win32
///   layered topmost HUD thread (`UpdateLayeredWindow` + `SW_SHOWNOACTIVATE`).
/// - On **macOS**: renders a crisp 2x Retina premultiplied BGRA bitmap via
///   [`render_overlay_bitmap`] and displays it in a native floating click-through,
///   non-activating `NSPanel` (`orderFrontRegardless`) above fullscreen games across all Spaces.
/// - On **Linux**: dispatches a non-blocking `notify-send` invocation when available.
pub fn show_desktop_overlay(notification: OverlayNotification, config: &OverlayConfig) {
    if !config.enabled || cfg!(test) {
        return;
    }

    #[cfg(target_os = "windows")]
    {
        windows_hud::dispatch(notification, config.clone());
    }

    #[cfg(target_os = "macos")]
    {
        macos_hud::dispatch(notification, config);
    }

    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        linux_dispatch(notification);
    }
}

/// Immediately hide any currently visible native desktop HUD overlay.
pub fn hide_desktop_overlay() {
    #[cfg(target_os = "macos")]
    if !cfg!(test) {
        macos_hud::hide();
    }
}

#[cfg(target_os = "macos")]
mod macos_hud {
    use cliprs_common::{OverlayConfig, OverlayPosition};

    use super::{render_overlay_bitmap, OverlayNotification};

    /// Crisp 2x Retina backing scale for the native macOS `NSPanel` HUD bitmap.
    const MACOS_HUD_SCALE: f32 = 2.0;

    extern "C" {
        pub(super) fn cliprs_macos_overlay_show(
            bgra_premul: *const u8,
            width_px: u32,
            height_px: u32,
            scale: f32,
            corner: i32,
            duration_ms: u32,
        );
        pub(super) fn cliprs_macos_overlay_hide();
    }

    pub(super) const fn corner_code(position: OverlayPosition) -> i32 {
        match position {
            OverlayPosition::TopRight => 0,
            OverlayPosition::TopLeft => 1,
            OverlayPosition::BottomRight => 2,
            OverlayPosition::BottomLeft => 3,
        }
    }

    pub(super) fn dispatch(notification: OverlayNotification, config: &OverlayConfig) {
        let bmp = render_overlay_bitmap(&notification, 1.0, MACOS_HUD_SCALE);
        let expected_len = (bmp.width as usize)
            .saturating_mul(bmp.height as usize)
            .saturating_mul(4);
        if bmp.bgra.len() != expected_len || bmp.bgra.is_empty() {
            return;
        }
        let corner = corner_code(config.position);
        let duration_ms = config.duration_ms.clamp(500, 10_000);

        // SAFETY: `bmp.bgra` is a valid non-empty buffer of length `width * height * 4`.
        // `cliprs_macos_overlay_show` synchronously copies the pixel bytes before dispatching
        // onto the Cocoa main queue and safely no-ops when no `NSApplication` runloop is active.
        unsafe {
            cliprs_macos_overlay_show(
                bmp.bgra.as_ptr(),
                bmp.width,
                bmp.height,
                MACOS_HUD_SCALE,
                corner,
                duration_ms,
            );
        }
    }

    pub(super) fn hide() {
        // SAFETY: `cliprs_macos_overlay_hide` takes no pointers, safely checks `NSApp`,
        // and dispatches dismissal onto the Cocoa main queue.
        unsafe {
            cliprs_macos_overlay_hide();
        }
    }
}

#[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
fn linux_dispatch(notification: OverlayNotification) {
    use std::process::{Command, Stdio};

    let title = format!("cliprs · {}", notification.title);
    let body = notification.subtitle;
    let _ = std::thread::Builder::new()
        .name("cliprs-linux-notify".to_string())
        .spawn(move || {
            if let Ok(mut child) = Command::new("notify-send")
                .args(["--app-name=cliprs", "--expire-time=2800"])
                .arg(&title)
                .arg(&body)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                let _ = child.wait();
            }
        });
}

// ============================================================================
// Matching In-App egui HUD Overlay State & Painter
// ============================================================================

/// Live state for the matching in-app `egui` corner HUD notification pill.
#[derive(Debug, Default)]
pub struct InAppOverlayState {
    active: Option<ActiveInAppOverlay>,
}

#[derive(Debug, Clone)]
struct ActiveInAppOverlay {
    notification: OverlayNotification,
    position: OverlayPosition,
    duration_ms: u32,
    started_at: Instant,
}

impl InAppOverlayState {
    /// Construct an initially idle in-app HUD overlay state.
    pub fn new() -> Self {
        Self { active: None }
    }

    /// Show `notification` in `config.position` with smooth entrance animation, coalescing
    /// cleanly if an earlier HUD notification is still visible.
    pub fn show(&mut self, notification: OverlayNotification, config: &OverlayConfig) {
        self.show_at(notification, config.position, config.duration_ms);
    }

    /// Show `notification` in an explicit `position` with smooth slide-in -> hold -> fade-out.
    pub fn show_at(
        &mut self,
        notification: OverlayNotification,
        position: OverlayPosition,
        duration_ms: u32,
    ) {
        self.active = Some(ActiveInAppOverlay {
            notification,
            position,
            duration_ms: duration_ms.clamp(500, 10_000),
            started_at: Instant::now(),
        });
    }

    /// Show `notification` already settled at full opacity with ~75% countdown progress remaining
    /// (ideal for deterministic single-frame visual screenshot verification while still animating
    /// smoothly to fade-out during interactive runs).
    pub fn show_settled(
        &mut self,
        notification: OverlayNotification,
        position: OverlayPosition,
        duration_ms: u32,
    ) {
        let clamped_ms = duration_ms.clamp(500, 10_000);
        let backdate = Duration::from_millis(OVERLAY_SLIDE_IN_MS + u64::from(clamped_ms) / 4);
        let started_at = Instant::now()
            .checked_sub(backdate)
            .unwrap_or_else(Instant::now);
        self.active = Some(ActiveInAppOverlay {
            notification,
            position,
            duration_ms: clamped_ms,
            started_at,
        });
    }

    /// Returns `true` while a HUD overlay notification is currently animating on screen.
    pub fn is_active(&self) -> bool {
        self.active.is_some()
    }

    /// Corner position of the currently visible HUD notification, if any.
    pub fn active_position(&self) -> Option<OverlayPosition> {
        self.active.as_ref().map(|a| a.position)
    }

    /// Dismiss any active in-app HUD notification immediately.
    pub fn dismiss(&mut self) {
        self.active = None;
    }
}

/// Paint the active in-app `egui` corner HUD pill inside `ctx.content_rect()`.
pub fn paint_in_app_overlay(ctx: &Context, state: &mut InAppOverlayState) {
    paint_in_app_overlay_in_rect(
        ctx,
        state,
        ctx.content_rect(),
        OVERLAY_MARGIN_PX,
        OVERLAY_MARGIN_PX,
        OVERLAY_MARGIN_PX,
    );
}

/// Paint the active in-app `egui` corner HUD pill bounded cleanly inside `bounds` (e.g. the main
/// canvas rect excluding sidebar and top bar chrome) with matching macOS dark-glass aesthetics,
/// Lucide vector icon emblem, Inter typography, monospace badge, and `2px` animated progress bar.
pub fn paint_in_app_overlay_in_rect(
    ctx: &Context,
    state: &mut InAppOverlayState,
    bounds: Rect,
    side_margin: f32,
    top_margin: f32,
    bottom_margin: f32,
) {
    let Some(active) = state.active.clone() else {
        return;
    };

    let frame = compute_overlay_frame(active.started_at.elapsed(), active.duration_ms);
    if frame.finished {
        state.active = None;
        return;
    }

    // Request crisp ~60fps animation frames ONLY while the overlay is visible.
    ctx.request_repaint_after(Duration::from_millis(16));

    let card_w =
        (OVERLAY_LOGICAL_WIDTH as f32).min((bounds.width() - side_margin * 2.0).max(220.0));
    let card_h = OVERLAY_LOGICAL_HEIGHT as f32;

    let origin_x = match active.position {
        OverlayPosition::TopRight | OverlayPosition::BottomRight => {
            (bounds.right() - card_w - side_margin).max(bounds.left() + side_margin)
        }
        OverlayPosition::TopLeft | OverlayPosition::BottomLeft => bounds.left() + side_margin,
    };
    let origin_y = match active.position {
        OverlayPosition::TopRight | OverlayPosition::TopLeft => {
            bounds.top() + top_margin - frame.slide_offset_px
        }
        OverlayPosition::BottomRight | OverlayPosition::BottomLeft => {
            bounds.bottom() - card_h - bottom_margin + frame.slide_offset_px
        }
    };

    let alpha = frame.alpha.clamp(0.0, 1.0);
    if alpha <= 0.005 {
        return;
    }

    Area::new(Id::unique("cliprs_in_app_hud_overlay"))
        .order(Order::Tooltip)
        .interactable(false)
        .fade_in(false)
        .fixed_pos(Pos2::new(origin_x.round(), origin_y.round()))
        .show(ctx, |ui| {
            let (rect, _) = ui.allocate_exact_size(Vec2::new(card_w, card_h), Sense::hover());
            let painter = ui.painter();

            let bg_fill = Color32::from_rgba_unmultiplied(
                0x15,
                0x17,
                0x1C,
                (240.0 * alpha).round().clamp(0.0, 255.0) as u8,
            );
            let border_col = Color32::from_rgba_unmultiplied(
                255,
                255,
                255,
                (34.0 * alpha).round().clamp(0.0, 255.0) as u8,
            );
            let card_radius = CornerRadius::same(12);

            // 1. Dark glass pill body + 1px translucent hairline border.
            painter.rect(
                rect,
                card_radius,
                bg_fill,
                Stroke::new(1.0, border_col),
                StrokeKind::Inside,
            );

            // 2. Left circular status emblem with Lucide icon.
            let accent = accent_color32(active.notification.kind);
            let emblem_center = Pos2::new(rect.left() + 30.0, rect.top() + 33.0);
            let emblem_bg = Color32::from_rgba_unmultiplied(
                accent.r(),
                accent.g(),
                accent.b(),
                (42.0 * alpha).round().clamp(0.0, 255.0) as u8,
            );
            let emblem_ring = Color32::from_rgba_unmultiplied(
                accent.r(),
                accent.g(),
                accent.b(),
                (94.0 * alpha).round().clamp(0.0, 255.0) as u8,
            );
            painter.circle(
                emblem_center,
                15.5,
                emblem_bg,
                Stroke::new(1.0, emblem_ring),
            );

            let icon = match active.notification.kind {
                OverlayKind::ClipSaved => Icon::Check,
                OverlayKind::BufferStarted => Icon::RecordDot,
                OverlayKind::BufferPaused => Icon::Pause,
                OverlayKind::Error => Icon::AlertCircle,
            };
            let icon_col = scale_alpha(accent, alpha);
            paint_icon(
                painter,
                Rect::from_center_size(emblem_center, Vec2::splat(15.0)),
                icon,
                icon_col,
                1.85,
            );

            // 3. Optional right-aligned monospace badge pill.
            let text_left = rect.left() + 56.0;
            let mut text_right = rect.right() - 14.0;
            if let Some(badge) = active
                .notification
                .badge
                .as_deref()
                .map(str::trim)
                .filter(|b| !b.is_empty())
            {
                let badge_fg = scale_alpha(TEXT_PRIMARY, alpha * 0.96);
                let badge_galley =
                    painter.layout_no_wrap(badge.to_owned(), font_mono(10.5), badge_fg);
                let pill_w = (badge_galley.size().x + 14.0).clamp(28.0, 84.0);
                let pill_h = 22.0;
                let pill_rect = Rect::from_min_size(
                    Pos2::new(
                        rect.right() - 14.0 - pill_w,
                        rect.top() + 33.0 - pill_h * 0.5,
                    ),
                    Vec2::new(pill_w, pill_h),
                );
                let pill_fill = Color32::from_rgba_unmultiplied(
                    BG_CONTROL_HOVER.r(),
                    BG_CONTROL_HOVER.g(),
                    BG_CONTROL_HOVER.b(),
                    (240.0 * alpha).round().clamp(0.0, 255.0) as u8,
                );
                let pill_stroke = scale_alpha(BORDER_HOVER, alpha);
                painter.rect(
                    pill_rect,
                    CORNER_SM,
                    pill_fill,
                    Stroke::new(1.0, pill_stroke),
                    StrokeKind::Inside,
                );
                let badge_clip = pill_rect.shrink2(Vec2::new(4.0, 1.0));
                let bp = painter.with_clip_rect(badge_clip);
                bp.galley(
                    pill_rect.center() - badge_galley.size() * 0.5,
                    badge_galley,
                    badge_fg,
                );
                text_right = (pill_rect.left() - 10.0).max(text_left + 40.0);
            }

            // 4. Title (Inter SemiBold) + Subtitle (Inter Regular), clipped cleanly.
            let text_clip = Rect::from_min_max(
                Pos2::new(text_left, rect.top() + 8.0),
                Pos2::new(text_right, rect.bottom() - 8.0),
            );
            let tp = painter.with_clip_rect(text_clip);

            let title_col = scale_alpha(TEXT_PRIMARY, alpha);
            let title_galley = tp.layout_no_wrap(
                active.notification.title.clone(),
                font_semibold(13.5),
                title_col,
            );
            tp.galley(
                Pos2::new(text_left, rect.top() + 16.0),
                title_galley,
                title_col,
            );

            if !active.notification.subtitle.trim().is_empty() {
                let sub_col = scale_alpha(TEXT_SECONDARY, alpha * 0.96);
                let sub_galley = tp.layout_no_wrap(
                    active.notification.subtitle.clone(),
                    font_regular(11.5),
                    sub_col,
                );
                tp.galley(Pos2::new(text_left, rect.top() + 36.0), sub_galley, sub_col);
            }

            // 5. Sleek 2px animated countdown progress bar nestled cleanly inside the pill base.
            let bar_rect = Rect::from_min_max(
                Pos2::new(rect.left() + 12.0, rect.bottom() - 4.0),
                Pos2::new(rect.right() - 12.0, rect.bottom() - 2.0),
            );
            let track_col = Color32::from_rgba_unmultiplied(
                255,
                255,
                255,
                (18.0 * alpha).round().clamp(0.0, 255.0) as u8,
            );
            painter.rect_filled(bar_rect, CORNER_PILL, track_col);

            if frame.progress > 0.005 {
                let fill_w = (bar_rect.width() * frame.progress).max(2.0);
                let fill_rect = Rect::from_min_size(
                    bar_rect.min,
                    Vec2::new(fill_w.min(bar_rect.width()), bar_rect.height()),
                );
                painter.rect_filled(fill_rect, CORNER_PILL, scale_alpha(accent, alpha * 0.92));
            }
        });
}

#[inline]
fn scale_alpha(color: Color32, factor: f32) -> Color32 {
    let a = (f32::from(color.a()) * factor.clamp(0.0, 1.0))
        .round()
        .clamp(0.0, 255.0) as u8;
    Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), a)
}

// ============================================================================
// Windows 10/11 Native Click-Through Non-Activating Layered HUD Window
// ============================================================================

#[cfg(target_os = "windows")]
mod windows_hud {
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::OnceLock;
    use std::thread;
    use std::time::{Duration, Instant};

    use cliprs_common::OverlayConfig;
    use crossbeam_channel::{bounded, Receiver, RecvTimeoutError, Sender};
    use windows::Win32::Foundation::{
        COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
    };
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, GetDeviceCaps,
        GetMonitorInfoW, MonitorFromWindow, ReleaseDC, SelectObject, AC_SRC_ALPHA, AC_SRC_OVER,
        BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
        LOGPIXELSX, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetForegroundWindow,
        PeekMessageW, RegisterClassExW, SetWindowPos, ShowWindow, TranslateMessage,
        UpdateLayeredWindow, CS_HREDRAW, CS_VREDRAW, HTTRANSPARENT, HWND_TOPMOST, MA_NOACTIVATE,
        MSG, PM_REMOVE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SW_HIDE,
        SW_SHOWNOACTIVATE, ULW_ALPHA, WM_MOUSEACTIVATE, WM_NCHITTEST, WNDCLASSEXW, WS_EX_LAYERED,
        WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    };
    use windows_core::w;

    use super::{
        compute_overlay_frame, compute_overlay_origin, render_overlay_bitmap, OverlayNotification,
        OVERLAY_MARGIN_PX,
    };

    struct HudCommand {
        notification: OverlayNotification,
        config: OverlayConfig,
    }

    struct ActiveHud {
        notification: OverlayNotification,
        config: OverlayConfig,
        work_rect: RECT,
        scale: f32,
        started_at: Instant,
        last_progress_bucket: Option<u32>,
    }

    /// RAII wrapper around a top-down 32-bit BGRA `HBITMAP` selected into a compatible `HDC`.
    struct LayeredDib {
        mem_dc: HDC,
        bitmap: HBITMAP,
        old_obj: HGDIOBJ,
        bits: *mut u8,
        width: u32,
        height: u32,
    }

    impl LayeredDib {
        fn new(screen_dc: HDC, width: u32, height: u32) -> Option<Self> {
            // SAFETY: Standard Win32 GDI creation of a memory DC and top-down 32-bit BGRA DIB
            // section owned exclusively by `LayeredDib` and released cleanly on `Drop`.
            unsafe {
                let mem_dc = CreateCompatibleDC(Some(screen_dc));
                if mem_dc.is_invalid() {
                    return None;
                }

                let bmi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: width as i32,
                        biHeight: -(height as i32), // top-down DIB matching row-major buffer
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };

                let mut raw_bits: *mut c_void = ptr::null_mut();
                let Ok(bitmap) =
                    CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut raw_bits, None, 0)
                else {
                    let _ = DeleteDC(mem_dc);
                    return None;
                };
                if bitmap.is_invalid() || raw_bits.is_null() {
                    if !bitmap.is_invalid() {
                        let _ = DeleteObject(HGDIOBJ(bitmap.0));
                    }
                    let _ = DeleteDC(mem_dc);
                    return None;
                }

                let old_obj = SelectObject(mem_dc, HGDIOBJ(bitmap.0));
                Some(Self {
                    mem_dc,
                    bitmap,
                    old_obj,
                    bits: raw_bits.cast::<u8>(),
                    width,
                    height,
                })
            }
        }

        fn upload_bgra(&mut self, bgra: &[u8]) {
            let expected = (self.width as usize) * (self.height as usize) * 4;
            if bgra.len() != expected {
                return;
            }
            // SAFETY: `self.bits` points to a valid `width * height * 4` byte DIB buffer created
            // by `CreateDIBSection` and stays allocated until `Drop`.
            unsafe {
                ptr::copy_nonoverlapping(bgra.as_ptr(), self.bits, expected);
            }
        }
    }

    impl Drop for LayeredDib {
        fn drop(&mut self) {
            // SAFETY: Restores the original GDI object before deleting the DIB and memory DC.
            unsafe {
                if !self.mem_dc.is_invalid() {
                    if !self.old_obj.is_invalid() {
                        let _ = SelectObject(self.mem_dc, self.old_obj);
                    }
                    if !self.bitmap.is_invalid() {
                        let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
                    }
                    let _ = DeleteDC(self.mem_dc);
                }
            }
        }
    }

    pub fn dispatch(notification: OverlayNotification, config: OverlayConfig) {
        static HUD_TX: OnceLock<Option<Sender<HudCommand>>> = OnceLock::new();
        let tx_opt = HUD_TX.get_or_init(|| {
            let (tx, rx) = bounded::<HudCommand>(16);
            match thread::Builder::new()
                .name("cliprs-hud-overlay".to_string())
                .spawn(move || run_hud_thread(rx))
            {
                Ok(_) => Some(tx),
                Err(err) => {
                    tracing::warn!(error = %err, "failed to spawn Windows HUD overlay thread");
                    None
                }
            }
        });

        if let Some(ref tx) = *tx_opt {
            // Non-blocking enqueue so clip saving never stalls even under rapid bursts.
            let _ = tx.try_send(HudCommand {
                notification,
                config,
            });
        }
    }

    fn run_hud_thread(rx: Receiver<HudCommand>) {
        let Some(hwnd) = create_reusable_hud_window() else {
            tracing::warn!("could not create Win32 layered HUD overlay window");
            return;
        };

        let mut active: Option<ActiveHud> = None;
        let mut cached_dib: Option<LayeredDib> = None;
        let mut is_visible = false;
        let mut needs_topmost = false;

        loop {
            pump_thread_messages();

            if active.is_none() {
                // Zero-CPU idle wait when hidden; wake briefly to drain OS messages cleanly.
                match rx.recv_timeout(Duration::from_millis(250)) {
                    Ok(mut cmd) => {
                        while let Ok(newer) = rx.try_recv() {
                            cmd = newer;
                        }
                        active = Some(start_active_hud(cmd));
                        needs_topmost = true;
                    }
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            } else {
                // Coalesce any newer notification arriving while the current HUD is visible.
                let mut latest: Option<HudCommand> = None;
                while let Ok(cmd) = rx.try_recv() {
                    latest = Some(cmd);
                }
                if let Some(cmd) = latest {
                    active = Some(start_active_hud(cmd));
                    needs_topmost = true;
                }
            }

            let Some(ref mut current) = active else {
                continue;
            };

            let frame =
                compute_overlay_frame(current.started_at.elapsed(), current.config.duration_ms);
            if frame.finished {
                if is_visible {
                    // SAFETY: `hwnd` was created on this thread and remains valid for the loop.
                    unsafe {
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    }
                    is_visible = false;
                }
                cached_dib = None;
                active = None;
                continue;
            }

            // Re-render pixels only when the quantized progress bar width or notification changed.
            let bucket = (frame.progress * 320.0).round() as u32;
            let needs_rerender =
                current.last_progress_bucket != Some(bucket) || cached_dib.is_none();

            // SAFETY: Screen DC acquisition and release follow standard Win32 GDI lifecycle.
            let screen_dc = unsafe { GetDC(None) };
            if screen_dc.is_invalid() {
                thread::sleep(Duration::from_millis(16));
                continue;
            }

            if needs_rerender {
                let bmp =
                    render_overlay_bitmap(&current.notification, frame.progress, current.scale);
                let reuse_ok = cached_dib
                    .as_ref()
                    .is_some_and(|d| d.width == bmp.width && d.height == bmp.height);
                if !reuse_ok {
                    cached_dib = LayeredDib::new(screen_dc, bmp.width, bmp.height);
                }
                if let Some(ref mut dib) = cached_dib {
                    dib.upload_bgra(&bmp.bgra);
                    current.last_progress_bucket = Some(bucket);
                }
            }

            if let Some(ref dib) = cached_dib {
                let margin = (OVERLAY_MARGIN_PX * current.scale).round() as i32;
                let slide_px = (frame.slide_offset_px * current.scale).round() as i32;
                let (dst_x, dst_y) = compute_overlay_origin(
                    current.work_rect.left,
                    current.work_rect.top,
                    current.work_rect.right,
                    current.work_rect.bottom,
                    dib.width as i32,
                    dib.height as i32,
                    current.config.position,
                    margin,
                    slide_px,
                );

                let pt_dst = POINT { x: dst_x, y: dst_y };
                let pt_src = POINT { x: 0, y: 0 };
                let size = SIZE {
                    cx: dib.width as i32,
                    cy: dib.height as i32,
                };
                let frame_alpha = (frame.alpha * 255.0).round().clamp(0.0, 255.0) as u8;
                let blend = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: frame_alpha,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                };

                // SAFETY: `hwnd`, `screen_dc`, and `dib.mem_dc` are valid handles on this thread;
                // `SW_SHOWNOACTIVATE` and `SWP_NOACTIVATE` guarantee zero focus stealing.
                unsafe {
                    let _ = UpdateLayeredWindow(
                        hwnd,
                        Some(screen_dc),
                        Some(&pt_dst),
                        Some(&size),
                        Some(dib.mem_dc),
                        Some(&pt_src),
                        COLORREF(0),
                        Some(&blend),
                        ULW_ALPHA,
                    );
                    if !is_visible {
                        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                        is_visible = true;
                        needs_topmost = true;
                    }
                    if needs_topmost {
                        let _ = SetWindowPos(
                            hwnd,
                            Some(HWND_TOPMOST),
                            0,
                            0,
                            0,
                            0,
                            SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOOWNERZORDER,
                        );
                        needs_topmost = false;
                    }
                }
            }

            // SAFETY: Balances `GetDC(None)` above.
            unsafe {
                let _ = ReleaseDC(None, screen_dc);
            }

            // ~60fps smooth slide/progress/fade cadence while visible.
            thread::sleep(Duration::from_millis(16));
        }

        // Ensure all GDI objects and the reusable layered HUD window are cleanly released on exit.
        drop(cached_dib);
        // SAFETY: `hwnd` was created on this thread and is destroyed once before thread exit.
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }

    fn start_active_hud(cmd: HudCommand) -> ActiveHud {
        let (work_rect, scale) = query_foreground_monitor_and_dpi();
        ActiveHud {
            notification: cmd.notification,
            config: cmd.config,
            work_rect,
            scale,
            started_at: Instant::now(),
            last_progress_bucket: None,
        }
    }

    fn query_foreground_monitor_and_dpi() -> (RECT, f32) {
        // SAFETY: Read-only Win32 monitor & DPI queries.
        unsafe {
            let fg = GetForegroundWindow();
            let hmon = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let work_rect = if GetMonitorInfoW(hmon, &mut mi).as_bool() {
                mi.rcWork
            } else {
                RECT {
                    left: 0,
                    top: 0,
                    right: 1920,
                    bottom: 1080,
                }
            };

            let screen_dc = GetDC(None);
            let dpi = if !screen_dc.is_invalid() {
                let px = GetDeviceCaps(Some(screen_dc), LOGPIXELSX);
                let _ = ReleaseDC(None, screen_dc);
                if px > 0 {
                    px
                } else {
                    96
                }
            } else {
                96
            };

            let scale = (dpi as f32 / 96.0).clamp(1.0, 3.0);
            (work_rect, scale)
        }
    }

    fn create_reusable_hud_window() -> Option<HWND> {
        // SAFETY: Registers a single process-wide window class for the layered HUD and creates
        // one reusable hidden non-activating click-through `WS_POPUP` window on this thread.
        unsafe {
            let module = GetModuleHandleW(None).ok()?;
            let hinstance = HINSTANCE(module.0);
            let class_name = w!("CliprsLayeredHudOverlay");

            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(hud_wnd_proc),
                hInstance: hinstance,
                lpszClassName: class_name,
                ..Default::default()
            };
            // Ignore `0` if the class was already registered in this process.
            let _ = RegisterClassExW(&wc);

            let ex_style = WS_EX_TOPMOST
                | WS_EX_LAYERED
                | WS_EX_TRANSPARENT
                | WS_EX_TOOLWINDOW
                | WS_EX_NOACTIVATE;

            CreateWindowExW(
                ex_style,
                class_name,
                w!("cliprs overlay"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(hinstance),
                None,
            )
            .ok()
        }
    }

    fn pump_thread_messages() {
        let mut msg = MSG::default();
        // SAFETY: Standard non-blocking message drain for the HUD worker thread's window.
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                let _ = DispatchMessageW(&msg);
            }
        }
    }

    unsafe extern "system" fn hud_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            // Double-guarantee 100% click-through & zero focus/activation stealing.
            WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::theme::apply_cliprs_theme;
    use egui::RawInput;

    #[test]
    fn notification_constructors_format_clean_copy() {
        let saved =
            OverlayNotification::clip_saved(Some("Valorant"), 30.0, 14_889_779).with_badge("F8");
        assert_eq!(saved.kind, OverlayKind::ClipSaved);
        assert_eq!(saved.title, "Clip saved");
        assert_eq!(saved.subtitle, "30s · 14.2 MB · Valorant");
        assert_eq!(saved.badge.as_deref(), Some("F8"));

        let untagged = OverlayNotification::clip_saved(None, 15.2, 5_242_880);
        assert_eq!(untagged.subtitle, "15.2s · 5.0 MB");
        assert_eq!(untagged.badge.as_deref(), Some("MP4"));

        let started = OverlayNotification::buffer_state(true);
        assert_eq!(started.kind, OverlayKind::BufferStarted);
        assert_eq!(started.title, "Replay buffer active");

        let paused = OverlayNotification::buffer_state(false);
        assert_eq!(paused.kind, OverlayKind::BufferPaused);
        assert_eq!(paused.title, "Replay buffer paused");

        let err = OverlayNotification::error("Disk full");
        assert_eq!(err.kind, OverlayKind::Error);
        assert_eq!(err.subtitle, "Disk full");

        let uploaded_copied = OverlayNotification::clip_uploaded("Valorant.mp4", true);
        assert_eq!(uploaded_copied.kind, OverlayKind::ClipSaved);
        assert_eq!(uploaded_copied.title, "Uploaded to nest.rip");
        assert_eq!(uploaded_copied.subtitle, "Link copied · Valorant.mp4");
        assert_eq!(uploaded_copied.badge.as_deref(), Some("URL"));

        let uploaded_plain = OverlayNotification::clip_uploaded("Valorant.mp4", false);
        assert_eq!(uploaded_plain.kind, OverlayKind::ClipSaved);
        assert_eq!(uploaded_plain.title, "Uploaded to nest.rip");
        assert_eq!(uploaded_plain.subtitle, "Valorant.mp4");
        assert_eq!(uploaded_plain.badge, None);
    }

    #[test]
    fn rendered_bitmap_respects_dimensions_rounded_corners_and_premultiplied_alpha() {
        let notif =
            OverlayNotification::clip_saved(Some("Valorant"), 30.0, 14_889_779).with_badge("F8");

        for scale in [1.0_f32, 1.5_f32, 2.0_f32] {
            let bmp = render_overlay_bitmap(&notif, 0.72, scale);
            assert_eq!(
                bmp.width,
                (OVERLAY_LOGICAL_WIDTH as f32 * scale).round() as u32
            );
            assert_eq!(
                bmp.height,
                (OVERLAY_LOGICAL_HEIGHT as f32 * scale).round() as u32
            );
            assert_eq!(bmp.bgra.len(), (bmp.width * bmp.height * 4) as usize);

            // Extreme outer corners outside the 12px rounded-rect silhouette must be transparent.
            for (cx, cy) in [
                (0, 0),
                (bmp.width - 1, 0),
                (0, bmp.height - 1),
                (bmp.width - 1, bmp.height - 1),
            ] {
                let idx = ((cy * bmp.width + cx) * 4) as usize;
                assert_eq!(
                    &bmp.bgra[idx..idx + 4],
                    &[0, 0, 0, 0],
                    "corner ({cx},{cy}) at scale {scale} must be fully transparent"
                );
            }

            // Interior center pixel must be non-transparent dark pill surface.
            let center_idx = (((bmp.height / 2) * bmp.width + (bmp.width / 2)) * 4) as usize;
            assert!(
                bmp.bgra[center_idx + 3] >= 230,
                "interior pill pixel must have high opacity"
            );

            // Every single pixel must satisfy Win32 AC_SRC_ALPHA premultiplied invariant:
            // B <= A, G <= A, R <= A.
            let mut lit_text_pixels = 0usize;
            for &[b, g, r, a] in bmp.bgra.as_chunks::<4>().0 {
                assert!(b <= a, "premultiplied B={b} > A={a}");
                assert!(g <= a, "premultiplied G={g} > A={a}");
                assert!(r <= a, "premultiplied R={r} > A={a}");
                if r > 180 && g > 180 && b > 180 && a > 200 {
                    lit_text_pixels += 1;
                }
            }
            assert!(
                lit_text_pixels > 40,
                "expected crisp rasterized text pixels via ab_glyph (got {lit_text_pixels})"
            );
        }
    }

    #[test]
    fn rendered_bitmap_renders_all_overlay_kinds_and_progress_bar_updates() {
        let kinds = [
            OverlayNotification::clip_saved(Some("Counter-Strike 2"), 30.0, 22_020_096)
                .with_badge("Alt+F10"),
            OverlayNotification::buffer_state(true),
            OverlayNotification::buffer_state(false),
            OverlayNotification::error("Encoder queue busy"),
        ];

        for notif in &kinds {
            let full = render_overlay_bitmap(notif, 1.0, 1.0);
            let empty = render_overlay_bitmap(notif, 0.0, 1.0);
            assert_ne!(
                full.bgra, empty.bgra,
                "progress bar at 1.0 vs 0.0 should visually differ for {:?}",
                notif.kind
            );
        }
    }

    #[test]
    fn animation_curve_and_corner_positioning_are_smooth_and_accurate() {
        let f_start = compute_overlay_frame(Duration::from_millis(0), 2800);
        assert!(!f_start.finished);
        assert!(f_start.alpha < 0.01);
        assert!((f_start.slide_offset_px - OVERLAY_SLIDE_OFFSET_PX).abs() < 0.1);
        assert!((f_start.progress - 1.0).abs() < 1e-4);

        let f_mid = compute_overlay_frame(Duration::from_millis(OVERLAY_SLIDE_IN_MS + 1400), 2800);
        assert!(!f_mid.finished);
        assert!((f_mid.alpha - 1.0).abs() < 1e-4);
        assert!(f_mid.slide_offset_px.abs() < 1e-4);
        assert!((f_mid.progress - 0.5).abs() < 0.02);

        let f_exit = compute_overlay_frame(
            Duration::from_millis(OVERLAY_SLIDE_IN_MS + 2800 + 130),
            2800,
        );
        assert!(!f_exit.finished);
        assert!(f_exit.alpha > 0.1 && f_exit.alpha < 0.9);
        assert!(f_exit.progress.abs() < 1e-4);

        let f_done = compute_overlay_frame(
            Duration::from_millis(OVERLAY_SLIDE_IN_MS + 2800 + OVERLAY_FADE_OUT_MS + 50),
            2800,
        );
        assert!(f_done.finished);
        assert!(f_done.alpha.abs() < 1e-4);

        assert_eq!(
            compute_overlay_origin(0, 0, 1920, 1080, 320, 68, OverlayPosition::TopRight, 20, 0),
            (1580, 20)
        );
        assert_eq!(
            compute_overlay_origin(0, 0, 1920, 1080, 320, 68, OverlayPosition::TopLeft, 20, 0),
            (20, 20)
        );
        assert_eq!(
            compute_overlay_origin(
                0,
                0,
                1920,
                1080,
                320,
                68,
                OverlayPosition::BottomRight,
                20,
                0
            ),
            (1580, 992)
        );
        assert_eq!(
            compute_overlay_origin(
                0,
                0,
                1920,
                1080,
                320,
                68,
                OverlayPosition::BottomLeft,
                20,
                0
            ),
            (20, 992)
        );
    }

    #[test]
    fn in_app_egui_overlay_renders_all_corners_headlessly() {
        let ctx = Context::default();
        apply_cliprs_theme(&ctx);

        for pos in [
            OverlayPosition::TopRight,
            OverlayPosition::TopLeft,
            OverlayPosition::BottomRight,
            OverlayPosition::BottomLeft,
        ] {
            let mut state = InAppOverlayState::new();
            state.show_settled(OverlayNotification::sample_clip_saved("F8"), pos, 2800);
            assert!(state.is_active());

            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input.clone(), |ui| {
                paint_in_app_overlay(ui.ctx(), &mut state);
            });
            assert!(
                !output.shapes.is_empty(),
                "in-app overlay at {pos:?} should emit paint geometry"
            );
            output.textures_delta.clear();

            // Also verify main-canvas safe bounds exclude the 200px sidebar and 56px top bar.
            let safe_bounds = Rect::from_min_max(Pos2::new(200.0, 56.0), Pos2::new(1280.0, 800.0));
            let mut safe_out = ctx.run_ui(input, |ui| {
                paint_in_app_overlay_in_rect(
                    ui.ctx(),
                    &mut state,
                    safe_bounds,
                    OVERLAY_MARGIN_PX,
                    12.0,
                    OVERLAY_MARGIN_PX,
                );
            });
            assert!(
                !safe_out.shapes.is_empty(),
                "safe-rect overlay at {pos:?} should emit paint geometry"
            );
            for clipped in &safe_out.shapes {
                let bbox = clipped.shape.visual_bounding_rect();
                if bbox.is_positive() {
                    assert!(
                        bbox.left() >= 200.0 && bbox.top() >= 56.0,
                        "overlay shape {bbox:?} at {pos:?} must stay inside main-canvas safe bounds"
                    );
                }
            }
            safe_out.textures_delta.clear();
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_native_hud_ffi_links_and_safely_noops_without_nsapp_runloop() {
        assert_eq!(macos_hud::corner_code(OverlayPosition::TopRight), 0);
        assert_eq!(macos_hud::corner_code(OverlayPosition::TopLeft), 1);
        assert_eq!(macos_hud::corner_code(OverlayPosition::BottomRight), 2);
        assert_eq!(macos_hud::corner_code(OverlayPosition::BottomLeft), 3);

        let notif = OverlayNotification::clip_saved(Some("Roblox"), 30.0, 14_889_779)
            .with_badge("Ctrl+Shift+S");
        let bmp = render_overlay_bitmap(&notif, 1.0, 2.0);
        assert_eq!(bmp.width, OVERLAY_LOGICAL_WIDTH * 2);
        assert_eq!(bmp.height, OVERLAY_LOGICAL_HEIGHT * 2);

        // SAFETY: Valid pixel buffer + defensive null/zero invocations must cleanly no-op
        // in headless test processes where `NSApp` is not running.
        unsafe {
            macos_hud::cliprs_macos_overlay_show(
                bmp.bgra.as_ptr(),
                bmp.width,
                bmp.height,
                2.0,
                0,
                2800,
            );
            macos_hud::cliprs_macos_overlay_show(std::ptr::null(), 0, 0, 2.0, 0, 2800);
            macos_hud::cliprs_macos_overlay_hide();
        }
    }
}
