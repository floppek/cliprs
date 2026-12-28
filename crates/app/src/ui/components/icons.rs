//! Crisp bundled Lucide vector icon font renderer for `cliprs`.
//!
//! Renders icons from the embedded `lucide.ttf` (Lucide `lucide-static` v1.93.0, ISC/MIT)
//! via `theme::font_icon(size)` with optical centering inside any target [`Rect`].
//! Preserves the [`paint_icon`] and [`icon_widget`] API signatures across all callers.

use egui::{Color32, Painter, Pos2, Rect, Response, Sense, Ui, Vec2};

use crate::ui::theme::font_icon;

/// All vector icons used across `cliprs`, mapped to verified `lucide.ttf` Unicode codepoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Icon {
    LayoutGrid,
    Film,
    Scissors,
    Settings,
    Sliders,
    SlidersHorizontal,
    Search,
    Folder,
    Copy,
    Trash,
    Sparkles,
    Play,
    Pause,
    SkipBack,
    SkipForward,
    Repeat,
    Volume,
    VolumeMuted,
    Mic,
    MicMuted,
    Headphones,
    Check,
    Close,
    Refresh,
    ChevronDown,
    ChevronLeft,
    RecordDot,
    Stop,
    Keyboard,
    HardDrive,
    Monitor,
    AlertCircle,
    Clapperboard,
    Download,
    ExternalLink,
    RotateCcw,
    Bell,
    Wand,
    Minimize,
    FileDown,
    Upload,
    Link,
    Eye,
    EyeOff,
    LogOut,
    Pencil,
    Info,
    Camera,
    Star,
    Undo,
    Redo,
}

impl Icon {
    /// Complete list of all icon variants (used for cmap verification, smoke tests, and galleries).
    pub const ALL: [Self; 51] = [
        Self::LayoutGrid,
        Self::Film,
        Self::Scissors,
        Self::Settings,
        Self::Sliders,
        Self::SlidersHorizontal,
        Self::Search,
        Self::Folder,
        Self::Copy,
        Self::Trash,
        Self::Sparkles,
        Self::Play,
        Self::Pause,
        Self::SkipBack,
        Self::SkipForward,
        Self::Repeat,
        Self::Volume,
        Self::VolumeMuted,
        Self::Mic,
        Self::MicMuted,
        Self::Headphones,
        Self::Check,
        Self::Close,
        Self::Refresh,
        Self::ChevronDown,
        Self::ChevronLeft,
        Self::RecordDot,
        Self::Stop,
        Self::Keyboard,
        Self::HardDrive,
        Self::Monitor,
        Self::AlertCircle,
        Self::Clapperboard,
        Self::Download,
        Self::ExternalLink,
        Self::RotateCcw,
        Self::Bell,
        Self::Wand,
        Self::Minimize,
        Self::FileDown,
        Self::Upload,
        Self::Link,
        Self::Eye,
        Self::EyeOff,
        Self::LogOut,
        Self::Pencil,
        Self::Info,
        Self::Camera,
        Self::Star,
        Self::Undo,
        Self::Redo,
    ];

    /// Verified Unicode Private Use Area codepoint in bundled `lucide.ttf` (`lucide-static` v1.93.0).
    #[inline]
    pub const fn glyph(self) -> char {
        match self {
            Self::LayoutGrid => '\u{E0FF}',        // layout-grid
            Self::Film => '\u{E0D0}',              // film
            Self::Scissors => '\u{E14E}',          // scissors
            Self::Settings => '\u{E154}',          // settings
            Self::Sliders => '\u{E162}',           // sliders-vertical
            Self::SlidersHorizontal => '\u{E29A}', // sliders-horizontal
            Self::Search => '\u{E151}',            // search
            Self::Folder => '\u{E0D7}',            // folder
            Self::Copy => '\u{E09E}',              // copy
            Self::Trash => '\u{E18E}',             // trash-2
            Self::Sparkles => '\u{E412}',          // sparkles
            Self::Play => '\u{E13C}',              // play
            Self::Pause => '\u{E12E}',             // pause
            Self::SkipBack => '\u{E15F}',          // skip-back
            Self::SkipForward => '\u{E160}',       // skip-forward
            Self::Repeat => '\u{E146}',            // repeat
            Self::Volume => '\u{E1AB}',            // volume-2
            Self::VolumeMuted => '\u{E1AC}',       // volume-x
            Self::Mic => '\u{E118}',               // mic
            Self::MicMuted => '\u{E119}',          // mic-off
            Self::Headphones => '\u{E0F1}',        // headphones
            Self::Check => '\u{E06C}',             // check
            Self::Close => '\u{E1B2}',             // x
            Self::Refresh => '\u{E145}',           // refresh-cw
            Self::ChevronDown => '\u{E06D}',       // chevron-down
            Self::ChevronLeft => '\u{E06E}',       // chevron-left
            Self::RecordDot => '\u{E345}',         // circle-dot
            Self::Stop => '\u{E167}',              // square
            Self::Keyboard => '\u{E284}',          // keyboard
            Self::HardDrive => '\u{E0ED}',         // hard-drive
            Self::Monitor => '\u{E11D}',           // monitor
            Self::AlertCircle => '\u{E077}',       // circle-alert
            Self::Clapperboard => '\u{E29B}',      // clapperboard
            Self::Download => '\u{E0B2}',          // download
            Self::ExternalLink => '\u{E0B9}',      // external-link
            Self::RotateCcw => '\u{E148}',         // rotate-ccw
            Self::Bell => '\u{E059}',              // bell
            Self::Wand => '\u{E357}',              // wand-sparkles
            Self::Minimize => '\u{E11B}',          // minimize-2
            Self::FileDown => '\u{E318}',          // file-down
            Self::Upload => '\u{E091}',            // cloud-upload
            Self::Link => '\u{E102}',              // link
            Self::Eye => '\u{E0BA}',               // eye
            Self::EyeOff => '\u{E0BB}',            // eye-off
            Self::LogOut => '\u{E10E}',            // log-out
            Self::Pencil => '\u{E1F9}',            // pencil
            Self::Info => '\u{E0F9}',              // info
            Self::Camera => '\u{E064}',            // camera
            Self::Star => '\u{E176}',              // star
            Self::Undo => '\u{E2A1}',              // undo-2
            Self::Redo => '\u{E2A0}',              // redo-2
        }
    }

    /// Upstream Lucide icon slug matching `lucide-static` `info.json` / `lucide.css`.
    #[inline]
    pub const fn lucide_name(self) -> &'static str {
        match self {
            Self::LayoutGrid => "layout-grid",
            Self::Film => "film",
            Self::Scissors => "scissors",
            Self::Settings => "settings",
            Self::Sliders => "sliders-vertical",
            Self::SlidersHorizontal => "sliders-horizontal",
            Self::Search => "search",
            Self::Folder => "folder",
            Self::Copy => "copy",
            Self::Trash => "trash-2",
            Self::Sparkles => "sparkles",
            Self::Play => "play",
            Self::Pause => "pause",
            Self::SkipBack => "skip-back",
            Self::SkipForward => "skip-forward",
            Self::Repeat => "repeat",
            Self::Volume => "volume-2",
            Self::VolumeMuted => "volume-x",
            Self::Mic => "mic",
            Self::MicMuted => "mic-off",
            Self::Headphones => "headphones",
            Self::Check => "check",
            Self::Close => "x",
            Self::Refresh => "refresh-cw",
            Self::ChevronDown => "chevron-down",
            Self::ChevronLeft => "chevron-left",
            Self::RecordDot => "circle-dot",
            Self::Stop => "square",
            Self::Keyboard => "keyboard",
            Self::HardDrive => "hard-drive",
            Self::Monitor => "monitor",
            Self::AlertCircle => "circle-alert",
            Self::Clapperboard => "clapperboard",
            Self::Download => "download",
            Self::ExternalLink => "external-link",
            Self::RotateCcw => "rotate-ccw",
            Self::Bell => "bell",
            Self::Wand => "wand-sparkles",
            Self::Minimize => "minimize-2",
            Self::FileDown => "file-down",
            Self::Upload => "cloud-upload",
            Self::Link => "link",
            Self::Eye => "eye",
            Self::EyeOff => "eye-off",
            Self::LogOut => "log-out",
            Self::Pencil => "pencil",
            Self::Info => "info",
            Self::Camera => "camera",
            Self::Star => "star",
            Self::Undo => "undo-2",
            Self::Redo => "redo-2",
        }
    }

    /// Fine optical centering nudge (in pixels) applied after geometric centering.
    #[inline]
    fn optical_offset(self, size: f32) -> Vec2 {
        match self {
            // Right-pointing play triangle reads centered when nudged ~0.5px right at 16px.
            Self::Play => Vec2::new((size * 0.032).clamp(0.35, 0.75), 0.0),
            _ => Vec2::ZERO,
        }
    }
}

/// Allocate a square widget of `size × size` and paint `icon` from the bundled Lucide font.
pub fn icon_widget(ui: &mut Ui, icon: Icon, size: f32, color: Color32) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    if ui.is_rect_visible(rect) {
        let stroke_w = if size >= 18.0 { 1.75 } else { 1.5 };
        paint_icon(ui.painter(), rect, icon, color, stroke_w);
    }
    response
}

/// Paint `icon` optically centered inside `rect` using the bundled Lucide icon font.
///
/// The `_stroke_width` parameter is retained for full signature compatibility with callers;
/// Lucide font outlines already encode balanced uniform stroke weight across all glyphs.
pub fn paint_icon(painter: &Painter, rect: Rect, icon: Icon, color: Color32, _stroke_width: f32) {
    let side = rect.width().min(rect.height());
    if !side.is_finite() || side <= 0.0 {
        return;
    }

    let mut utf8 = [0u8; 4];
    let text = icon.glyph().encode_utf8(&mut utf8);
    let galley = painter.layout_no_wrap(text.to_owned(), font_icon(side), color);

    // Center using the actual rasterized ink bounds when available (falling back to the
    // em-square layout rect) so asymmetrical icons and font-metric padding never drift off-center.
    let anchor = if galley.mesh_bounds.is_positive() {
        galley.mesh_bounds.center().to_vec2()
    } else {
        galley.rect.center().to_vec2()
    };

    let offset = icon.optical_offset(side);
    let pos = Pos2::new(
        rect.center().x - anchor.x + offset.x,
        rect.center().y - anchor.y + offset.y,
    );
    painter.galley(pos, galley, color);
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use egui::{Context, Pos2, RawInput, Rect, Vec2};

    use super::*;
    use crate::ui::theme::{apply_cliprs_theme, build_font_definitions, FONT_LUCIDE_ICONS};

    fn read_u16(data: &[u8], off: usize) -> u16 {
        u16::from_be_bytes([data[off], data[off + 1]])
    }

    fn read_i16(data: &[u8], off: usize) -> i16 {
        i16::from_be_bytes([data[off], data[off + 1]])
    }

    fn read_u32(data: &[u8], off: usize) -> u32 {
        u32::from_be_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
    }

    /// Minimal TrueType SFNT `cmap` (format 4 & format 12) parser to verify every icon codepoint
    /// resolves to a non-zero glyph ID directly in the embedded `lucide.ttf` binary.
    fn parse_ttf_cmap(ttf: &[u8]) -> HashMap<u32, u32> {
        assert!(ttf.len() > 12, "TTF data too short");
        assert_eq!(
            &ttf[..4],
            &[0x00, 0x01, 0x00, 0x00],
            "lucide.ttf must have TrueType SFNT magic 0x00010000"
        );

        let num_tables = usize::from(read_u16(ttf, 4));
        let mut cmap_offset = None;
        for i in 0..num_tables {
            let entry = 12 + i * 16;
            if &ttf[entry..entry + 4] == b"cmap" {
                cmap_offset = Some(read_u32(ttf, entry + 8) as usize);
                break;
            }
        }
        let cmap_off = cmap_offset.expect("lucide.ttf missing cmap table");
        let num_subtables = usize::from(read_u16(ttf, cmap_off + 2));

        let mut map = HashMap::new();
        for i in 0..num_subtables {
            let rec = cmap_off + 4 + i * 8;
            let platform_id = read_u16(ttf, rec);
            let encoding_id = read_u16(ttf, rec + 2);
            let sub_off = cmap_off + read_u32(ttf, rec + 4) as usize;
            let format = read_u16(ttf, sub_off);

            let is_unicode =
                platform_id == 0 || (platform_id == 3 && (encoding_id == 1 || encoding_id == 10));
            if !is_unicode {
                continue;
            }

            if format == 4 {
                let seg_count_x2 = usize::from(read_u16(ttf, sub_off + 6));
                let seg_count = seg_count_x2 / 2;
                let end_codes_off = sub_off + 14;
                let start_codes_off = end_codes_off + seg_count_x2 + 2;
                let id_deltas_off = start_codes_off + seg_count_x2;
                let id_range_off = id_deltas_off + seg_count_x2;

                for seg in 0..seg_count {
                    let start = u32::from(read_u16(ttf, start_codes_off + seg * 2));
                    let end = u32::from(read_u16(ttf, end_codes_off + seg * 2));
                    if start == 0xFFFF && end == 0xFFFF {
                        continue;
                    }
                    let delta = i32::from(read_i16(ttf, id_deltas_off + seg * 2));
                    let range_off = usize::from(read_u16(ttf, id_range_off + seg * 2));

                    for cp in start..=end {
                        let gid = if range_off == 0 {
                            ((cp as i32 + delta) & 0xFFFF) as u32
                        } else {
                            let idx_off =
                                id_range_off + seg * 2 + range_off + ((cp - start) as usize) * 2;
                            let raw = u32::from(read_u16(ttf, idx_off));
                            if raw == 0 {
                                0
                            } else {
                                ((raw as i32 + delta) & 0xFFFF) as u32
                            }
                        };
                        if gid != 0 {
                            map.insert(cp, gid);
                        }
                    }
                }
            } else if format == 12 {
                let num_groups = read_u32(ttf, sub_off + 12) as usize;
                for g in 0..num_groups {
                    let grp = sub_off + 16 + g * 12;
                    let start_cp = read_u32(ttf, grp);
                    let end_cp = read_u32(ttf, grp + 4);
                    let start_gid = read_u32(ttf, grp + 8);
                    for cp in start_cp..=end_cp {
                        let gid = start_gid + (cp - start_cp);
                        if gid != 0 {
                            map.insert(cp, gid);
                        }
                    }
                }
            }
        }
        map
    }

    #[test]
    fn every_icon_variant_maps_to_non_zero_glyph_in_lucide_ttf_cmap() {
        let cmap = parse_ttf_cmap(FONT_LUCIDE_ICONS);
        assert!(
            cmap.len() > 1_000,
            "expected full Lucide font cmap, got {} entries",
            cmap.len()
        );

        let mut seen_codepoints = HashSet::new();
        let mut seen_gids = HashSet::new();
        for icon in Icon::ALL {
            let cp = u32::from(icon.glyph());
            assert!(
                seen_codepoints.insert(cp),
                "duplicate codepoint U+{cp:04X} on Icon::{icon:?} ({})",
                icon.lucide_name()
            );
            let gid = cmap.get(&cp).copied().unwrap_or(0);
            assert!(
                gid > 0,
                "Icon::{icon:?} ({}) codepoint U+{cp:04X} missing from lucide.ttf cmap!",
                icon.lucide_name()
            );
            assert!(
                seen_gids.insert(gid),
                "duplicate glyph ID {gid} on Icon::{icon:?} ({})",
                icon.lucide_name()
            );
        }
    }

    #[test]
    fn every_icon_variant_rasterizes_via_epaint_without_missing_boxes() {
        let defs = build_font_definitions();
        let mut fonts = egui::epaint::Fonts::new(egui::epaint::text::TextOptions::default(), defs);
        let fid = font_icon(16.0);

        for icon in Icon::ALL {
            let mut buf = [0u8; 4];
            let s = icon.glyph().encode_utf8(&mut buf);
            assert!(
                fonts.has_glyphs(&fid, s),
                "epaint missing Lucide glyph for Icon::{icon:?} ({}, U+{:04X})",
                icon.lucide_name(),
                u32::from(icon.glyph())
            );
        }

        // Verify headless paint_icon renders every icon cleanly with positive ink bounds.
        let ctx = Context::default();
        apply_cliprs_theme(&ctx);
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 240.0))),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                for icon in Icon::ALL {
                    let mut buf = [0u8; 4];
                    let s = icon.glyph().encode_utf8(&mut buf);
                    let galley =
                        ui.painter()
                            .layout_no_wrap(s.to_owned(), font_icon(16.0), Color32::WHITE);
                    assert!(
                        galley.mesh_bounds.is_positive(),
                        "Icon::{icon:?} ({}) produced empty mesh_bounds: {:?}",
                        icon.lucide_name(),
                        galley.mesh_bounds
                    );
                    icon_widget(ui, icon, 16.0, Color32::WHITE);
                }

                // Degenerate zero-sized rects must be a safe no-op.
                paint_icon(
                    ui.painter(),
                    Rect::from_min_size(Pos2::ZERO, Vec2::ZERO),
                    Icon::Settings,
                    Color32::WHITE,
                    1.5,
                );
            });
        });
        assert!(!output.shapes.is_empty());
        assert!(Icon::Play.optical_offset(16.0).x > 0.0);
        assert_eq!(Icon::Settings.optical_offset(16.0), Vec2::ZERO);
        output.textures_delta.clear();
    }
}
