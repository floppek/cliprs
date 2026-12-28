//! Reusable macOS-inspired custom UI component library for `cliprs`.
//!
//! All widgets paint directly against the design tokens in [`crate::ui::theme`] with zero
//! stock `egui` boilerplate chrome.

pub mod buttons;
pub mod controls;
pub mod icons;
pub mod surfaces;
pub mod timeline;

pub use buttons::{
    destructive_button, ghost_button, icon_button, primary_button, primary_button_with_hotkey,
    secondary_button,
};
pub(crate) use controls::start_rebind;
pub use controls::{
    cancel_hotkey_recording, dropdown_select, egui_key_to_hotkey_string, hotkey_badge,
    hotkey_recorder, is_recording_hotkey, password_field, search_input, segmented_control,
    sleek_slider, text_field, toggle_switch,
};
pub use icons::{icon_widget, paint_icon, Icon};
pub use surfaces::{
    clip_info_modal, confirm_delete_modal, confirm_delete_modal_with_favorite,
    container_label_for_path, elevated_card, format_clip_info_text, inset_card, overlay_pill,
    paint_image_outline, paint_star_filled, redact_private_path, redact_usernames_in_text,
    rename_clip_modal, settings_divider, settings_group, settings_row, status_dot, ClipInfoAction,
    ClipInfoAudioTrack, ClipInfoData,
};
pub use timeline::{
    timeline_scrubber, TimelineDragMode, TimelineOutput, TimelineState, DEFAULT_MIN_TRIM_SPAN_SECS,
};

#[cfg(test)]
mod tests {
    use egui::{Align2, Context, Pos2, RawInput, Rect, Vec2};

    use super::*;
    use crate::ui::theme::{
        apply_cliprs_theme, font_mono, OVERLAY_PILL_BG, STATUS_LIVE, TEXT_PRIMARY,
    };

    #[test]
    fn headless_smoke_renders_all_icons_and_components_without_panics() {
        let ctx = Context::default();
        apply_cliprs_theme(&ctx);

        let mut toggle = true;
        let mut seg = 60u32;
        let mut slider_val = 75.0f32;
        let mut selected_opt = "auto".to_string();
        let options = vec![
            ("auto".to_string(), "Automatic (Recommended)".to_string()),
            ("nvenc".to_string(), "NVIDIA NVENC".to_string()),
        ];
        let mut query = "valorant".to_string();
        let mut field = "F8".to_string();
        let mut secret = "super_secret_token".to_string();
        let mut revealed = false;
        let mut playhead = 4.5f64;
        let mut trim_in = 2.0f64;
        let mut trim_out = 10.0f64;
        let mut drag_mode = TimelineDragMode::None;

        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1180.0, 740.0))),
            ..Default::default()
        };

        let mut output = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                // Icons
                ui.horizontal_wrapped(|ui| {
                    for icon in Icon::ALL {
                        icon_widget(ui, icon, 16.0, TEXT_PRIMARY);
                    }
                });

                // Buttons
                let _ = primary_button(ui, Some(Icon::RecordDot), "Save Clip");
                let _ = primary_button_with_hotkey(ui, Some(Icon::RecordDot), "Save Clip", "F8");
                let _ = secondary_button(ui, Some(Icon::Folder), "Open Folder");
                let _ = ghost_button(ui, Some(Icon::Refresh), "Refresh");
                let _ = destructive_button(ui, Some(Icon::Trash), "Delete clip");
                let _ = icon_button(ui, Icon::Copy, "Copy clip to clipboard", false, false);
                let _ = icon_button(ui, Icon::Trash, "Delete clip", false, true);

                // Controls
                let _ = toggle_switch(ui, &mut toggle);
                let _ =
                    segmented_control(ui, "fps_seg", &mut seg, &[(30, "30 fps"), (60, "60 fps")]);
                let _ = sleek_slider(ui, "vol_slider", &mut slider_val, 0.0..=200.0, 140.0);
                let _ = dropdown_select(
                    ui,
                    "enc_drop",
                    &mut selected_opt,
                    "Automatic (Recommended)",
                    &options,
                    200.0,
                );
                let _ = search_input(ui, &mut query, "Search clips…", 220.0);
                let _ = hotkey_badge(ui, "Alt+F9");
                let _ = hotkey_recorder(ui, "test_hk_rec", &mut field, true, 148.0);
                let _ = text_field(ui, &mut field, "F8", 140.0, true);
                let _ = password_field(ui, &mut secret, "Client Secret", 220.0, &mut revealed);

                // Surfaces
                inset_card(ui, 16.0, |ui| {
                    ui.label("Inset");
                });
                elevated_card(ui, 12.0, |ui| {
                    ui.label("Elevated");
                });
                settings_group(ui, "Replay Buffer", Some("0 B/s disk I/O"), |ui| {
                    settings_row(
                        ui,
                        "Auto-detect games",
                        Some("Capture fullscreen windows"),
                        |ui| {
                            let _ = toggle_switch(ui, &mut toggle);
                        },
                    );
                    settings_divider(ui);
                    settings_row(ui, "Frame rate", None, |ui| {
                        let _ = segmented_control(
                            ui,
                            "fps_row",
                            &mut seg,
                            &[(30, "30 fps"), (60, "60 fps")],
                        );
                    });
                });

                let pill_rect = overlay_pill(
                    ui.painter(),
                    Pos2::new(40.0, 40.0),
                    Align2::LEFT_TOP,
                    "0:30",
                    font_mono(11.0),
                    TEXT_PRIMARY,
                    OVERLAY_PILL_BG,
                );
                assert!(pill_rect.width() > 20.0);
                status_dot(ui.painter(), Pos2::new(16.0, 16.0), STATUS_LIVE, true);

                // Timeline
                let tl_out = timeline_scrubber(
                    ui,
                    TimelineState {
                        id_salt: "test_tl",
                        duration_secs: 15.0,
                        playhead_secs: &mut playhead,
                        trim_in_secs: &mut trim_in,
                        trim_out_secs: &mut trim_out,
                        keyframes_secs: &[0.0, 2.0, 4.0, 6.0, 8.0, 10.0, 12.0, 14.0],
                        snap_in_to_keyframe: true,
                        min_span_secs: DEFAULT_MIN_TRIM_SPAN_SECS,
                        drag_mode: &mut drag_mode,
                    },
                );
                assert!(!tl_out.trim_changed);
            });

            // Modals
            assert_eq!(confirm_delete_modal(ui.ctx(), "clip_01.mp4"), None);
            assert_eq!(
                confirm_delete_modal_with_favorite(ui.ctx(), "clip_01.mp4", true),
                None
            );
            let mut rename_stem = "clip_01".to_string();
            assert_eq!(rename_clip_modal(ui.ctx(), &mut rename_stem, None), None);
            let sample_info = ClipInfoData {
                filename: "clip_01.mp4".to_string(),
                game_name: Some("Valorant".to_string()),
                recorded_at_label: "Dec 28, 2026 19:30".to_string(),
                duration_secs: Some(30.0),
                width: Some(1920),
                height: Some(1080),
                fps: Some(60.0),
                video_codec: Some("H.264".to_string()),
                container: Some("MP4".to_string()),
                average_bitrate_bps: Some(10_000_000),
                file_size_bytes: 37_500_000,
                file_path: std::path::PathBuf::from(
                    "C:\\Users\\alice\\Videos\\cliprs\\clip_01.mp4",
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
            assert_eq!(clip_info_modal(ui.ctx(), &sample_info), None);
        });

        assert!(
            !output.shapes.is_empty(),
            "headless smoke render should emit geometry shapes"
        );
        output.textures_delta.clear();
    }
}
