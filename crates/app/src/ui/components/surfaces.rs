//! Card surfaces, macOS inset settings groups/rows, thumbnail/video overlay pills,
//! status dots, and destructive confirmation modal dialog.

use std::path::{Path, PathBuf};

use egui::{
    Align, Align2, Area, Color32, Context, CornerRadius, FontId, Frame, Id, InnerResponse, Key,
    Layout, Margin, Order, Painter, Pos2, Rect, RichText, ScrollArea, Sense, Shadow, Stroke,
    StrokeKind, Ui, Vec2,
};

use crate::ui::components::buttons::{destructive_button, primary_button, secondary_button};
use crate::ui::components::controls::text_field;
use crate::ui::components::icons::{paint_icon, Icon};
use crate::ui::theme::{
    font_medium, font_mono, font_regular, font_semibold, format_bitrate_bps, format_bytes,
    format_duration_short, ACCENT, ACCENT_BORDER, ACCENT_SOFT, BG_CARD, BG_INPUT, BG_SURFACE,
    BORDER_DIVIDER, BORDER_HOVER, BORDER_SUBTLE, CORNER_CARD, CORNER_CONTROL, CORNER_SM,
    DESTRUCTIVE, DESTRUCTIVE_BORDER, DESTRUCTIVE_SOFT, IMAGE_OUTLINE, MODAL_BACKDROP, SPACE_1,
    SPACE_2, SPACE_3, SPACE_4, SPACE_5, STATUS_WARNING, STATUS_WARNING_BORDER, STATUS_WARNING_SOFT,
    TEXT_MUTED, TEXT_PRIMARY, TEXT_SECONDARY,
};

/// Inset dark card container (`#15171C`, `12px` radius, `1px` subtle hairline border).
pub fn inset_card<R>(
    ui: &mut Ui,
    padding: f32,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> InnerResponse<R> {
    let pad = padding.round().clamp(0.0, i8::MAX as f32) as i8;
    Frame::NONE
        .fill(BG_SURFACE)
        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
        .corner_radius(CORNER_CARD)
        .inner_margin(Margin::same(pad))
        .shadow(Shadow::NONE)
        .show(ui, add_contents)
}

/// Elevated dark card container (`#1C1F26`, `12px` radius, `1px` subtle hairline border).
pub fn elevated_card<R>(
    ui: &mut Ui,
    padding: f32,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> InnerResponse<R> {
    let pad = padding.round().clamp(0.0, i8::MAX as f32) as i8;
    Frame::NONE
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
        .corner_radius(CORNER_CARD)
        .inner_margin(Margin::same(pad))
        .shadow(Shadow::NONE)
        .show(ui, add_contents)
}

/// macOS-style inset settings group: crisp group header above a rounded `#15171C` card
/// containing vertically stacked rows separated by [`settings_divider`] hairlines.
pub fn settings_group(
    ui: &mut Ui,
    title: &str,
    subtitle: Option<&str>,
    add_rows: impl FnOnce(&mut Ui),
) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 0.0;

        // Group heading above the inset card.
        ui.horizontal(|ui| {
            ui.add_space(SPACE_1);
            ui.label(
                RichText::new(title)
                    .font(font_semibold(17.0))
                    .color(TEXT_PRIMARY),
            );
            if let Some(sub) = subtitle {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.add_space(SPACE_1);
                    ui.label(
                        RichText::new(sub)
                            .font(font_regular(11.5))
                            .color(TEXT_MUTED),
                    );
                });
            }
        });

        ui.add_space(SPACE_2);

        Frame::NONE
            .fill(BG_SURFACE)
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .corner_radius(CORNER_CARD)
            .inner_margin(Margin::symmetric(SPACE_4 as i8, SPACE_1 as i8))
            .shadow(Shadow::NONE)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 0.0;
                add_rows(ui);
            });
    });
}

/// Hairline horizontal divider separating sibling [`settings_row`] entries inside a [`settings_group`].
pub fn settings_divider(ui: &mut Ui) {
    let width = ui.available_width().max(1.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 1.0), Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter().hline(
            rect.left()..=rect.right(),
            rect.center().y,
            Stroke::new(1.0, BORDER_DIVIDER),
        );
    }
}

/// Aligned two-column settings row: left title + optional muted description, right-aligned control,
/// and crisp `10px` vertical breathing room.
pub fn settings_row(
    ui: &mut Ui,
    title: &str,
    description: Option<&str>,
    add_control: impl FnOnce(&mut Ui),
) {
    const ROW_PAD_Y: f32 = 10.0;
    ui.add_space(ROW_PAD_Y);

    let full_w = ui.available_width().max(160.0);
    let title_w = ui
        .painter()
        .layout_no_wrap(title.to_owned(), font_medium(13.0), TEXT_PRIMARY)
        .size()
        .x;
    let desc_w = description.map_or(0.0, |d| {
        ui.painter()
            .layout_no_wrap(d.to_owned(), font_regular(12.0), TEXT_SECONDARY)
            .size()
            .x
    });
    let max_left_w = ((full_w - SPACE_4) * 0.56).max(120.0);
    let left_w = title_w.max(desc_w).min(max_left_w);

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = SPACE_3;

        let label = RichText::new(title)
            .font(font_medium(13.0))
            .color(TEXT_PRIMARY);
        if let Some(desc) = description {
            ui.allocate_ui_with_layout(
                Vec2::new(left_w, 0.0),
                Layout::top_down(Align::Min),
                |ui| {
                    ui.set_max_width(left_w);
                    ui.spacing_mut().item_spacing.y = 3.0;
                    ui.label(label);
                    ui.label(
                        RichText::new(desc)
                            .font(font_regular(12.0))
                            .color(TEXT_SECONDARY),
                    );
                },
            );
        } else {
            ui.label(label);
        }

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            add_control(ui);
        });
    });

    ui.add_space(ROW_PAD_Y);
}

/// Paint a crisp translucent pill badge anchored over a thumbnail or video stage.
///
/// Includes a subtle `1px` pure-white `10%` inset outline (`IMAGE_OUTLINE`) so the pill stays
/// legible over both bright and dark video frames.
pub fn overlay_pill(
    painter: &Painter,
    pos: Pos2,
    anchor: Align2,
    text: &str,
    font: FontId,
    text_color: Color32,
    bg_color: Color32,
) -> Rect {
    let galley = painter.layout_no_wrap(text.to_owned(), font, text_color);
    let pad = Vec2::new(8.0, 3.5);
    let pill_rect = anchor.anchor_size(pos, galley.size() + pad * 2.0);
    painter.rect(
        pill_rect,
        CORNER_SM,
        bg_color,
        Stroke::new(1.0, IMAGE_OUTLINE),
        StrokeKind::Inside,
    );
    painter.galley(pill_rect.center() - galley.size() * 0.5, galley, text_color);
    pill_rect
}

/// Paint a crisp status indicator dot with an optional soft translucent halo.
pub fn status_dot(painter: &Painter, center: Pos2, color: Color32, halo: bool) {
    if halo {
        let halo_color = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 52);
        painter.circle_filled(center, 7.0, halo_color);
    }
    painter.circle_filled(center, 3.5, color);
}

/// Paint a `1px` inset pure-white `10%` outline around content thumbnails and video frames
/// (per `better-ui` image-outline rules — never tinted or accent-colored).
pub fn paint_image_outline(painter: &Painter, rect: Rect, corner_radius: CornerRadius) {
    painter.rect_stroke(
        rect,
        corner_radius,
        Stroke::new(1.0, IMAGE_OUTLINE),
        StrokeKind::Inside,
    );
}

/// Paint a crisp filled 5-point favorite star centered at `center` with outer `radius`.
pub fn paint_star_filled(painter: &Painter, center: Pos2, radius: f32, color: Color32) {
    if !radius.is_finite() || radius <= 0.0 {
        return;
    }
    let inner_r = radius * 0.44;
    let mut pts = Vec::with_capacity(10);
    for i in 0..10 {
        let angle = -std::f32::consts::FRAC_PI_2 + i as f32 * std::f32::consts::PI / 5.0;
        let r = if i % 2 == 0 { radius } else { inner_r };
        pts.push(Pos2::new(
            center.x + angle.cos() * r,
            center.y + angle.sin() * r,
        ));
    }
    painter.add(egui::Shape::convex_polygon(pts, color, Stroke::NONE));
}

/// Centered dimmed-backdrop confirmation modal for recycling a clip from disk.
///
/// Returns:
/// - `Some(true)` if the user clicked **"Delete clip"**
/// - `Some(false)` if the user clicked **"Cancel"**, pressed `Escape`, or clicked the backdrop
/// - `None` while the dialog stays open
pub fn confirm_delete_modal(ctx: &Context, filename: &str) -> Option<bool> {
    confirm_delete_modal_with_favorite(ctx, filename, false)
}

/// Confirmation modal for recycling a clip, with a stronger warning banner and wording when
/// `is_favorite` is `true` so favorited clips are never removed casually.
pub fn confirm_delete_modal_with_favorite(
    ctx: &Context,
    filename: &str,
    is_favorite: bool,
) -> Option<bool> {
    let mut decision: Option<bool> = None;
    let screen = ctx.content_rect();

    if ctx.input(|i| i.key_pressed(Key::Escape)) {
        return Some(false);
    }

    // Dimmed full-screen scrim capturing clicks behind the modal.
    let backdrop_resp = Area::new(Id::unique("cliprs_confirm_delete_backdrop"))
        .order(Order::Foreground)
        .fixed_pos(screen.min)
        .show(ctx, |ui| {
            let (rect, resp) = ui.allocate_exact_size(screen.size(), Sense::click());
            ui.painter()
                .rect_filled(rect, CornerRadius::ZERO, MODAL_BACKDROP);
            resp
        })
        .inner;

    if backdrop_resp.clicked() {
        decision = Some(false);
    }

    // Centered modal card rendered on top of the scrim.
    Area::new(Id::unique("cliprs_confirm_delete_dialog"))
        .order(Order::Tooltip)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            Frame::NONE
                .fill(BG_SURFACE)
                .stroke(Stroke::new(
                    1.0,
                    if is_favorite {
                        DESTRUCTIVE_BORDER
                    } else {
                        BORDER_HOVER
                    },
                ))
                .corner_radius(CORNER_CARD)
                .inner_margin(Margin::same(SPACE_5 as i8))
                .shadow(Shadow::NONE)
                .show(ui, |ui| {
                    ui.set_width(if is_favorite { 392.0 } else { 368.0 });
                    ui.spacing_mut().item_spacing = Vec2::new(SPACE_2, 0.0);

                    // Icon badge + Title
                    ui.horizontal(|ui| {
                        let (badge_rect, _) =
                            ui.allocate_exact_size(Vec2::splat(32.0), Sense::hover());
                        ui.painter().rect(
                            badge_rect,
                            CORNER_CONTROL,
                            DESTRUCTIVE_SOFT,
                            Stroke::new(1.0, DESTRUCTIVE_BORDER),
                            StrokeKind::Inside,
                        );
                        paint_icon(
                            ui.painter(),
                            Rect::from_center_size(badge_rect.center(), Vec2::splat(16.0)),
                            Icon::Trash,
                            DESTRUCTIVE,
                            1.65,
                        );
                        ui.add_space(SPACE_1);
                        ui.label(
                            RichText::new(if is_favorite {
                                "Delete favorite clip?"
                            } else {
                                "Delete clip"
                            })
                            .font(font_semibold(15.5))
                            .color(TEXT_PRIMARY),
                        );
                    });

                    ui.add_space(SPACE_3);

                    if is_favorite {
                        Frame::NONE
                            .fill(STATUS_WARNING_SOFT)
                            .stroke(Stroke::new(1.0, STATUS_WARNING_BORDER))
                            .corner_radius(CORNER_CONTROL)
                            .inner_margin(Margin::symmetric(SPACE_3 as i8, SPACE_2 as i8))
                            .shadow(Shadow::NONE)
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = SPACE_2;
                                    let (sr, _) =
                                        ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
                                    paint_star_filled(ui.painter(), sr.center(), 6.5, STATUS_WARNING);
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(
                                                "This clip is marked as a favorite. Deleting it will remove it from your Favorites.",
                                            )
                                            .font(font_medium(12.0))
                                            .color(STATUS_WARNING),
                                        )
                                        .wrap(),
                                    );
                                });
                            });
                        ui.add_space(SPACE_3);
                    }

                    ui.add(
                        egui::Label::new(
                            RichText::new(filename)
                                .font(font_medium(13.0))
                                .color(TEXT_PRIMARY),
                        )
                        .wrap(),
                    );
                    ui.add_space(SPACE_1);
                    ui.label(
                        RichText::new(if cfg!(windows) {
                            "Move to the Recycle Bin after 8 seconds."
                        } else {
                            "Move to Trash after 8 seconds."
                        })
                        .font(font_regular(12.5))
                        .color(TEXT_SECONDARY),
                    );

                    ui.add_space(SPACE_5);

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = SPACE_2;
                        let delete_label = if is_favorite {
                            "Delete favorite"
                        } else {
                            "Delete clip"
                        };
                        if destructive_button(ui, Some(Icon::Trash), delete_label).clicked() {
                            decision = Some(true);
                        }
                        if secondary_button(ui, None, "Cancel").clicked() {
                            decision = Some(false);
                        }
                    });
                });
        });

    decision
}

/// Centered dimmed-backdrop modal dialog for safely renaming a clip file stem.
///
/// Automatically focuses the filename input on first open. Supports `Enter` to confirm (when
/// `validation_error` is `None`), and `Escape` or backdrop click to cancel.
///
/// Returns:
/// - `Some(true)` if the user confirmed the rename
/// - `Some(false)` if the user cancelled
/// - `None` while the dialog stays open
pub fn rename_clip_modal(
    ctx: &Context,
    stem: &mut String,
    validation_error: Option<&str>,
) -> Option<bool> {
    let mut decision: Option<bool> = None;
    let screen = ctx.content_rect();
    let focus_key = Id::unique("cliprs_rename_modal_focused");

    if ctx.input(|i| i.key_pressed(Key::Escape)) {
        ctx.data_mut(|d| d.insert_temp(focus_key, false));
        return Some(false);
    }

    let backdrop_resp = Area::new(Id::unique("cliprs_rename_clip_backdrop"))
        .order(Order::Foreground)
        .fixed_pos(screen.min)
        .show(ctx, |ui| {
            let (rect, resp) = ui.allocate_exact_size(screen.size(), Sense::click());
            ui.painter()
                .rect_filled(rect, CornerRadius::ZERO, MODAL_BACKDROP);
            resp
        })
        .inner;

    if backdrop_resp.clicked() {
        decision = Some(false);
    }

    let can_confirm = validation_error.is_none() && !stem.trim().is_empty();

    Area::new(Id::unique("cliprs_rename_clip_dialog"))
        .order(Order::Tooltip)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            Frame::NONE
                .fill(BG_SURFACE)
                .stroke(Stroke::new(1.0, BORDER_HOVER))
                .corner_radius(CORNER_CARD)
                .inner_margin(Margin::same(SPACE_5 as i8))
                .shadow(Shadow::NONE)
                .show(ui, |ui| {
                    ui.set_width(384.0);
                    ui.spacing_mut().item_spacing = Vec2::new(SPACE_2, 0.0);

                    // Icon badge + Title
                    ui.horizontal(|ui| {
                        let (badge_rect, _) =
                            ui.allocate_exact_size(Vec2::splat(32.0), Sense::hover());
                        ui.painter().rect(
                            badge_rect,
                            CORNER_CONTROL,
                            ACCENT_SOFT,
                            Stroke::new(1.0, ACCENT_BORDER),
                            StrokeKind::Inside,
                        );
                        paint_icon(
                            ui.painter(),
                            Rect::from_center_size(badge_rect.center(), Vec2::splat(16.0)),
                            Icon::Pencil,
                            ACCENT,
                            1.65,
                        );
                        ui.add_space(SPACE_1);
                        ui.label(
                            RichText::new("Rename clip")
                                .font(font_semibold(15.5))
                                .color(TEXT_PRIMARY),
                        );
                    });

                    ui.add_space(SPACE_3);

                    ui.label(
                        RichText::new("Enter a new clip name (.mp4 is appended automatically).")
                            .font(font_regular(12.5))
                            .color(TEXT_SECONDARY),
                    );

                    ui.add_space(SPACE_3);

                    let field_w = ui.available_width();
                    let input_resp = text_field(ui, stem, "Clip name", field_w, false);

                    let already_focused =
                        ctx.data(|d| d.get_temp::<bool>(focus_key).unwrap_or(false));
                    if !already_focused {
                        input_resp.request_focus();
                        ctx.data_mut(|d| d.insert_temp(focus_key, true));
                    }

                    if can_confirm && ctx.input(|i| i.key_pressed(Key::Enter)) {
                        decision = Some(true);
                    }

                    if let Some(err) = validation_error {
                        ui.add_space(SPACE_2);
                        ui.label(
                            RichText::new(err)
                                .font(font_regular(11.5))
                                .color(DESTRUCTIVE),
                        );
                    }

                    ui.add_space(SPACE_5);

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = SPACE_2;
                        let confirm_resp = ui
                            .add_enabled_ui(can_confirm, |ui| {
                                primary_button(ui, Some(Icon::Check), "Rename")
                            })
                            .inner;
                        if can_confirm && confirm_resp.clicked() {
                            decision = Some(true);
                        }
                        if secondary_button(ui, None, "Cancel").clicked() {
                            decision = Some(false);
                        }
                    });
                });
        });

    if decision.is_some() {
        ctx.data_mut(|d| d.insert_temp(focus_key, false));
    }

    decision
}

// ============================================================================
// Shared Clip Information Modal (#8)
// ============================================================================

/// Technical metadata for one audio track displayed inside [`clip_info_modal`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipInfoAudioTrack {
    pub index: u8,
    pub name: String,
    pub codec: String,
    pub sample_rate_hz: Option<u32>,
    pub channels: Option<u16>,
    pub bitrate_bps: Option<u64>,
}

/// Complete clip metadata snapshot displayed in the shared Clip Information panel.
#[derive(Debug, Clone, PartialEq)]
pub struct ClipInfoData {
    pub filename: String,
    pub game_name: Option<String>,
    pub recorded_at_label: String,
    pub duration_secs: Option<f64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f64>,
    pub video_codec: Option<String>,
    pub container: Option<String>,
    pub average_bitrate_bps: Option<u64>,
    pub file_size_bytes: u64,
    pub file_path: PathBuf,
    pub is_favorite: bool,
    pub audio_tracks: Vec<ClipInfoAudioTrack>,
}

/// Actions emitted by [`clip_info_modal`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipInfoAction {
    /// Copy formatted metadata text (with private paths and usernames redacted by default).
    CopyInfo,
    /// Open the containing folder in the OS file manager selecting the clip.
    OpenFolder,
    /// Close the Clip Information panel.
    Close,
}

/// Infer a human-readable container name (`"MP4"`, `"WebM"`, etc.) from a file path.
pub fn container_label_for_path(path: &Path) -> Option<String> {
    let ext = path.extension()?.to_str()?;
    match ext.to_ascii_lowercase().as_str() {
        "mp4" | "m4v" => Some("MP4".to_string()),
        "webm" => Some("WebM".to_string()),
        "mkv" => Some("MKV".to_string()),
        "mov" => Some("MOV".to_string()),
        other if !other.is_empty() => Some(other.to_ascii_uppercase()),
        _ => None,
    }
}

/// Redact private home directories, usernames, and full folder paths from copied clip metadata.
pub fn redact_private_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let redacted = redact_usernames_in_text(&raw);
    // Split on both POSIX and Windows separators so Windows paths are also redacted on macOS/Linux.
    let file_name = raw
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .map(redact_usernames_in_text)
        .filter(|s| !s.is_empty());
    match file_name {
        Some(name) => format!("[redacted folder]/{name}"),
        None => {
            if redacted.is_empty() {
                "Unavailable".to_string()
            } else {
                "[redacted folder]".to_string()
            }
        }
    }
}

/// Scrub common OS username path segments (`C:\Users\<name>`, `/Users/<name>`, `/home/<name>`)
/// and active environment usernames from free-form text before clipboard export.
pub fn redact_usernames_in_text(input: &str) -> String {
    let mut out = input.to_string();

    // First scrub explicit env-var home directories & usernames (case-insensitive on Windows).
    for var in ["USERPROFILE", "HOME"] {
        if let Ok(val) = std::env::var(var) {
            let trimmed = val.trim();
            if trimmed.len() >= 3 {
                out = replace_ignore_ascii_case(&out, trimmed, "[redacted]");
                let slash_norm = trimmed.replace('\\', "/");
                out = replace_ignore_ascii_case(&out, &slash_norm, "[redacted]");
            }
        }
    }
    for var in ["USERNAME", "USER"] {
        if let Ok(val) = std::env::var(var) {
            let trimmed = val.trim();
            if trimmed.len() >= 3 {
                for (prefix, sep) in [
                    ("/Users/", "/"),
                    ("/home/", "/"),
                    ("\\Users\\", "\\"),
                    ("/users/", "/"),
                ] {
                    let needle = format!("{prefix}{trimmed}{sep}");
                    let replacement = format!("{prefix}[user]{sep}");
                    out = replace_ignore_ascii_case(&out, &needle, &replacement);
                }
            }
        }
    }

    // Scrub generic `/Users/<name>/`, `/home/<name>/`, and `\Users\<name>\` segments.
    for (prefix, sep) in [("/Users/", '/'), ("/home/", '/'), ("\\Users\\", '\\')] {
        out = redact_segment_after_prefix(&out, prefix, sep);
    }

    out
}

fn replace_ignore_ascii_case(haystack: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() {
        return haystack.to_string();
    }
    let hay_lower = haystack.to_ascii_lowercase();
    let needle_lower = needle.to_ascii_lowercase();
    if hay_lower.len() != haystack.len() || needle_lower.len() != needle.len() {
        return haystack.replace(needle, replacement);
    }
    let mut result = String::with_capacity(haystack.len());
    let mut start = 0;
    while let Some(pos) = hay_lower[start..].find(&needle_lower) {
        let abs = start + pos;
        result.push_str(&haystack[start..abs]);
        result.push_str(replacement);
        start = abs + needle.len();
    }
    result.push_str(&haystack[start..]);
    result
}

fn redact_segment_after_prefix(input: &str, prefix: &str, sep: char) -> String {
    let lower = input.to_ascii_lowercase();
    let prefix_lower = prefix.to_ascii_lowercase();
    if lower.len() != input.len() {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0;
    while let Some(rel) = lower[cursor..].find(&prefix_lower) {
        let start = cursor + rel;
        let seg_start = start + prefix.len();
        out.push_str(&input[cursor..seg_start]);
        if let Some(end_rel) = input[seg_start..].find(sep) {
            out.push_str("[user]");
            out.push(sep);
            cursor = seg_start + end_rel + sep.len_utf8();
        } else {
            out.push_str("[user]");
            cursor = input.len();
            break;
        }
    }
    out.push_str(&input[cursor..]);
    out
}

fn format_channels(channels: Option<u16>) -> String {
    match channels {
        Some(1) => "Mono (1 ch)".to_string(),
        Some(2) => "Stereo (2 ch)".to_string(),
        Some(ch) if ch > 0 => format!("{ch} ch"),
        _ => "Unavailable".to_string(),
    }
}

fn format_audio_track_details(track: &ClipInfoAudioTrack) -> String {
    let mut parts = Vec::with_capacity(4);
    if track.codec.trim().is_empty() {
        parts.push("Unavailable".to_string());
    } else {
        parts.push(track.codec.trim().to_string());
    }
    if let Some(sr) = track.sample_rate_hz.filter(|&v| v > 0) {
        if sr % 1000 == 0 {
            parts.push(format!("{} kHz", sr / 1000));
        } else {
            parts.push(format!("{:.1} kHz", f64::from(sr) / 1000.0));
        }
    } else {
        parts.push("Rate unavailable".to_string());
    }
    parts.push(format_channels(track.channels));
    if let Some(br) = track.bitrate_bps.filter(|&v| v > 0) {
        parts.push(format_bitrate_bps(br));
    }
    parts.join(" · ")
}

/// Format clip metadata as clean, shareable plain text.
///
/// When `redact_paths` is `true` (the default for Copy information), private directory paths
/// and usernames are scrubbed so sharing diagnostics/specs never leaks local system details.
pub fn format_clip_info_text(info: &ClipInfoData, redact_paths: bool) -> String {
    let duration = info
        .duration_secs
        .filter(|d| d.is_finite() && *d >= 0.0)
        .map(format_duration_short)
        .unwrap_or_else(|| "Unavailable".to_string());
    let resolution = match (info.width, info.height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => format!("{w} × {h}"),
        _ => "Unavailable".to_string(),
    };
    let fps = info
        .fps
        .filter(|f| f.is_finite() && *f > 0.0)
        .map(|f| {
            if (f - f.round()).abs() < 0.05 {
                format!("{:.0} fps", f.round())
            } else {
                format!("{f:.2} fps")
            }
        })
        .unwrap_or_else(|| "Unavailable".to_string());
    let codec = info
        .video_codec
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Unavailable");
    let container = info
        .container
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Unavailable");
    let bitrate = info
        .average_bitrate_bps
        .filter(|&b| b > 0)
        .map(format_bitrate_bps)
        .unwrap_or_else(|| "Unavailable".to_string());
    let location = if redact_paths {
        redact_private_path(&info.file_path)
    } else {
        info.file_path.display().to_string()
    };
    let filename = if redact_paths {
        redact_usernames_in_text(&info.filename)
    } else {
        info.filename.clone()
    };

    let mut lines = vec![format!("Filename: {filename}")];
    if let Some(game) = info
        .game_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        lines.push(format!("Game: {game}"));
    }
    lines.push(format!("Recorded: {}", info.recorded_at_label));
    lines.push(format!("Duration: {duration}"));
    lines.push(format!("Resolution: {resolution}"));
    lines.push(format!("Frame rate: {fps}"));
    lines.push(format!("Video codec: {codec}"));
    lines.push(format!("Container: {container}"));
    lines.push(format!("Average bitrate: {bitrate}"));
    lines.push(format!("File size: {}", format_bytes(info.file_size_bytes)));
    lines.push(format!("Audio tracks: {}", info.audio_tracks.len()));
    for track in &info.audio_tracks {
        let name = if track.name.trim().is_empty() {
            format!("Track {}", track.index)
        } else {
            track.name.trim().to_string()
        };
        lines.push(format!(
            "  - {} ({name}): {}",
            track.index,
            format_audio_track_details(track)
        ));
    }
    lines.push(format!("File location: {location}"));
    lines.join("\n")
}

fn info_meta_row(ui: &mut Ui, label: &str, value: &str, mono: bool, muted: bool) {
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = SPACE_3;
        ui.allocate_ui_with_layout(
            Vec2::new(124.0, 0.0),
            Layout::left_to_right(Align::Min),
            |ui| {
                ui.set_width(124.0);
                ui.label(
                    RichText::new(label)
                        .font(font_regular(12.0))
                        .color(TEXT_MUTED),
                );
            },
        );
        let font = if mono {
            font_mono(11.5)
        } else {
            font_regular(12.5)
        };
        let color = if muted || value == "Unavailable" {
            TEXT_MUTED
        } else {
            TEXT_PRIMARY
        };
        ui.add(egui::Label::new(RichText::new(value).font(font).color(color)).wrap());
    });
}

/// Centered dimmed-backdrop Clip Information modal shared between Library and Editor.
pub fn clip_info_modal(ctx: &Context, info: &ClipInfoData) -> Option<ClipInfoAction> {
    let mut action: Option<ClipInfoAction> = None;
    let screen = ctx.content_rect();

    if ctx.input(|i| i.key_pressed(Key::Escape)) {
        return Some(ClipInfoAction::Close);
    }

    let backdrop_resp = Area::new(Id::unique("cliprs_clip_info_backdrop"))
        .order(Order::Foreground)
        .fixed_pos(screen.min)
        .show(ctx, |ui| {
            let (rect, resp) = ui.allocate_exact_size(screen.size(), Sense::click());
            ui.painter()
                .rect_filled(rect, CornerRadius::ZERO, MODAL_BACKDROP);
            resp
        })
        .inner;

    if backdrop_resp.clicked() {
        action = Some(ClipInfoAction::Close);
    }

    let modal_width = (screen.width() - 48.0).clamp(320.0, 520.0);
    let max_body_h = (screen.height() - 210.0).clamp(180.0, 480.0);

    Area::new(Id::unique("cliprs_clip_info_dialog"))
        .order(Order::Tooltip)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            Frame::NONE
                .fill(BG_SURFACE)
                .stroke(Stroke::new(1.0, BORDER_HOVER))
                .corner_radius(CORNER_CARD)
                .inner_margin(Margin::same(SPACE_5 as i8))
                .shadow(Shadow::NONE)
                .show(ui, |ui| {
                    ui.set_width(modal_width);
                    ui.set_max_width(modal_width);
                    ui.spacing_mut().item_spacing = Vec2::new(SPACE_2, 0.0);

                    // Header
                    ui.horizontal(|ui| {
                        let (badge_rect, _) =
                            ui.allocate_exact_size(Vec2::splat(32.0), Sense::hover());
                        ui.painter().rect(
                            badge_rect,
                            CORNER_CONTROL,
                            ACCENT_SOFT,
                            Stroke::new(1.0, ACCENT_BORDER),
                            StrokeKind::Inside,
                        );
                        paint_icon(
                            ui.painter(),
                            Rect::from_center_size(badge_rect.center(), Vec2::splat(16.0)),
                            Icon::Info,
                            ACCENT,
                            1.65,
                        );
                        ui.add_space(SPACE_1);
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 1.0;
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("Clip information")
                                        .font(font_semibold(15.5))
                                        .color(TEXT_PRIMARY),
                                );
                                if info.is_favorite {
                                    let (sr, _) =
                                        ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
                                    paint_star_filled(ui.painter(), sr.center(), 6.0, ACCENT);
                                }
                            });
                            ui.label(
                                RichText::new("Read-only metadata from cached clip probe")
                                    .font(font_regular(11.5))
                                    .color(TEXT_MUTED),
                            );
                        });
                    });

                    ui.add_space(SPACE_3);

                    let duration = info
                        .duration_secs
                        .filter(|d| d.is_finite() && *d >= 0.0)
                        .map(format_duration_short)
                        .unwrap_or_else(|| "Unavailable".to_string());
                    let resolution = match (info.width, info.height) {
                        (Some(w), Some(h)) if w > 0 && h > 0 => format!("{w} × {h}"),
                        _ => "Unavailable".to_string(),
                    };
                    let fps = info
                        .fps
                        .filter(|f| f.is_finite() && *f > 0.0)
                        .map(|f| {
                            if (f - f.round()).abs() < 0.05 {
                                format!("{:.0} fps", f.round())
                            } else {
                                format!("{f:.2} fps")
                            }
                        })
                        .unwrap_or_else(|| "Unavailable".to_string());
                    let codec = info
                        .video_codec
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or("Unavailable");
                    let container = info
                        .container
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or("Unavailable");
                    let bitrate = info
                        .average_bitrate_bps
                        .filter(|&b| b > 0)
                        .map(format_bitrate_bps)
                        .unwrap_or_else(|| "Unavailable".to_string());
                    let file_size = format_bytes(info.file_size_bytes);
                    let location = info.file_path.display().to_string();

                    ScrollArea::vertical()
                        .id_salt("clip_info_scroll")
                        .max_height(max_body_h)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.spacing_mut().item_spacing.y = SPACE_2;

                            // General details card
                            Frame::NONE
                                .fill(BG_INPUT)
                                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                                .corner_radius(CORNER_CONTROL)
                                .inner_margin(Margin::same(SPACE_3 as i8))
                                .shadow(Shadow::NONE)
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.spacing_mut().item_spacing.y = 6.0;
                                    info_meta_row(ui, "Filename", &info.filename, false, false);
                                    if let Some(game) = info
                                        .game_name
                                        .as_deref()
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                    {
                                        info_meta_row(ui, "Game", game, false, false);
                                    }
                                    info_meta_row(
                                        ui,
                                        "Recorded",
                                        &info.recorded_at_label,
                                        false,
                                        false,
                                    );
                                    info_meta_row(ui, "Duration", &duration, true, false);
                                    info_meta_row(ui, "Resolution", &resolution, true, false);
                                    info_meta_row(ui, "Frame rate", &fps, true, false);
                                    info_meta_row(ui, "Video codec", codec, true, false);
                                    info_meta_row(ui, "Container", container, true, false);
                                    info_meta_row(ui, "Average bitrate", &bitrate, true, false);
                                    info_meta_row(ui, "File size", &file_size, true, false);
                                    info_meta_row(ui, "File location", &location, true, true);
                                });

                            // Audio tracks section
                            Frame::NONE
                                .fill(BG_INPUT)
                                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                                .corner_radius(CORNER_CONTROL)
                                .inner_margin(Margin::same(SPACE_3 as i8))
                                .shadow(Shadow::NONE)
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.spacing_mut().item_spacing.y = 6.0;
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(format!(
                                                "Audio tracks ({})",
                                                info.audio_tracks.len()
                                            ))
                                            .font(font_medium(12.5))
                                            .color(TEXT_PRIMARY),
                                        );
                                    });
                                    if info.audio_tracks.is_empty() {
                                        ui.label(
                                            RichText::new("No audio tracks detected")
                                                .font(font_regular(12.0))
                                                .color(TEXT_MUTED),
                                        );
                                    } else {
                                        for (i, track) in info.audio_tracks.iter().enumerate() {
                                            if i > 0 {
                                                settings_divider(ui);
                                            }
                                            let track_name = if track.name.trim().is_empty() {
                                                format!("Track {}", track.index)
                                            } else {
                                                track.name.trim().to_string()
                                            };
                                            let detail = format_audio_track_details(track);
                                            ui.vertical(|ui| {
                                                ui.spacing_mut().item_spacing.y = 2.0;
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(format!(
                                                            "{} · {track_name}",
                                                            track.index
                                                        ))
                                                        .font(font_medium(12.0))
                                                        .color(TEXT_PRIMARY),
                                                    )
                                                    .wrap(),
                                                );
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(detail)
                                                            .font(font_mono(11.0))
                                                            .color(TEXT_SECONDARY),
                                                    )
                                                    .wrap(),
                                                );
                                            });
                                        }
                                    }
                                });
                        });

                    ui.add_space(SPACE_4);

                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = SPACE_2;
                        if secondary_button(ui, Some(Icon::Copy), "Copy info")
                            .on_hover_text("Copy clip details (file paths & usernames redacted)")
                            .clicked()
                        {
                            action = Some(ClipInfoAction::CopyInfo);
                        }
                        if secondary_button(ui, Some(Icon::Folder), "Open folder")
                            .on_hover_text("Open containing folder")
                            .clicked()
                        {
                            action = Some(ClipInfoAction::OpenFolder);
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if primary_button(ui, None, "Close").clicked() {
                                action = Some(ClipInfoAction::Close);
                            }
                        });
                    });
                });
        });

    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::theme::apply_cliprs_theme;

    #[test]
    fn redacts_private_paths_and_usernames_by_default_in_copied_clip_info() {
        assert_eq!(
            redact_private_path(Path::new(r"C:\Users\AliceSmith\Videos\cliprs\match.mp4")),
            "[redacted folder]/match.mp4"
        );
        assert_eq!(
            redact_private_path(Path::new("/Users/alice/Movies/cliprs/match.webm")),
            "[redacted folder]/match.webm"
        );
        assert_eq!(
            redact_usernames_in_text(r"C:\Users\AliceSmith\Videos\clip.mp4"),
            r"C:\Users\[user]\Videos\clip.mp4"
        );
        assert_eq!(
            redact_usernames_in_text("/home/alice/Videos/clip.webm"),
            "/home/[user]/Videos/clip.webm"
        );

        let info = ClipInfoData {
            filename: "2026-12-28_19-30-00_Valorant.mp4".to_string(),
            game_name: Some("Valorant".to_string()),
            recorded_at_label: "Dec 28, 2026 19:30".to_string(),
            duration_secs: Some(30.0),
            width: Some(1920),
            height: Some(1080),
            fps: Some(60.0),
            video_codec: Some("H.264".to_string()),
            container: Some("MP4".to_string()),
            average_bitrate_bps: None,
            file_size_bytes: 37_500_000,
            file_path: PathBuf::from(
                r"C:\Users\AliceSmith\Videos\cliprs\2026-12-28_19-30-00_Valorant.mp4",
            ),
            is_favorite: true,
            audio_tracks: vec![ClipInfoAudioTrack {
                index: 1,
                name: "Game / System".to_string(),
                codec: "AAC".to_string(),
                sample_rate_hz: Some(48_000),
                channels: Some(2),
                bitrate_bps: None,
            }],
        };

        let redacted = format_clip_info_text(&info, true);
        assert!(!redacted.contains("AliceSmith"));
        assert!(!redacted.contains("C:\\Users\\"));
        assert!(redacted.contains("[redacted folder]/2026-12-28_19-30-00_Valorant.mp4"));
        assert!(redacted.contains("Average bitrate: Unavailable"));
        assert!(redacted.contains("Game: Valorant"));
        assert!(redacted.contains("AAC · 48 kHz · Stereo (2 ch)"));

        let unredacted = format_clip_info_text(&info, false);
        assert!(unredacted.contains("AliceSmith"));
    }

    #[test]
    fn clip_info_handles_webm_and_missing_fields_cleanly() {
        assert_eq!(
            container_label_for_path(Path::new("a.mp4")).as_deref(),
            Some("MP4")
        );
        assert_eq!(
            container_label_for_path(Path::new("a.webm")).as_deref(),
            Some("WebM")
        );
        assert_eq!(container_label_for_path(Path::new("a")), None);

        let info = ClipInfoData {
            filename: "very_long_filename_without_metadata.webm".to_string(),
            game_name: None,
            recorded_at_label: "Unavailable".to_string(),
            duration_secs: None,
            width: None,
            height: None,
            fps: None,
            video_codec: Some("AV1".to_string()),
            container: Some("WebM".to_string()),
            average_bitrate_bps: None,
            file_size_bytes: 1_048_576,
            file_path: PathBuf::from("/Users/bob/Movies/very_long_filename_without_metadata.webm"),
            is_favorite: false,
            audio_tracks: Vec::new(),
        };
        let text = format_clip_info_text(&info, true);
        assert!(text.contains("Container: WebM"));
        assert!(text.contains("Duration: Unavailable"));
        assert!(text.contains("Resolution: Unavailable"));
        assert!(text.contains("Frame rate: Unavailable"));
        assert!(text.contains("Audio tracks: 0"));
        assert!(!text.contains("/Users/bob"));
        assert!(!text.contains("\nGame:"));
    }

    #[test]
    fn favorite_delete_modal_shows_stronger_warning_wording() {
        let ctx = Context::default();
        apply_cliprs_theme(&ctx);
        let render = |is_favorite: bool| {
            let mut texts = Vec::new();
            for _ in 0..2 {
                let mut out = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(
                            Pos2::ZERO,
                            Vec2::new(1024.0, 700.0),
                        )),
                        ..Default::default()
                    },
                    |ui| {
                        let _ =
                            confirm_delete_modal_with_favorite(ui.ctx(), "ace.mp4", is_favorite);
                    },
                );
                out.textures_delta.clear();
                texts = out
                    .shapes
                    .iter()
                    .filter_map(|s| match &s.shape {
                        egui::Shape::Text(t) => Some(t.galley.text().to_owned()),
                        _ => None,
                    })
                    .collect();
            }
            texts
        };

        let normal_texts = render(false);
        assert!(normal_texts.iter().any(|t| t == "Delete clip"));
        assert!(!normal_texts.iter().any(|t| t.contains("favorite")));

        let fav_texts = render(true);
        assert!(fav_texts.iter().any(|t| t == "Delete favorite clip?"));
        assert!(fav_texts.iter().any(|t| t.contains("marked as a favorite")));
        assert!(fav_texts.iter().any(|t| t == "Delete favorite"));
    }

    #[test]
    fn clip_info_modal_fits_without_overflow_at_small_and_large_viewports() {
        let ctx = Context::default();
        apply_cliprs_theme(&ctx);
        let info = ClipInfoData {
            filename:
                "2026-12-28_19-30-00_Very_Long_Game_Name_With_Many_Words_And_Details_Trim.webm"
                    .to_string(),
            game_name: Some("Counter-Strike 2".to_string()),
            recorded_at_label: "Dec 28, 2026 19:30".to_string(),
            duration_secs: Some(125.4),
            width: Some(3840),
            height: Some(2160),
            fps: Some(59.94),
            video_codec: Some("AV1".to_string()),
            container: Some("WebM".to_string()),
            average_bitrate_bps: Some(18_500_000),
            file_size_bytes: 290_000_000,
            file_path: PathBuf::from(
                r"C:\Users\SomeUser\Videos\cliprs\nested\folder\2026-12-28_19-30-00_Very_Long_Game_Name_With_Many_Words_And_Details_Trim.webm",
            ),
            is_favorite: true,
            audio_tracks: vec![
                ClipInfoAudioTrack {
                    index: 1,
                    name: "Game / System audio".to_string(),
                    codec: "Opus".to_string(),
                    sample_rate_hz: Some(48_000),
                    channels: Some(2),
                    bitrate_bps: Some(192_000),
                },
                ClipInfoAudioTrack {
                    index: 2,
                    name: "Microphone".to_string(),
                    codec: "Opus".to_string(),
                    sample_rate_hz: Some(48_000),
                    channels: Some(1),
                    bitrate_bps: None,
                },
            ],
        };
        for (w, h) in [
            (1024.0, 700.0),
            (1280.0, 800.0),
            (1920.0, 1080.0),
            (2560.0, 1440.0),
        ] {
            let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h));
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    assert_eq!(clip_info_modal(ui.ctx(), &info), None);
                },
            );
            assert!(!out.shapes.is_empty());
            out.textures_delta.clear();
        }
    }
}
