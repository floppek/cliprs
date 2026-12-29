//! macOS System Settings-inspired configuration view wired to live hotkey validation, GPU encoder
//! enumeration, WASAPI/OS audio endpoint discovery, folder picking, Windows autostart, and TOML
//! persistence.

use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};

use cliprs_audio::{enumerate_audio_devices, AudioDeviceInfo, AudioDeviceList};
use cliprs_capture::{enumerate_displays, DisplayDescriptor};
use cliprs_common::{
    storage::{self, CacheCleanupReport, CacheClearScope, StorageUsageReport},
    AppConfig, AudioTrackSettings, CaptureTarget, EditorCompressionPreset, EditorExportMode,
    EditorPreferences, EncoderPreference, HotkeyConfig, NestripAuthMode, NestripConfig,
    NestripServer, OverlayConfig, OverlayPosition, QualityPreset, ResolutionPreset,
    StorageEstimate, VideoCodec,
};
use cliprs_encoder::{available_encoders, EncoderDescriptor};
use egui::{
    Align, Color32, CornerRadius, FontId, Frame, Layout, Margin, Painter, Pos2, Rect, RichText,
    ScrollArea, Sense, Shadow, Stroke, StrokeKind, Ui, UiBuilder, Vec2,
};

use crate::hotkey::{parse_hotkey, DEFAULT_SAVE_CLIP_HOTKEY, SUGGESTED_OPEN_LATEST_HOTKEY};
use crate::nestrip::{NestripCredentials, NestripFileStats, NestripFolder};
use crate::platform::{copy_text_to_clipboard, open_folder_selecting, open_url_in_browser};
#[cfg(target_os = "windows")]
use crate::platform::{is_start_with_windows_enabled, set_start_with_windows};
use crate::ui::components::{self, Icon};
use crate::ui::theme::{
    font_medium, font_mono, font_regular, font_semibold, format_bytes, ACCENT, BG_CONTROL,
    BG_INPUT, BG_SURFACE, BORDER_SUBTLE, CORNER_CARD, CORNER_CONTROL, CORNER_PILL, CORNER_SM,
    DESTRUCTIVE, DESTRUCTIVE_BORDER, DESTRUCTIVE_SOFT, SPACE_1, SPACE_2, SPACE_3, SPACE_4, SPACE_6,
    STATUS_LIVE, STATUS_WARNING, STATUS_WARNING_BORDER, STATUS_WARNING_SOFT, TEXT_MUTED,
    TEXT_PRIMARY, TEXT_SECONDARY,
};

const TOP_BAR_HEIGHT: f32 = 80.0;
const STICKY_SAVE_BAR_HEIGHT: f32 = 54.0;
const MAX_SETTINGS_WIDTH: f32 = 760.0;
const SLIDER_WIDTH: f32 = 168.0;
const VALUE_READOUT_WIDTH: f32 = 60.0;
const HOTKEY_FIELD_WIDTH: f32 = 148.0;
const HOTKEY_CLEAR_SLOT_WIDTH: f32 = 24.0;
const HOTKEY_STATUS_SLOT_WIDTH: f32 = 34.0;
const AUDIO_SUBROW_INDENT: f32 = 24.0;

/// Live `nest.rip` account and folder state displayed inside the Cloud Upload settings card.
#[derive(Debug, Clone, Default)]
pub struct NestripUiStatus {
    pub connected: bool,
    pub connecting: bool,
    pub verifying: bool,
    pub loading_folders: bool,
    pub username: Option<String>,
    pub stats: Option<NestripFileStats>,
    pub folders: Vec<NestripFolder>,
    pub last_error: Option<String>,
}

/// Lightweight general preferences that apply and persist immediately without restarting the
/// live capture or encoding pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneralPreferencesPatch {
    pub start_minimized: bool,
    pub close_to_tray: bool,
    pub play_save_chime: bool,
    pub copy_path_on_save: bool,
    pub overlay: OverlayConfig,
}

/// Result returned from [`SettingsView::show`] when the user applies changes or toggles live state.
#[derive(Clone)]
pub enum SettingsAction {
    ApplyConfig(Box<AppConfig>),
    ApplyHotkeys(HotkeyConfig),
    ApplyGeneralPreferences(GeneralPreferencesPatch),
    ApplyEditorPreferences(EditorPreferences),
    ApplyRetentionPolicy(storage::RetentionPolicy),
    RunRetentionCleanup,
    CacheCleared(CacheClearScope),
    RebuildLibraryMetadata,
    SaveNestripSecrets {
        client_secret: String,
        api_key: String,
    },
    NestripConnectOAuth {
        config: NestripConfig,
        client_secret: String,
    },
    NestripCancelOAuth,
    NestripVerifyApiKey {
        config: NestripConfig,
        api_key: String,
    },
    NestripRefreshAccount,
    NestripDisconnect,
    AutostartUpdated(bool),
    PreviewOverlay(OverlayPosition),
    RestartForUpdate,
    ToastSuccess(String),
    ToastError(String),
}

impl fmt::Debug for SettingsAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redact = |s: &str| {
            if s.is_empty() {
                "<empty>"
            } else {
                "[REDACTED]"
            }
        };
        match self {
            Self::ApplyConfig(cfg) => f.debug_tuple("ApplyConfig").field(cfg).finish(),
            Self::ApplyHotkeys(hk) => f.debug_tuple("ApplyHotkeys").field(hk).finish(),
            Self::ApplyGeneralPreferences(prefs) => f
                .debug_tuple("ApplyGeneralPreferences")
                .field(prefs)
                .finish(),
            Self::ApplyEditorPreferences(prefs) => f
                .debug_tuple("ApplyEditorPreferences")
                .field(prefs)
                .finish(),
            Self::ApplyRetentionPolicy(policy) => {
                f.debug_tuple("ApplyRetentionPolicy").field(policy).finish()
            }
            Self::RunRetentionCleanup => f.write_str("RunRetentionCleanup"),
            Self::CacheCleared(scope) => f.debug_tuple("CacheCleared").field(scope).finish(),
            Self::RebuildLibraryMetadata => f.write_str("RebuildLibraryMetadata"),
            Self::SaveNestripSecrets {
                client_secret,
                api_key,
            } => f
                .debug_struct("SaveNestripSecrets")
                .field("client_secret", &redact(client_secret))
                .field("api_key", &redact(api_key))
                .finish(),
            Self::NestripConnectOAuth {
                config,
                client_secret,
            } => f
                .debug_struct("NestripConnectOAuth")
                .field("config", config)
                .field("client_secret", &redact(client_secret))
                .finish(),
            Self::NestripCancelOAuth => f.write_str("NestripCancelOAuth"),
            Self::NestripVerifyApiKey { config, api_key } => f
                .debug_struct("NestripVerifyApiKey")
                .field("config", config)
                .field("api_key", &redact(api_key))
                .finish(),
            Self::NestripRefreshAccount => f.write_str("NestripRefreshAccount"),
            Self::NestripDisconnect => f.write_str("NestripDisconnect"),
            Self::AutostartUpdated(v) => f.debug_tuple("AutostartUpdated").field(v).finish(),
            Self::PreviewOverlay(pos) => f.debug_tuple("PreviewOverlay").field(pos).finish(),
            Self::RestartForUpdate => f.write_str("RestartForUpdate"),
            Self::ToastSuccess(msg) => f.debug_tuple("ToastSuccess").field(msg).finish(),
            Self::ToastError(msg) => f.debug_tuple("ToastError").field(msg).finish(),
        }
    }
}

/// Validation status for a single hotkey input box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeyValidation {
    Valid,
    Unbound,
    Invalid(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Section {
    General,
    Capture,
    Audio,
    Hotkeys,
    Storage,
    Sharing,
    About,
}

const SECTIONS: [(Section, &str); 7] = [
    (Section::General, "General"),
    (Section::Capture, "Capture"),
    (Section::Audio, "Audio"),
    (Section::Hotkeys, "Hotkeys"),
    (Section::Storage, "Storage"),
    (Section::Sharing, "Sharing"),
    (Section::About, "About"),
];

pub struct SettingsView {
    section: Section,
    draft: AppConfig,
    output_dir_text: String,
    screenshots_dir_text: String,
    disk: DiskStatus,
    cache_manager: CacheManagerState,
    pub(super) unavailable_keys: Vec<String>,
    voice_chat_processes_text: String,
    game_allowlist_text: String,
    displays: Vec<DisplayDescriptor>,
    audio_devices: AudioDeviceList,
    audio_enum_error: Option<String>,
    encoders_h264: Vec<EncoderDescriptor>,
    encoders_hevc: Vec<EncoderDescriptor>,
    encoders_av1: Vec<EncoderDescriptor>,

    nestrip_client_secret: String,
    saved_nestrip_client_secret: String,
    nestrip_api_key: String,
    saved_nestrip_api_key: String,
    reveal_client_secret: bool,
    reveal_api_key: bool,
    update_state: crate::updates::UpdateCheckState,
    update_rx: Option<crossbeam_channel::Receiver<crate::updates::UpdateCheckState>>,
    update_download: Option<crate::updates::UpdateDownloadHandle>,
    diag_bundle_rx: Option<
        crossbeam_channel::Receiver<
            std::result::Result<crate::logging::DiagnosticBundleReport, String>,
        >,
    >,
    hardware_loaded: bool,
}

impl SettingsView {
    /// Initialize settings draft from the active [`AppConfig`].
    ///
    /// Hardware/encoder/audio enumeration is deferred until the Settings tab is actually opened
    /// so opening Cliprs on Library never loads Media Foundation encoder driver DLLs prematurely.
    pub fn new(active_config: &AppConfig) -> Self {
        #[cfg_attr(not(target_os = "windows"), allow(unused_mut))]
        let mut draft = active_config.clone();
        #[cfg(target_os = "windows")]
        {
            draft.start_with_windows = is_start_with_windows_enabled();
        }
        let output_dir_text = draft.output_dir.to_string_lossy().into_owned();
        let screenshots_dir_text = draft
            .screenshots_dir
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let voice_chat_processes_text =
            format_process_name_list(&draft.audio.voice_chat.process_names);
        let game_allowlist_text = format_process_name_list(&draft.capture.game_process_allowlist);
        Self {
            section: Section::General,
            draft,
            output_dir_text,
            screenshots_dir_text,
            disk: Default::default(),
            cache_manager: CacheManagerState::default(),
            unavailable_keys: Vec::new(),
            voice_chat_processes_text,
            game_allowlist_text,
            displays: Vec::new(),
            audio_devices: AudioDeviceList::default(),
            audio_enum_error: None,
            encoders_h264: Vec::new(),
            encoders_hevc: Vec::new(),
            encoders_av1: Vec::new(),

            nestrip_client_secret: String::new(),
            saved_nestrip_client_secret: String::new(),
            nestrip_api_key: String::new(),
            saved_nestrip_api_key: String::new(),
            reveal_client_secret: false,
            reveal_api_key: false,
            update_state: crate::updates::UpdateCheckState::Idle,
            update_rx: None,
            update_download: None,
            diag_bundle_rx: None,
            hardware_loaded: false,
        }
    }

    /// Synchronize editable `nest.rip` secret inputs with the persisted credentials store.
    pub fn sync_nestrip_credentials(&mut self, creds: &NestripCredentials) {
        self.nestrip_client_secret = creds.client_secret.clone();
        self.saved_nestrip_client_secret = creds.client_secret.clone();
        self.nestrip_api_key = creds.api_key.clone();
        self.saved_nestrip_api_key = creds.api_key.clone();
    }

    /// Synchronize only the `nest.rip` config section without discarding unrelated draft edits.
    pub fn sync_nestrip_config(&mut self, cfg: &NestripConfig) {
        self.draft.nestrip = cfg.clone();
    }

    /// Synchronize only the hotkeys section (e.g. after instant live apply or OS rollback) without
    /// discarding unrelated draft edits.
    pub fn sync_favorites(&mut self, config: &AppConfig) {
        self.draft.favorites.clone_from(&config.favorites);
    }

    pub fn sync_hotkeys(&mut self, hotkeys: &HotkeyConfig) {
        self.draft.hotkeys = hotkeys.clone();
    }

    /// Synchronize remembered editor preferences without discarding unrelated draft edits.
    pub fn sync_editor_preferences(&mut self, prefs: &EditorPreferences) {
        self.draft.editor = prefs.clone();
    }

    /// Synchronize the optional screenshots destination directory without discarding other edits.
    pub fn sync_screenshots_dir(&mut self, dir: Option<PathBuf>) {
        self.screenshots_dir_text = dir
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.draft.screenshots_dir = dir;
    }

    /// Mark the asynchronous Storage & Cache scan stale so it refreshes next time Storage is shown.
    pub fn refresh_storage_usage(&mut self) {
        self.cache_manager.mark_stale();
    }

    /// Synchronize the draft's microphone mute state when toggled externally via global hotkey.
    pub fn sync_mic_muted(&mut self, muted: bool) {
        self.draft.audio.microphone.muted = muted;
    }

    /// Reset editable draft fields back to `active_config`.
    pub fn reset_from(&mut self, active_config: &AppConfig) {
        self.draft = active_config.clone();
        #[cfg(target_os = "windows")]
        {
            self.draft.start_with_windows = is_start_with_windows_enabled();
        }
        self.output_dir_text = self.draft.output_dir.to_string_lossy().into_owned();
        self.screenshots_dir_text = self
            .draft
            .screenshots_dir
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.voice_chat_processes_text =
            format_process_name_list(&self.draft.audio.voice_chat.process_names);
        self.game_allowlist_text =
            format_process_name_list(&self.draft.capture.game_process_allowlist);
        self.nestrip_client_secret = self.saved_nestrip_client_secret.clone();
        self.nestrip_api_key = self.saved_nestrip_api_key.clone();
    }

    /// Alias for [`Self::reset_from`] synchronizing the draft state from the active config.
    pub fn sync_from_config(&mut self, active_config: &AppConfig) {
        self.reset_from(active_config);
    }

    /// Refresh OS audio endpoints and available video encoders.
    pub fn refresh_hardware(&mut self) {
        self.hardware_loaded = true;
        match enumerate_audio_devices() {
            Ok(list) => {
                self.audio_devices = list;
                self.audio_enum_error = None;
            }
            Err(err) => {
                self.audio_enum_error = Some(err.to_string());
            }
        }
        self.displays = enumerate_displays();
        self.encoders_h264 = available_encoders(VideoCodec::H264);
        self.encoders_hevc = available_encoders(VideoCodec::Hevc);
        self.encoders_av1 = available_encoders(VideoCodec::Av1);
    }

    fn current_codec_encoders(&self) -> &[EncoderDescriptor] {
        match self.draft.encoder.codec {
            VideoCodec::H264 => &self.encoders_h264,
            VideoCodec::Hevc => &self.encoders_hevc,
            VideoCodec::Av1 => &self.encoders_av1,
        }
    }

    pub(super) fn open_sharing(&mut self) {
        self.section = Section::Sharing;
    }
    pub fn show(
        &mut self,
        ui: &mut Ui,
        active_config: &AppConfig,
        config_path: &Path,
        nestrip_status: &NestripUiStatus,
    ) -> Vec<SettingsAction> {
        if !self.hardware_loaded {
            self.refresh_hardware();
        }
        let mut actions = Vec::new();

        // Keep PathBuf & process lists synced from text fields before validation/dirty check.
        self.draft.output_dir = PathBuf::from(self.output_dir_text.trim());
        let trimmed_shots = self.screenshots_dir_text.trim();
        self.draft.screenshots_dir = if trimmed_shots.is_empty() {
            None
        } else {
            Some(PathBuf::from(trimmed_shots))
        };
        self.draft.audio.voice_chat.process_names =
            parse_process_name_list(&self.voice_chat_processes_text);
        self.draft.capture.game_process_allowlist =
            parse_process_name_list(&self.game_allowlist_text);

        let validation_err = validate_settings_draft(&self.draft).err();
        let config_dirty = &self.draft != active_config;
        let secrets_dirty = self.nestrip_client_secret != self.saved_nestrip_client_secret
            || self.nestrip_api_key != self.saved_nestrip_api_key;
        let is_dirty = config_dirty || secrets_dirty;

        let show_sticky_bar = is_dirty || validation_err.is_some();

        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing = Vec2::ZERO;
            let side_pad = ((ui.available_width() - MAX_SETTINGS_WIDTH) * 0.5).max(SPACE_6);
            let width = ui.available_width() - 2.0 * side_pad;
            ui.horizontal_top(|ui| {
                ui.add_space(side_pad);
                ui.allocate_ui_with_layout(
                    Vec2::new(width, TOP_BAR_HEIGHT),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.label(RichText::new("Settings").font(font_semibold(22.0)));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if components::segmented_control(
                                ui,
                                "settings_sections",
                                &mut self.section,
                                &SECTIONS,
                            ) {
                                components::cancel_hotkey_recording(ui.ctx());
                            }
                        });
                    },
                );
            });

            let scroll_max_h = if show_sticky_bar {
                (ui.available_height() - STICKY_SAVE_BAR_HEIGHT).max(120.0)
            } else {
                ui.available_height().max(120.0)
            };

            ScrollArea::vertical()
                .id_salt(("settings_scroll_area", self.section))
                .max_height(scroll_max_h)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let avail_w = ui.available_width();
                    let col_w = (avail_w - SPACE_6 * 2.0).clamp(320.0, MAX_SETTINGS_WIDTH);
                    let side_pad = ((avail_w - col_w) * 0.5).max(SPACE_6);

                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        ui.add_space(side_pad);

                        ui.allocate_ui_with_layout(
                            Vec2::new(col_w, 0.0),
                            Layout::top_down(Align::Min),
                            |ui| {
                                ui.set_width(col_w);
                                ui.spacing_mut().item_spacing.y = 0.0;

                                match self.section {
                                    Section::General => {
                                        self.render_general_group(ui, &mut actions);
                                        ui.add_space(SPACE_6);
                                        self.render_editor_preferences_group(ui, &mut actions);
                                    }
                                    Section::Capture => self.render_capture_encoder_group(ui),
                                    Section::Audio => self.render_audio_tracks_group(ui),
                                    Section::Hotkeys => self.render_hotkeys_group(ui, &mut actions),
                                    Section::Storage => {
                                        self.render_storage_group(ui, active_config, &mut actions)
                                    }
                                    Section::Sharing => self.render_cloud_upload_group(
                                        ui,
                                        nestrip_status,
                                        &mut actions,
                                    ),
                                    Section::About => {
                                        self.render_about_diagnostics_group(ui, &mut actions);
                                        ui.add_space(SPACE_4);
                                        ui.horizontal(|ui| {
                                            ui.label(crate::ui::theme::text_secondary(
                                                "Configuration",
                                            ));
                                            render_truncated_mono_path(
                                                ui,
                                                &config_path.display().to_string(),
                                                ui.available_width(),
                                            );
                                        });
                                    }
                                }
                            },
                        );
                    });
                    ui.add_space(SPACE_6 + SPACE_2);
                });

            if show_sticky_bar {
                self.render_sticky_save_bar(
                    ui,
                    active_config,
                    config_dirty,
                    secrets_dirty,
                    validation_err.as_deref(),
                    &mut actions,
                );
            }
        });

        actions
    }

    fn render_sticky_save_bar(
        &mut self,
        ui: &mut Ui,
        active_config: &AppConfig,
        config_dirty: bool,
        secrets_dirty: bool,
        validation_err: Option<&str>,
        actions: &mut Vec<SettingsAction>,
    ) {
        let full_w = ui.available_width().max(320.0);
        let (bar_rect, _) =
            ui.allocate_exact_size(Vec2::new(full_w, STICKY_SAVE_BAR_HEIGHT), Sense::hover());

        if ui.is_rect_visible(bar_rect) {
            let painter = ui.painter();
            painter.rect_filled(bar_rect, CornerRadius::ZERO, BG_SURFACE);
            painter.hline(
                bar_rect.left()..=bar_rect.right(),
                bar_rect.top() + 0.5,
                Stroke::new(1.0, STATUS_WARNING_BORDER),
            );
        }

        let col_w = (full_w - SPACE_6 * 2.0).clamp(280.0, MAX_SETTINGS_WIDTH);
        let side_pad = ((full_w - col_w) * 0.5).max(SPACE_6);
        let inner_rect = Rect::from_min_max(
            Pos2::new(bar_rect.left() + side_pad, bar_rect.top()),
            Pos2::new(
                (bar_rect.right() - side_pad).max(bar_rect.left() + side_pad + 80.0),
                bar_rect.bottom(),
            ),
        );

        ui.scope_builder(
            UiBuilder::new()
                .max_rect(inner_rect)
                .layout(Layout::right_to_left(Align::Center)),
            |ui| {
                ui.spacing_mut().item_spacing.x = SPACE_2;

                if ui
                    .add_enabled_ui(validation_err.is_none(), |ui| {
                        components::primary_button(ui, Some(Icon::Check), "Save & Apply")
                    })
                    .inner
                    .on_hover_text("Save pending settings to config.toml and apply immediately")
                    .clicked()
                {
                    if secrets_dirty {
                        actions.push(SettingsAction::SaveNestripSecrets {
                            client_secret: self.nestrip_client_secret.clone(),
                            api_key: self.nestrip_api_key.clone(),
                        });
                    }
                    if config_dirty {
                        actions.push(SettingsAction::ApplyConfig(Box::new(self.draft.clone())));
                    }
                }

                if components::ghost_button(ui, None, "Revert")
                    .on_hover_text("Discard unsaved changes")
                    .clicked()
                {
                    self.reset_from(active_config);
                }

                let left_rect = ui.available_rect_before_wrap();
                ui.scope_builder(
                    UiBuilder::new()
                        .max_rect(left_rect)
                        .layout(Layout::left_to_right(Align::Center)),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = SPACE_2;
                        if let Some(err) = validation_err {
                            render_validation_error_pill(ui, err, ui.available_width());
                            return;
                        }
                        let (dot_rect, _) =
                            ui.allocate_exact_size(Vec2::new(12.0, 16.0), Sense::hover());
                        components::status_dot(
                            ui.painter(),
                            dot_rect.center(),
                            STATUS_WARNING,
                            true,
                        );
                        ui.label(
                            RichText::new("You have unsaved changes")
                                .font(font_medium(13.0))
                                .color(TEXT_PRIMARY),
                        );
                    },
                );
            },
        );
    }

    fn render_general_group(&mut self, ui: &mut Ui, actions: &mut Vec<SettingsAction>) {
        let mut prefs_changed = false;
        components::settings_group(ui, "General", None, |ui| {
            components::settings_row(
                ui,
                "Replay buffer",
                Some(if self.draft.uses_portal() {
                    "Games only lets you pick a game window manually."
                } else {
                    "Games only stops capture when you switch away."
                }),
                |ui| {
                    let _ = components::segmented_control(
                        ui,
                        "replay_mode",
                        &mut self.draft.clip_everything,
                        &[(false, "Games only"), (true, "Clip everything")],
                    );
                },
            );
            components::settings_divider(ui);

            components::settings_row(ui, "Include mouse cursor", None, |ui| {
                let _ = components::toggle_switch(ui, &mut self.draft.capture.capture_cursor);
            });
            components::settings_divider(ui);

            #[cfg(target_os = "windows")]
            {
                let autostart_desc = "Launch cliprs silently when you sign in";
                components::settings_row(ui, "Start with Windows", Some(autostart_desc), |ui| {
                    if components::toggle_switch(ui, &mut self.draft.start_with_windows).changed() {
                        match set_start_with_windows(self.draft.start_with_windows) {
                            Ok(()) => {
                                actions.push(SettingsAction::AutostartUpdated(
                                    self.draft.start_with_windows,
                                ));
                            }
                            Err(err) => {
                                self.draft.start_with_windows = is_start_with_windows_enabled();
                                actions.push(SettingsAction::ToastError(format!(
                                    "Failed to update Windows autostart: {err}"
                                )));
                            }
                        }
                    }
                });
                components::settings_divider(ui);
            }
            #[cfg(not(target_os = "linux"))]
            {
                components::settings_row(ui, "Start minimized", None, |ui| {
                    if components::toggle_switch(ui, &mut self.draft.start_minimized).changed() {
                        prefs_changed = true;
                    }
                });
                components::settings_divider(ui);

                components::settings_row(ui, "Keep recording when the window closes", None, |ui| {
                    if components::toggle_switch(ui, &mut self.draft.close_to_tray).changed() {
                        prefs_changed = true;
                    }
                });
                components::settings_divider(ui);
            }
            components::settings_row(ui, "Play a sound after saving", None, |ui| {
                if components::toggle_switch(ui, &mut self.draft.play_save_chime).changed() {
                    prefs_changed = true;
                }
            });
            components::settings_divider(ui);

            components::settings_row(ui, "Copy saved clips automatically", None, |ui| {
                if components::toggle_switch(ui, &mut self.draft.copy_path_on_save).changed() {
                    prefs_changed = true;
                }
            });
            components::settings_divider(ui);

            components::settings_row(ui, "Show a notification after saving", None, |ui| {
                if components::toggle_switch(ui, &mut self.draft.overlay.enabled).changed() {
                    prefs_changed = true;
                }
            });
            if self.draft.overlay.enabled {
                components::settings_divider(ui);
                components::settings_row(ui, "Notification position", None, |ui| {
                    ui.spacing_mut().item_spacing.x = SPACE_2;
                    if components::secondary_button(ui, Some(Icon::Bell), "Preview")
                        .on_hover_text("Preview the live \"Clip saved\" HUD overlay in this corner")
                        .clicked()
                    {
                        actions.push(SettingsAction::PreviewOverlay(self.draft.overlay.position));
                    }
                    if components::segmented_control(
                        ui,
                        "settings_overlay_position",
                        &mut self.draft.overlay.position,
                        &[
                            (OverlayPosition::TopRight, "Top-right"),
                            (OverlayPosition::TopLeft, "Top-left"),
                            (OverlayPosition::BottomRight, "Bottom-right"),
                            (OverlayPosition::BottomLeft, "Bottom-left"),
                        ],
                    ) {
                        prefs_changed = true;
                    }
                });
            }
        });

        if prefs_changed {
            actions.push(SettingsAction::ApplyGeneralPreferences(
                GeneralPreferencesPatch {
                    start_minimized: self.draft.start_minimized,
                    close_to_tray: self.draft.close_to_tray,
                    play_save_chime: self.draft.play_save_chime,
                    copy_path_on_save: self.draft.copy_path_on_save,
                    overlay: self.draft.overlay.clone(),
                },
            ));
        }
    }

    fn render_editor_preferences_group(&mut self, ui: &mut Ui, actions: &mut Vec<SettingsAction>) {
        let mut editor_changed = false;
        let mut reset_editor = false;

        settings_group_with_action(
            ui,
            "Editor",
            |ui| {
                if components::ghost_button(ui, Some(Icon::RotateCcw), "Reset editor preferences")
                    .on_hover_text(
                        "Restore default export mode, compression preset, snapping, loop, and preview volume without restarting recording",
                    )
                    .clicked()
                {
                    reset_editor = true;
                }
            },
            |ui| {
                components::settings_row(
                    ui,
                    "Preferred export mode",
                    Some("Default trim/export behavior when opening a clip"),
                    |ui| {
                        let options: Vec<(EditorExportMode, &str)> = vec![
                            (EditorExportMode::Lossless, "Lossless"),
                            (EditorExportMode::Precise, "Precise"),
                            (EditorExportMode::Compress, "Compress"),
                        ];
                        if components::segmented_control(
                            ui,
                            "settings_editor_export_mode",
                            &mut self.draft.editor.export_mode,
                            &options,
                        ) {
                            editor_changed = true;
                        }
                    },
                );
                components::settings_divider(ui);

                let custom_desc = self
                    .draft
                    .editor
                    .custom_target_mb
                    .map(|mb| format!("Default target size (custom override: {mb:.1} MB)"));
                components::settings_row(
                    ui,
                    "Compression preset",
                    Some(
                        custom_desc
                            .as_deref()
                            .unwrap_or("Default target file size for quick compression"),
                    ),
                    |ui| {
                        let options: Vec<(EditorCompressionPreset, &str)> = vec![
                            (EditorCompressionPreset::DiscordFree, "9.5 MB"),
                            (EditorCompressionPreset::Target25Mb, "25 MB"),
                            (EditorCompressionPreset::DiscordNitro, "48 MB"),
                        ];
                        if components::segmented_control(
                            ui,
                            "settings_editor_compression_preset",
                            &mut self.draft.editor.compression_preset,
                            &options,
                        ) {
                            self.draft.editor.custom_target_mb = None;
                            editor_changed = true;
                        }
                    },
                );
                components::settings_divider(ui);

                components::settings_row(
                    ui,
                    "Keyframe snapping",
                    Some("Snap trim start handles to nearby IDR keyframes"),
                    |ui| {
                        if components::toggle_switch(ui, &mut self.draft.editor.keyframe_snapping)
                            .changed()
                        {
                            editor_changed = true;
                        }
                    },
                );
                components::settings_divider(ui);

                components::settings_row(
                    ui,
                    "Loop selection",
                    Some("Automatically wrap playback between trim handles"),
                    |ui| {
                        if components::toggle_switch(ui, &mut self.draft.editor.loop_selection)
                            .changed()
                        {
                            editor_changed = true;
                        }
                    },
                );
                components::settings_divider(ui);

                components::settings_row(
                    ui,
                    "Preview master volume",
                    Some("Playback gain in the built-in clip editor (0–200%)"),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = SPACE_2;
                        let vol_pct = self.draft.editor.preview_volume_pct.round() as u32;
                        render_mono_readout(ui, &format!("{vol_pct}%"), TEXT_PRIMARY);
                        let mut val = self.draft.editor.preview_volume_pct.clamp(0.0, 200.0);
                        let resp = components::sleek_slider(
                            ui,
                            "settings_editor_preview_volume",
                            &mut val,
                            0.0..=200.0,
                            SLIDER_WIDTH,
                        );
                        if resp.changed() {
                            self.draft.editor.preview_volume_pct = val.round().clamp(0.0, 200.0);
                        }
                        if resp.drag_stopped() || (resp.changed() && !resp.dragged()) {
                            editor_changed = true;
                        }
                    },
                );
            },
        );

        if reset_editor {
            self.draft.editor.reset();
            editor_changed = true;
        }
        if editor_changed && self.draft.editor.validate().is_ok() {
            actions.push(SettingsAction::ApplyEditorPreferences(
                self.draft.editor.clone(),
            ));
        }
    }

    fn render_capture_encoder_group(&mut self, ui: &mut Ui) {
        let estimate = self.draft.storage_estimate();
        let est_ram_mib = estimate.ram_mib;
        let exceeds_cap = estimate.exceeds_ram_cap;
        let memory_desc = if exceeds_cap {
            format!("Hard RAM limit for replay buffer (est. {est_ram_mib:.1} MB · exceeds cap)")
        } else {
            format!("Hard RAM limit for replay buffer (est. {est_ram_mib:.1} MB)")
        };

        let detected = self.current_codec_encoders();
        let pref_options = available_encoder_preferences(detected, self.draft.encoder.preference);
        let encoder_dropdown_options: Vec<(EncoderPreference, String)> = pref_options
            .into_iter()
            .map(|pref| (pref, encoder_preference_label(pref, detected)))
            .collect();
        let selected_encoder_label =
            encoder_preference_label(self.draft.encoder.preference, detected);
        let encoding_warning = software_encoding_warning(
            self.draft.encoder.codec,
            self.draft.encoder.preference,
            detected,
        );

        let mut rescan_displays_requested = false;
        let mut target_options: Vec<(CaptureTarget, String)> = Vec::new();
        target_options.push((CaptureTarget::AutoGame, "Automatic display".to_string()));
        if self.displays.is_empty() {
            target_options.push((
                CaptureTarget::PrimaryMonitor,
                "Display 1 (Primary)".to_string(),
            ));
        } else {
            for disp in &self.displays {
                let target = if disp.is_primary {
                    CaptureTarget::PrimaryMonitor
                } else {
                    CaptureTarget::MonitorIndex(disp.index)
                };
                target_options.push((target, disp.label()));
            }
        }
        if let CaptureTarget::WindowHwnd(hwnd) = self.draft.capture.target {
            target_options.push((
                CaptureTarget::WindowHwnd(hwnd),
                format!("Locked window (0x{hwnd:x})"),
            ));
        } else if matches!(self.draft.capture.target, CaptureTarget::MonitorIndex(idx) if !self.displays.iter().any(|d| d.index == idx))
        {
            if let CaptureTarget::MonitorIndex(idx) = self.draft.capture.target {
                target_options.push((
                    CaptureTarget::MonitorIndex(idx),
                    format!("Display {}", idx + 1),
                ));
            }
        }
        if self.draft.capture.target == CaptureTarget::TestPattern {
            target_options.push((
                CaptureTarget::TestPattern,
                "Test pattern (synthetic)".to_string(),
            ));
        }
        let selected_target_label = target_options
            .iter()
            .find(|(t, _)| t == &self.draft.capture.target)
            .map(|(_, l)| l.clone())
            .unwrap_or_else(|| "Automatic display".to_string());

        settings_group_with_action(
            ui,
            "Capture & Encoder",
            |ui| {
                if components::ghost_button(ui, Some(Icon::Refresh), "Rescan")
                    .on_hover_text("Refresh attached displays and available hardware encoders")
                    .clicked()
                {
                    rescan_displays_requested = true;
                }
            },
            |ui| {
                if !self.draft.uses_portal() {
                    // 0. Capture source (Auto-detect game vs explicit display)
                    components::settings_row(
                        ui,
                        "Capture source",
                        Some("Choose which display to record"),
                        |ui| {
                            let drop_w = ui.available_width().clamp(180.0, 290.0);

                            let _ = components::dropdown_select(
                                ui,
                                "settings_capture_source",
                                &mut self.draft.capture.target,
                                &selected_target_label,
                                &target_options,
                                drop_w,
                            );
                        },
                    );
                    components::settings_divider(ui);

                    // 0b. Custom game allowlist (comma-separated executables/app names)
                    components::settings_row(
                        ui,
                        "Game allowlist",
                        Some("Add unrecognized games by app name or .exe, separated by commas"),
                        |ui| {
                            let field_w = ui.available_width().clamp(180.0, 290.0);
                            let _ = components::text_field(
                                ui,
                                &mut self.game_allowlist_text,
                                "e.g. MyGame.exe, HollowKnight",
                                field_w,
                                true,
                            );
                        },
                    );
                    components::settings_divider(ui);
                }
                // 0c. One-click quality preset + estimated space readout
                let active_preset = self.draft.detect_quality_preset();
                let preset_desc = match active_preset {
                    Some(p) => p.description(),
                    None => "Custom — manually tuned resolution, FPS, and bitrate below",
                };
                components::settings_row(ui, "Quality preset", Some(preset_desc), |ui| {
                    ui.spacing_mut().item_spacing.x = SPACE_2;
                    let mut selected_preset = active_preset;
                    if components::segmented_control(
                        ui,
                        "settings_quality_preset",
                        &mut selected_preset,
                        &[
                            (Some(QualityPreset::Low), "Low"),
                            (Some(QualityPreset::Medium), "Medium"),
                            (Some(QualityPreset::High), "High"),
                            (Some(QualityPreset::Lossless), "Lossless"),
                        ],
                    ) {
                        if let Some(preset) = selected_preset {
                            self.draft.apply_quality_preset(preset);
                        }
                    }
                    if active_preset.is_none() {
                        render_mono_code_pill(ui, "Custom");
                    }
                });
                let refreshed_est = self.draft.storage_estimate();
                render_storage_estimate_strip(ui, &self.draft, &refreshed_est);
                components::settings_divider(ui);

                // 1. Replay duration (quick presets + custom 5..=300s value)
                components::settings_row(
                    ui,
                    "Replay duration",
                    Some("Default save length (5–300 s)"),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = SPACE_2;
                        let _ = components::segmented_control(
                            ui,
                            "settings_replay_duration",
                            &mut self.draft.buffer.duration_secs,
                            &[(15, "15s"), (30, "30s"), (60, "60s"), (120, "120s")],
                        );
                        ui.add(
                            egui::DragValue::new(&mut self.draft.buffer.duration_secs)
                                .range(5..=300)
                                .suffix("s")
                                .speed(1.0),
                        );
                    },
                );
                components::settings_divider(ui);

                components::settings_row(
                    ui,
                    "Quick saves",
                    Some("Bind A and B in Hotkeys. Longest active duration shares the RAM cap."),
                    |ui| {
                        for (label, secs) in
                            ["A", "B"].into_iter().zip(&mut self.draft.quick_save_secs)
                        {
                            ui.label(label);
                            ui.add(egui::DragValue::new(secs).range(5..=300).suffix("s"));
                        }
                    },
                );
                components::settings_divider(ui);
                // 2. Memory cap
                components::settings_row(ui, "Memory cap", Some(&memory_desc), |ui| {
                    ui.spacing_mut().item_spacing.x = SPACE_2;
                    let readout_color = if exceeds_cap {
                        STATUS_WARNING
                    } else {
                        TEXT_PRIMARY
                    };
                    render_mono_readout(
                        ui,
                        &format!("{} MB", self.draft.buffer.max_memory_mb),
                        readout_color,
                    );

                    let mut mem_f32 = (self.draft.buffer.max_memory_mb as f32).clamp(32.0, 512.0);
                    if components::sleek_slider(
                        ui,
                        "settings_memory_cap",
                        &mut mem_f32,
                        32.0..=512.0,
                        SLIDER_WIDTH,
                    )
                    .changed()
                    {
                        self.draft.buffer.max_memory_mb =
                            ((mem_f32 / 8.0).round() as u32 * 8).clamp(32, 512);
                    }
                });
                components::settings_divider(ui);

                // 3. Output resolution (quick presets + custom W x H)
                components::settings_row(
                    ui,
                    "Output resolution",
                    Some("GPU-scaled capture resolution"),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = SPACE_2;
                        let is_custom = matches!(
                            self.draft.capture.resolution,
                            ResolutionPreset::Custom { .. }
                        );
                        let current_custom = match self.draft.capture.resolution {
                            ResolutionPreset::Custom { width, height } => (width, height),
                            _ => (1920, 1080),
                        };
                        let mut choice = if is_custom {
                            3u8
                        } else {
                            match self.draft.capture.resolution {
                                ResolutionPreset::Source => 0,
                                ResolutionPreset::P1080 => 1,
                                ResolutionPreset::P720 => 2,
                                ResolutionPreset::Custom { .. } => 3,
                            }
                        };
                        if components::segmented_control(
                            ui,
                            "settings_output_resolution",
                            &mut choice,
                            &[(0, "Source"), (1, "1080p"), (2, "720p"), (3, "Custom")],
                        ) {
                            self.draft.capture.resolution = match choice {
                                0 => ResolutionPreset::Source,
                                1 => ResolutionPreset::P1080,
                                2 => ResolutionPreset::P720,
                                _ => ResolutionPreset::Custom {
                                    width: current_custom.0,
                                    height: current_custom.1,
                                },
                            };
                        }
                        if let ResolutionPreset::Custom { width, height } =
                            &mut self.draft.capture.resolution
                        {
                            let mut w = *width;
                            let mut h = *height;
                            if ui
                                .add(egui::DragValue::new(&mut w).range(320..=7680).speed(2.0))
                                .changed()
                            {
                                *width = (w & !1).clamp(320, 7680);
                            }
                            ui.label(
                                RichText::new("×")
                                    .font(font_regular(12.0))
                                    .color(TEXT_MUTED),
                            );
                            if ui
                                .add(egui::DragValue::new(&mut h).range(240..=4320).speed(2.0))
                                .changed()
                            {
                                *height = (h & !1).clamp(240, 4320);
                            }
                        }
                    },
                );
                components::settings_divider(ui);

                // 4. Frame rate (quick presets + custom 15..=240 fps cap)
                components::settings_row(
                    ui,
                    "Frame rate",
                    Some("Target capture and encode FPS cap (15–240 fps)"),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = SPACE_2;
                        let _ = components::segmented_control(
                            ui,
                            "settings_frame_rate",
                            &mut self.draft.capture.fps,
                            &[(30, "30 fps"), (60, "60 fps"), (120, "120 fps")],
                        );
                        ui.add(
                            egui::DragValue::new(&mut self.draft.capture.fps)
                                .range(15..=240)
                                .suffix(" fps")
                                .speed(1.0),
                        );
                    },
                );
                components::settings_divider(ui);

                // 5. Video bitrate
                components::settings_row(
                    ui,
                    "Video bitrate",
                    Some(if self.draft.auto_compress {
                        "Auto-compression uses 40% of this bitrate"
                    } else {
                        "Target encoder bitrate"
                    }),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = SPACE_2;
                        let bitrate_mbps = (self.draft.encoder.bitrate_kbps / 1000).clamp(2, 60);
                        render_mono_readout(ui, &format!("{bitrate_mbps} Mbps"), TEXT_PRIMARY);

                        let mut bitrate_f32 = bitrate_mbps as f32;
                        if components::sleek_slider(
                            ui,
                            "settings_video_bitrate",
                            &mut bitrate_f32,
                            2.0..=60.0,
                            SLIDER_WIDTH,
                        )
                        .changed()
                        {
                            self.draft.encoder.bitrate_kbps =
                                bitrate_f32.round().clamp(2.0, 60.0) as u32 * 1000;
                        }
                    },
                );
                components::settings_divider(ui);

                // 6. Video codec
                components::settings_row(
                    ui,
                    "Video codec",
                    Some("H.264 / HEVC export as .mp4 · AV1 exports as .webm"),
                    |ui| {
                        let _ = components::segmented_control(
                            ui,
                            "settings_video_codec",
                            &mut self.draft.encoder.codec,
                            &[
                                (VideoCodec::H264, "H.264"),
                                (VideoCodec::Hevc, "HEVC"),
                                (VideoCodec::Av1, "AV1 (WebM)"),
                            ],
                        );
                    },
                );
                components::settings_divider(ui);

                // 7. Keyframe interval
                components::settings_row(
                    ui,
                    "Keyframe interval",
                    Some("IDR cadence for instant lossless trimming"),
                    |ui| {
                        let _ = components::segmented_control(
                            ui,
                            "settings_keyframe_interval",
                            &mut self.draft.encoder.keyframe_interval_secs,
                            &[(1, "1s"), (2, "2s")],
                        );
                    },
                );
                components::settings_divider(ui);

                // 8. Hardware encoder (only lists GPU vendors detected for the selected codec)
                components::settings_row(
                    ui,
                    "Hardware encoder",
                    Some("Only hardware encoders supported by your GPU are listed"),
                    |ui| {
                        let drop_w = ui.available_width().clamp(180.0, 290.0);
                        let _ = components::dropdown_select(
                            ui,
                            "settings_hw_encoder",
                            &mut self.draft.encoder.preference,
                            &selected_encoder_label,
                            &encoder_dropdown_options,
                            drop_w,
                        );
                    },
                );
                if let Some(warn_msg) = encoding_warning {
                    ui.add_space(SPACE_2);
                    Frame::NONE
                        .fill(STATUS_WARNING_SOFT)
                        .stroke(Stroke::new(1.0, STATUS_WARNING_BORDER))
                        .corner_radius(CORNER_CONTROL)
                        .inner_margin(Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = SPACE_2;
                                components::icon_widget(
                                    ui,
                                    Icon::AlertCircle,
                                    14.0,
                                    STATUS_WARNING,
                                );
                                ui.label(
                                    RichText::new(warn_msg)
                                        .font(font_regular(12.0))
                                        .color(STATUS_WARNING),
                                );
                            });
                        });
                    ui.add_space(SPACE_2);
                }
            },
        );

        if rescan_displays_requested {
            self.displays = enumerate_displays();
            self.encoders_h264 = available_encoders(VideoCodec::H264);
            self.encoders_hevc = available_encoders(VideoCodec::Hevc);
            self.encoders_av1 = available_encoders(VideoCodec::Av1);
        }
    }

    fn render_audio_tracks_group(&mut self, ui: &mut Ui) {
        let mut rescan_requested = false;
        let audio = &mut self.draft.audio;
        #[cfg(not(target_os = "linux"))]
        let voice_chat_processes_text = &mut self.voice_chat_processes_text;
        let render_devices = &self.audio_devices.render_devices;
        let capture_devices = &self.audio_devices.capture_devices;
        let audio_error = self.audio_enum_error.as_deref();

        settings_group_with_action(
            ui,
            "Audio Tracks",
            |ui| {
                if components::ghost_button(ui, Some(Icon::Refresh), "Rescan").clicked() {
                    rescan_requested = true;
                }
            },
            |ui| {
                if let Some(err) = audio_error {
                    ui.add_space(SPACE_3);
                    render_inline_warning_banner(ui, &format!("Audio device scan warning: {err}"));
                    ui.add_space(SPACE_3);
                    components::settings_divider(ui);
                }

                // Track 1 — Game / System audio
                render_audio_track_header(
                    ui,
                    Icon::Headphones,
                    Icon::VolumeMuted,
                    "Track 1 · Game / System audio",
                    "Desktop and game render audio capture",
                    &mut audio.game_system,
                );
                render_audio_track_details(ui, audio.game_system.enabled, |ui| {
                    let enabled = audio.game_system.enabled;
                    render_device_subrow(
                        ui,
                        "settings_audio_game_device",
                        "Output device",
                        &mut audio.game_system.device_id,
                        render_devices,
                        enabled,
                    );
                    render_gain_subrow(
                        ui,
                        "settings_audio_game_gain",
                        &mut audio.game_system.gain_db,
                        enabled,
                    );
                    #[cfg(not(target_os = "linux"))]
                    render_toggle_subrow(
                        ui,
                        "Isolate active game audio only",
                        "Windows 10/11 Process Loopback",
                        &mut audio.game_only_loopback,
                        enabled,
                    );
                });
                components::settings_divider(ui);

                // Track 2 — Microphone
                render_audio_track_header(
                    ui,
                    Icon::Mic,
                    Icon::MicMuted,
                    "Track 2 · Microphone",
                    "Voice capture stored on its own audio track",
                    &mut audio.microphone,
                );
                render_audio_track_details(ui, audio.microphone.enabled, |ui| {
                    let enabled = audio.microphone.enabled;
                    render_device_subrow(
                        ui,
                        "settings_audio_mic_device",
                        "Input device",
                        &mut audio.microphone.device_id,
                        capture_devices,
                        enabled,
                    );
                    render_gain_subrow(
                        ui,
                        "settings_audio_mic_gain",
                        &mut audio.microphone.gain_db,
                        enabled,
                    );
                    render_toggle_subrow(
                        ui,
                        "RNNoise noise suppression",
                        "Real-time pure-Rust background denoising",
                        &mut audio.microphone.noise_suppression,
                        enabled,
                    );
                });
                #[cfg(not(target_os = "linux"))]
                {
                    components::settings_divider(ui);

                    // Track 3 — Voice chat isolation
                    render_audio_track_header(
                        ui,
                        Icon::Volume,
                        Icon::VolumeMuted,
                        "Track 3 · Voice chat isolation",
                        "Capture comms apps onto an independent track",
                        &mut audio.voice_chat,
                    );
                    render_audio_track_details(ui, audio.voice_chat.enabled, |ui| {
                        let enabled = audio.voice_chat.enabled;
                        render_subrow_layout(
                            ui,
                            "Process names",
                            Some("Comma-separated executables"),
                            enabled,
                            |ui| {
                                let field_w = ui.available_width().clamp(180.0, 290.0);
                                if components::text_field(
                                    ui,
                                    voice_chat_processes_text,
                                    "Discord.exe, TeamSpeak.exe",
                                    field_w,
                                    true,
                                )
                                .changed()
                                {
                                    audio.voice_chat.process_names =
                                        parse_process_name_list(voice_chat_processes_text);
                                }
                            },
                        );
                        render_gain_subrow(
                            ui,
                            "settings_audio_voice_gain",
                            &mut audio.voice_chat.gain_db,
                            enabled,
                        );
                    });
                }
            },
        );

        if rescan_requested {
            self.refresh_hardware();
        }
    }

    fn render_hotkeys_group(&mut self, ui: &mut Ui, actions: &mut Vec<SettingsAction>) {
        let mut reset_defaults = false;
        let mut hotkey_changed = false;
        let specs = [
            self.draft.hotkeys.save_clip.as_str(),
            self.draft.hotkeys.toggle_recording.as_str(),
            self.draft.hotkeys.toggle_mic_mute.as_str(),
            self.draft.hotkeys.open_library.as_str(),
            self.draft.hotkeys.open_latest_clip.as_str(),
            self.draft.hotkeys.save_screenshot.as_str(),
            self.draft.hotkeys.quick_save[0].as_str(),
            self.draft.hotkeys.quick_save[1].as_str(),
        ];
        let duplicates = detect_duplicate_hotkeys(&specs);
        let issues: [Option<&str>; 8] = std::array::from_fn(|i| {
            if duplicates[i] {
                Some("Duplicate shortcut")
            } else if self
                .unavailable_keys
                .iter()
                .any(|key| key.eq_ignore_ascii_case(specs[i].trim()))
            {
                Some("Unavailable")
            } else {
                None
            }
        });

        let reset_label = format!("Use {DEFAULT_SAVE_CLIP_HOTKEY} default");
        settings_group_with_action(
            ui,
            "Hotkeys",
            |ui| {
                if components::ghost_button(ui, Some(Icon::RotateCcw), &reset_label).clicked() {
                    reset_defaults = true;
                }
            },
            |ui| {
                if render_hotkey_settings_row(
                    ui,
                    "settings_hotkey_save_clip",
                    "Save clip",
                    "Save the default replay duration (required)",
                    &mut self.draft.hotkeys.save_clip,
                    true,
                    issues[0],
                ) {
                    hotkey_changed = true;
                }
                components::settings_divider(ui);

                if render_hotkey_settings_row(
                    ui,
                    "settings_hotkey_toggle_recording",
                    "Toggle recording",
                    "Pause or resume background capture",
                    &mut self.draft.hotkeys.toggle_recording,
                    false,
                    issues[1],
                ) {
                    hotkey_changed = true;
                }
                components::settings_divider(ui);

                if render_hotkey_settings_row(
                    ui,
                    "settings_hotkey_toggle_mic_mute",
                    "Toggle mic mute",
                    "Mute or unmute microphone track",
                    &mut self.draft.hotkeys.toggle_mic_mute,
                    false,
                    issues[2],
                ) {
                    hotkey_changed = true;
                }
                components::settings_divider(ui);

                if render_hotkey_settings_row(
                    ui,
                    "settings_hotkey_open_library",
                    "Open library",
                    "Bring cliprs library window to front",
                    &mut self.draft.hotkeys.open_library,
                    false,
                    issues[3],
                ) {
                    hotkey_changed = true;
                }
                components::settings_divider(ui);

                let open_latest_desc = format!(
                    "Open the newest saved clip in Editor (optional · suggested: {SUGGESTED_OPEN_LATEST_HOTKEY})"
                );
                if render_hotkey_settings_row(
                    ui,
                    "settings_hotkey_open_latest_clip",
                    "Open latest clip",
                    &open_latest_desc,
                    &mut self.draft.hotkeys.open_latest_clip,
                    false,
                    issues[4],
                ) {
                    hotkey_changed = true;
                }
                components::settings_divider(ui);

                if render_hotkey_settings_row(
                    ui,
                    "settings_hotkey_save_screenshot",
                    "Save screenshot",
                    "Save current Editor frame as full-resolution PNG (optional)",
                    &mut self.draft.hotkeys.save_screenshot,
                    false,
                    issues[5],
                ) {
                    hotkey_changed = true;
                }

                for (i, label) in ["Quick save A", "Quick save B"].into_iter().enumerate() {
                    components::settings_divider(ui);
                    hotkey_changed |= render_hotkey_settings_row(
                        ui,
                        label,
                        label,
                        &format!(
                            "Last {}s · set duration in Capture",
                            self.draft.quick_save_secs[i]
                        ),
                        &mut self.draft.hotkeys.quick_save[i],
                        false,
                        issues[6 + i],
                    );
                }
                ui.add_space(SPACE_1);
                ui.label(
                    RichText::new(
                        "Click any shortcut to record and apply immediately (right-click to type). Press Esc to cancel, or Backspace / × to clear optional bindings.",
                    )
                    .font(font_regular(11.5))
                    .color(TEXT_MUTED),
                );
                #[cfg(target_os = "macos")]
                {
                    ui.add_space(SPACE_1);
                    ui.label(
                        RichText::new(
                            "On MacBooks, F1–F12 act as media keys unless Fn is held — combos like Ctrl+Shift+S or Option+K work without Fn.",
                        )
                        .font(font_regular(11.5))
                        .color(TEXT_MUTED),
                    );
                }
                ui.add_space(SPACE_3);
            },
        );

        if reset_defaults {
            components::cancel_hotkey_recording(ui.ctx());
            self.draft.hotkeys = HotkeyConfig::default();
            if self.draft.hotkeys.save_clip.trim().is_empty() {
                self.draft.hotkeys.save_clip = DEFAULT_SAVE_CLIP_HOTKEY.to_string();
            }
            hotkey_changed = true;
        }

        if hotkey_changed && validate_hotkeys_only(&self.draft.hotkeys).is_ok() {
            actions.push(SettingsAction::ApplyHotkeys(self.draft.hotkeys.clone()));
        }
    }

    fn render_storage_group(
        &mut self,
        ui: &mut Ui,
        active_config: &AppConfig,
        actions: &mut Vec<SettingsAction>,
    ) {
        components::settings_group(ui, "Storage", None, |ui| {
            let mut compressed = self.draft.clone();
            compressed.auto_compress = true;
            let hint = format!("Save only the smaller clip (~{:.0} MB for {}s). Same resolution and FPS, less detail.", compressed.estimated_clip_mb(),compressed.buffer.duration_secs);
            components::settings_row(ui, "Auto-compress clips", Some(&hint), |ui| {
                let _ = components::toggle_switch(ui, &mut self.draft.auto_compress);
            });
            components::settings_divider(ui);
            components::settings_row(
                ui,
                "Clips folder",
                Some("Destination for saved clips, trims, and Discord exports"),
                |ui| {
                    ui.spacing_mut().item_spacing.x = SPACE_2;

                    // Rightmost: reveal / open folder icon button
                    if components::icon_button(ui, Icon::Folder, "Open clips folder", false, false)
                        .clicked()
                    {
                        let trimmed = self.output_dir_text.trim();
                        let target = if trimmed.is_empty() {
                            active_config.output_dir.clone()
                        } else {
                            PathBuf::from(trimmed)
                        };
                        let _ = std::fs::create_dir_all(&target);
                        if let Err(err) = open_folder_selecting(&target) {
                            actions.push(SettingsAction::ToastError(format!(
                                "Failed to open clips folder: {err}"
                            )));
                        }
                    }

                    // Middle: native folder picker button
                    if components::secondary_button(ui, None, "Browse…").clicked() {
                        let mut dialog = rfd::FileDialog::new();
                        let cur = PathBuf::from(self.output_dir_text.trim());
                        if cur.is_dir() {
                            dialog = dialog.set_directory(&cur);
                        }
                        if let Some(picked) = dialog.pick_folder() {
                            self.output_dir_text = picked.to_string_lossy().into_owned();
                            self.draft.output_dir = picked;
                        }
                    }

                    // Path input field filling remaining right-column space cleanly
                    let field_w = ui.available_width().clamp(140.0, 280.0);
                    let resp = components::text_field(
                        ui,
                        &mut self.output_dir_text,
                        "Choose folder for saved clips",
                        field_w,
                        true,
                    );
                    if resp.changed() {
                        self.draft.output_dir = PathBuf::from(self.output_dir_text.trim());
                    }
                    if !self.output_dir_text.trim().is_empty() {
                        resp.on_hover_text(self.output_dir_text.trim());
                    }
                },
            );
            components::settings_divider(ui);

            let default_screenshots = self.draft.output_dir.join("Screenshots");
            let screenshots_hint = format!(
                "Default: {} (leave blank to use default)",
                default_screenshots.display()
            );
            components::settings_row(ui, "Screenshots folder", Some(&screenshots_hint), |ui| {
                ui.spacing_mut().item_spacing.x = SPACE_2;

                if components::icon_button(
                    ui,
                    Icon::Folder,
                    "Open screenshots folder",
                    false,
                    false,
                )
                .clicked()
                {
                    let target = self.draft.effective_screenshots_dir();
                    let _ = std::fs::create_dir_all(&target);
                    if let Err(err) = open_folder_selecting(&target) {
                        actions.push(SettingsAction::ToastError(format!(
                            "Failed to open screenshots folder: {err}"
                        )));
                    }
                }

                if components::secondary_button(ui, None, "Browse…").clicked() {
                    let mut dialog = rfd::FileDialog::new();
                    let cur = self.draft.effective_screenshots_dir();
                    if cur.is_dir() {
                        dialog = dialog.set_directory(&cur);
                    } else if self.draft.output_dir.is_dir() {
                        dialog = dialog.set_directory(&self.draft.output_dir);
                    }
                    if let Some(picked) = dialog.pick_folder() {
                        self.screenshots_dir_text = picked.to_string_lossy().into_owned();
                        self.draft.screenshots_dir = Some(picked);
                    }
                }

                let field_w = ui.available_width().clamp(140.0, 280.0);
                let resp = components::text_field(
                    ui,
                    &mut self.screenshots_dir_text,
                    "Default (<clips>/Screenshots)",
                    field_w,
                    true,
                );
                if resp.changed() {
                    let trimmed = self.screenshots_dir_text.trim();
                    self.draft.screenshots_dir = if trimmed.is_empty() {
                        None
                    } else {
                        Some(PathBuf::from(trimmed))
                    };
                }
                if !self.screenshots_dir_text.trim().is_empty() {
                    resp.on_hover_text(self.screenshots_dir_text.trim());
                }
            });
            self.disk.show(ui, &self.draft.output_dir);
        });

        ui.add_space(SPACE_6);

        let clips_dir = self.draft.output_dir.clone();
        self.cache_manager.poll(ui.ctx(), &clips_dir, actions);
        self.cache_manager.ensure_scan(ui.ctx(), &clips_dir);

        let busy = self.cache_manager.is_busy();
        let report = self.cache_manager.report;
        let feedback = self.cache_manager.feedback.clone();
        let mut refresh_clicked = false;
        let mut clear_req: Option<CacheClearScope> = None;
        let mut clean_unused_clicked = false;
        let mut rebuild_clicked = false;

        settings_group_with_action(
            ui,
            "Cache Management",
            |ui| {
                if ui
                    .add_enabled_ui(!busy, |ui| {
                        components::ghost_button(ui, Some(Icon::Refresh), "Scan")
                    })
                    .inner
                    .on_hover_text("Recalculate saved clip storage and cache sizes")
                    .clicked()
                {
                    refresh_clicked = true;
                }
            },
            |ui| {
                ui.add_space(SPACE_3);
                if let Some(ref usage) = report {
                    let clip_word = if usage.clips_count == 1 {
                        "clip"
                    } else {
                        "clips"
                    };
                    let thumb_word = if usage.thumbnail_cache_count == 1 {
                        "file"
                    } else {
                        "files"
                    };
                    let meta_word = if usage.metadata_cache_count == 1 {
                        "file"
                    } else {
                        "files"
                    };
                    Frame::NONE
                        .fill(BG_INPUT)
                        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                        .corner_radius(CORNER_SM)
                        .inner_margin(Margin::symmetric(12, 10))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(SPACE_4, SPACE_2);
                                render_estimate_metric(
                                    ui,
                                    "Saved clips",
                                    &format!(
                                        "{} ({} {clip_word})",
                                        format_bytes(usage.clips_bytes),
                                        usage.clips_count
                                    ),
                                    TEXT_PRIMARY,
                                );
                                render_estimate_metric(
                                    ui,
                                    "Thumbnail cache",
                                    &format!(
                                        "{} ({} {thumb_word})",
                                        format_bytes(usage.thumbnail_cache_bytes),
                                        usage.thumbnail_cache_count
                                    ),
                                    TEXT_SECONDARY,
                                );
                                render_estimate_metric(
                                    ui,
                                    "Metadata cache",
                                    &format!(
                                        "{} ({} {meta_word})",
                                        format_bytes(usage.metadata_cache_bytes),
                                        usage.metadata_cache_count
                                    ),
                                    TEXT_SECONDARY,
                                );
                                render_estimate_metric(
                                    ui,
                                    "Total cache",
                                    &format_bytes(usage.total_cache_bytes),
                                    TEXT_PRIMARY,
                                );
                                let avail_str = usage
                                    .available_disk_bytes
                                    .map(format_bytes)
                                    .unwrap_or_else(|| "Unavailable".to_string());
                                let avail_color = match usage.available_disk_bytes {
                                    Some(n) if n < storage::LOW_SPACE => STATUS_WARNING,
                                    _ => TEXT_SECONDARY,
                                };
                                render_estimate_metric(
                                    ui,
                                    "Available disk",
                                    &avail_str,
                                    avail_color,
                                );
                            });
                        });
                } else {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = SPACE_2;
                        ui.spinner();
                        ui.label(
                            RichText::new("Scanning clips and cache sizes…")
                                .font(font_regular(12.5))
                                .color(TEXT_MUTED),
                        );
                    });
                }

                if busy {
                    ui.add_space(SPACE_2);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = SPACE_2;
                        ui.spinner();
                        ui.label(
                            RichText::new(self.cache_manager.busy_label())
                                .font(font_regular(12.0))
                                .color(TEXT_SECONDARY),
                        );
                    });
                } else if let Some(ref fb) = feedback {
                    ui.add_space(SPACE_2);
                    match fb {
                        CacheFeedback::Success(msg) => {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = SPACE_2;
                                components::icon_widget(ui, Icon::Check, 14.0, STATUS_LIVE);
                                ui.label(
                                    RichText::new(msg)
                                        .font(font_regular(12.0))
                                        .color(STATUS_LIVE),
                                );
                            });
                        }
                        CacheFeedback::Error(msg) => {
                            render_inline_error_banner(ui, msg);
                        }
                    }
                }

                ui.add_space(SPACE_3);
                ui.label(
                    RichText::new(
                        "Cache actions only touch cliprs thumbnails and probe metadata. Recordings, exports, screenshots, config, and credentials are never modified.",
                    )
                    .font(font_regular(11.5))
                    .color(TEXT_MUTED),
                );
                ui.add_space(SPACE_3);

                ui.add_enabled_ui(!busy, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(SPACE_2, SPACE_2);
                        if components::secondary_button(ui, None, "Clear thumbnail cache")
                            .on_hover_text(
                                "Delete cached thumbnail PNGs (regenerated automatically)",
                            )
                            .clicked()
                        {
                            clear_req = Some(CacheClearScope::Thumbnails);
                        }
                        if components::secondary_button(ui, None, "Clear metadata cache")
                            .on_hover_text("Delete cached clip probe metadata JSON files")
                            .clicked()
                        {
                            clear_req = Some(CacheClearScope::Metadata);
                        }
                        if components::secondary_button(ui, Some(Icon::Trash), "Clear all cache")
                            .on_hover_text("Delete all cached thumbnails and metadata")
                            .clicked()
                        {
                            clear_req = Some(CacheClearScope::All);
                        }
                        if components::secondary_button(ui, None, "Clean unused cache entries")
                            .on_hover_text("Remove stale cache files for deleted or renamed clips")
                            .clicked()
                        {
                            clean_unused_clicked = true;
                        }
                        if components::secondary_button(
                            ui,
                            Some(Icon::Refresh),
                            "Rebuild library metadata",
                        )
                        .on_hover_text("Clear cached metadata and rescan the clips folder")
                        .clicked()
                        {
                            rebuild_clicked = true;
                        }
                    });
                });

                ui.add_space(SPACE_3);
            },
        );

        if refresh_clicked {
            self.cache_manager.start_scan(ui.ctx(), &clips_dir);
        } else if let Some(scope) = clear_req {
            self.cache_manager.start_clear(ui.ctx(), &clips_dir, scope);
        } else if clean_unused_clicked {
            self.cache_manager.start_clean_unused(ui.ctx(), &clips_dir);
        } else if rebuild_clicked {
            self.cache_manager.start_rebuild(ui.ctx(), &clips_dir);
        }

        ui.add_space(SPACE_6);
        self.render_auto_cleanup_group(ui, active_config, actions);
    }

    fn render_auto_cleanup_group(
        &mut self,
        ui: &mut Ui,
        active_config: &AppConfig,
        actions: &mut Vec<SettingsAction>,
    ) {
        let mut policy_changed = false;
        let fav_count = active_config.favorites.len();
        let fav_note = if fav_count == 1 {
            "1 favorite clip is protected and will never be auto-deleted.".to_string()
        } else if fav_count > 1 {
            format!("{fav_count} favorite clips are protected and will never be auto-deleted.")
        } else {
            "Favorite clips are always protected and never auto-deleted.".to_string()
        };

        let policy_enabled =
            self.draft.max_library_gb.is_some() || self.draft.auto_delete_after_days.is_some();

        let mut run_now_clicked = false;
        settings_group_with_action(
            ui,
            "Automatic cleanup",
            |ui| {
                if ui
                    .add_enabled_ui(policy_enabled, |ui| {
                        components::ghost_button(ui, Some(Icon::Trash), "Run cleanup now")
                    })
                    .inner
                    .on_hover_text(if policy_enabled {
                        "Prune oldest non-favorite clips that exceed your limits right now"
                    } else {
                        "Enable a library size limit or clip age limit first"
                    })
                    .clicked()
                {
                    run_now_clicked = true;
                }
            },
            |ui| {
                components::settings_row(
                    ui,
                    "Maximum library size",
                    Some("Automatically delete oldest non-favorite clips when exceeded"),
                    |ui| {
                        let mut current = self.draft.max_library_gb;
                        if components::segmented_control(
                            ui,
                            "settings_max_library_gb",
                            &mut current,
                            &[
                                (None, "Off"),
                                (Some(10), "10 GB"),
                                (Some(25), "25 GB"),
                                (Some(50), "50 GB"),
                                (Some(100), "100 GB"),
                            ],
                        ) {
                            self.draft.max_library_gb = current;
                            policy_changed = true;
                        }
                    },
                );
                components::settings_divider(ui);

                components::settings_row(
                    ui,
                    "Delete clips older than",
                    Some("Automatically remove non-favorite clips past this age"),
                    |ui| {
                        let mut current = self.draft.auto_delete_after_days;
                        if components::segmented_control(
                            ui,
                            "settings_auto_delete_days",
                            &mut current,
                            &[
                                (None, "Off"),
                                (Some(7), "7d"),
                                (Some(14), "14d"),
                                (Some(30), "30d"),
                                (Some(90), "90d"),
                            ],
                        ) {
                            self.draft.auto_delete_after_days = current;
                            policy_changed = true;
                        }
                    },
                );

                ui.add_space(SPACE_2);
                ui.label(
                    RichText::new(format!(
                        "{fav_note} Runs automatically after saving new clips."
                    ))
                    .font(font_regular(11.5))
                    .color(TEXT_MUTED),
                );
                ui.add_space(SPACE_3);
            },
        );

        if policy_changed {
            actions.push(SettingsAction::ApplyRetentionPolicy(
                storage::RetentionPolicy {
                    auto_delete_after_days: self.draft.auto_delete_after_days,
                    max_library_gb: self.draft.max_library_gb,
                },
            ));
        }
        if run_now_clicked {
            actions.push(SettingsAction::RunRetentionCleanup);
        }
    }

    fn render_cloud_upload_group(
        &mut self,
        ui: &mut Ui,
        nestrip_status: &NestripUiStatus,
        actions: &mut Vec<SettingsAction>,
    ) {
        components::settings_group(ui, "Cloud upload (nest.rip)", None, |ui| {
            // 1. Account status row + inline error banner
            self.render_nestrip_account_row(ui, nestrip_status, actions);
            if let Some(ref err) = nestrip_status.last_error {
                render_inline_error_banner(ui, err);
                ui.add_space(SPACE_3);
            }
            components::settings_divider(ui);

            // 2. Authentication mode (OAuth 2.0 / API Key)
            components::settings_row(
                ui,
                "Authentication",
                Some("OAuth 2.0 browser sign-in or direct API key"),
                |ui| {
                    let _ = components::segmented_control(
                        ui,
                        "settings_nestrip_auth_mode",
                        &mut self.draft.nestrip.auth_mode,
                        &[
                            (NestripAuthMode::OAuth, "OAuth 2.0"),
                            (NestripAuthMode::ApiKey, "API Key"),
                        ],
                    );
                },
            );
            components::settings_divider(ui);

            // 3. Server environment (Production / Beta)
            components::settings_row(ui, "Server", Some("nest.rip API environment"), |ui| {
                let _ = components::segmented_control(
                    ui,
                    "settings_nestrip_server",
                    &mut self.draft.nestrip.server,
                    &[
                        (NestripServer::Production, "Production"),
                        (NestripServer::Beta, "Beta"),
                    ],
                );
            });
            components::settings_divider(ui);

            // 4. Mode-specific credentials rows
            match self.draft.nestrip.auth_mode {
                NestripAuthMode::OAuth => {
                    components::settings_row(
                        ui,
                        "Client ID",
                        Some("From your nest.rip OAuth application"),
                        |ui| {
                            let _ = components::text_field(
                                ui,
                                &mut self.draft.nestrip.client_id,
                                "Paste OAuth Client ID",
                                240.0,
                                true,
                            );
                        },
                    );
                    components::settings_divider(ui);

                    components::settings_row(
                        ui,
                        "Client secret",
                        Some(
                            "Stored locally in nestrip_credentials.json (optional for public apps)",
                        ),
                        |ui| {
                            let _ = components::password_field(
                                ui,
                                &mut self.nestrip_client_secret,
                                "Paste OAuth Client Secret",
                                240.0,
                                &mut self.reveal_client_secret,
                            );
                        },
                    );
                    components::settings_divider(ui);

                    let redirect_uri = self.draft.nestrip.redirect_uri();
                    components::settings_row(
                        ui,
                        "Redirect URI",
                        Some("Add this exact callback URL to your nest.rip OAuth app"),
                        |ui| {
                            ui.spacing_mut().item_spacing.x = SPACE_2;
                            if components::icon_button(
                                ui,
                                Icon::Copy,
                                "Copy redirect URI",
                                false,
                                false,
                            )
                            .clicked()
                            {
                                match copy_text_to_clipboard(&redirect_uri) {
                                    Ok(()) => actions.push(SettingsAction::ToastSuccess(
                                        "Copied redirect URI to clipboard".to_string(),
                                    )),
                                    Err(err) => actions.push(SettingsAction::ToastError(format!(
                                        "Failed to copy redirect URI: {err}"
                                    ))),
                                }
                            }
                            render_mono_code_pill(ui, &redirect_uri);
                        },
                    );
                    components::settings_divider(ui);
                }
                NestripAuthMode::ApiKey => {
                    components::settings_row(
                        ui,
                        "API key",
                        Some("Stored locally in nestrip_credentials.json (needs uploads.write)"),
                        |ui| {
                            let _ = components::password_field(
                                ui,
                                &mut self.nestrip_api_key,
                                "Paste nest.rip API key",
                                260.0,
                                &mut self.reveal_api_key,
                            );
                        },
                    );
                    components::settings_divider(ui);
                }
            }

            // 5. Destination upload folder
            let mut folder_options: Vec<(Option<String>, String)> =
                Vec::with_capacity(nestrip_status.folders.len() + 2);
            folder_options.push((None, "Root (no folder)".to_string()));
            for folder in &nestrip_status.folders {
                let count_word = if folder.file_count == 1 {
                    "file"
                } else {
                    "files"
                };
                folder_options.push((
                    Some(folder.id.clone()),
                    format!("{} ({} {count_word})", folder.name, folder.file_count),
                ));
            }
            if let Some(ref saved_id) = self.draft.nestrip.folder_id {
                if !nestrip_status.folders.iter().any(|f| &f.id == saved_id) {
                    let fallback_name = self
                        .draft
                        .nestrip
                        .folder_name
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or("Saved folder");
                    folder_options.push((Some(saved_id.clone()), fallback_name.to_string()));
                }
            }
            let selected_folder_label = match self.draft.nestrip.folder_id.as_deref() {
                None => "Root (no folder)".to_string(),
                Some(id) => nestrip_status
                    .folders
                    .iter()
                    .find(|f| f.id == id)
                    .map(|f| {
                        let count_word = if f.file_count == 1 { "file" } else { "files" };
                        format!("{} ({} {count_word})", f.name, f.file_count)
                    })
                    .unwrap_or_else(|| {
                        self.draft
                            .nestrip
                            .folder_name
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or("Saved folder")
                            .to_string()
                    }),
            };

            components::settings_row(
                ui,
                "Upload folder",
                Some("Optional nest.rip folder for uploaded clips"),
                |ui| {
                    ui.spacing_mut().item_spacing.x = SPACE_2;
                    let can_refresh = nestrip_status.connected
                        && !nestrip_status.loading_folders
                        && !nestrip_status.verifying;
                    let refresh_resp = ui
                        .add_enabled_ui(can_refresh, |ui| {
                            components::icon_button(
                                ui,
                                Icon::Refresh,
                                "Refresh folders",
                                false,
                                false,
                            )
                        })
                        .inner
                        .on_disabled_hover_text("Connect nest.rip to load folders");
                    if can_refresh && refresh_resp.clicked() {
                        actions.push(SettingsAction::NestripRefreshAccount);
                    }

                    let drop_w = ui.available_width().clamp(160.0, 224.0);
                    if components::dropdown_select(
                        ui,
                        "settings_nestrip_folder",
                        &mut self.draft.nestrip.folder_id,
                        &selected_folder_label,
                        &folder_options,
                        drop_w,
                    ) {
                        self.draft.nestrip.folder_name =
                            self.draft.nestrip.folder_id.as_deref().and_then(|id| {
                                nestrip_status
                                    .folders
                                    .iter()
                                    .find(|f| f.id == id)
                                    .map(|f| f.name.clone())
                            });
                    }
                },
            );
            components::settings_divider(ui);

            // 6. Copy link after upload
            components::settings_row(
                ui,
                "Copy link after upload",
                Some("Copy the shareable nest.rip URL to your clipboard"),
                |ui| {
                    let _ =
                        components::toggle_switch(ui, &mut self.draft.nestrip.copy_url_on_upload);
                },
            );
            components::settings_divider(ui);

            // 7. Auto-upload saved clips
            components::settings_row(
                ui,
                "Auto-upload saved clips",
                Some("Upload newly saved clips automatically when connected"),
                |ui| {
                    let _ = components::toggle_switch(ui, &mut self.draft.nestrip.auto_upload);
                },
            );
        });
    }

    fn render_nestrip_account_row(
        &mut self,
        ui: &mut Ui,
        nestrip_status: &NestripUiStatus,
        actions: &mut Vec<SettingsAction>,
    ) {
        const ROW_PAD_Y: f32 = 10.0;
        ui.add_space(ROW_PAD_Y);

        let full_w = ui.available_width().max(240.0);
        let left_max_w = (full_w - 196.0).max(160.0);

        let (dot_color, dot_halo, title, subtitle) = if nestrip_status.connected {
            let title = match nestrip_status
                .username
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(user) => format!("Connected as @{user}"),
                None => "Connected (API key)".to_string(),
            };
            let subtitle = if nestrip_status.verifying || nestrip_status.loading_folders {
                "Refreshing account and folders…".to_string()
            } else if let Some(ref stats) = nestrip_status.stats {
                format_nestrip_quota_summary(stats)
            } else {
                "Ready to upload clips".to_string()
            };
            (STATUS_LIVE, true, title, subtitle)
        } else if nestrip_status.connecting {
            (
                ACCENT,
                true,
                "Waiting for browser sign-in…".to_string(),
                "Complete authorization in your browser to finish connecting.".to_string(),
            )
        } else {
            let title = if nestrip_status.verifying {
                "Verifying credentials…".to_string()
            } else {
                "Not connected".to_string()
            };
            (
                if nestrip_status.verifying {
                    ACCENT
                } else {
                    TEXT_MUTED
                },
                nestrip_status.verifying,
                title,
                "Sign in with nest.rip OAuth 2.0 or an API key to share clips.".to_string(),
            )
        };

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = SPACE_3;

            ui.allocate_ui_with_layout(
                Vec2::new(left_max_w, 0.0),
                Layout::left_to_right(Align::Min),
                |ui| {
                    ui.set_max_width(left_max_w);
                    ui.spacing_mut().item_spacing.x = SPACE_2;

                    let (dot_rect, _) =
                        ui.allocate_exact_size(Vec2::new(14.0, 18.0), Sense::hover());
                    components::status_dot(ui.painter(), dot_rect.center(), dot_color, dot_halo);

                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 3.0;
                        ui.label(
                            RichText::new(&title)
                                .font(font_medium(13.0))
                                .color(TEXT_PRIMARY),
                        );
                        ui.label(
                            RichText::new(&subtitle)
                                .font(font_regular(12.0))
                                .color(TEXT_SECONDARY),
                        );
                    });
                },
            );

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = SPACE_2;
                let busy = nestrip_status.verifying || nestrip_status.loading_folders;

                if nestrip_status.connected {
                    if components::secondary_button(ui, Some(Icon::LogOut), "Disconnect")
                        .on_hover_text("Clear local nest.rip session credentials")
                        .clicked()
                    {
                        actions.push(SettingsAction::NestripDisconnect);
                    }
                    let refresh_resp = ui
                        .add_enabled_ui(!busy, |ui| {
                            components::icon_button(
                                ui,
                                Icon::Refresh,
                                "Refresh account and folders",
                                false,
                                false,
                            )
                        })
                        .inner;
                    if !busy && refresh_resp.clicked() {
                        actions.push(SettingsAction::NestripRefreshAccount);
                    }
                } else if nestrip_status.connecting {
                    if components::secondary_button(ui, Some(Icon::Close), "Cancel")
                        .on_hover_text("Cancel browser sign-in and close local callback server")
                        .clicked()
                    {
                        actions.push(SettingsAction::NestripCancelOAuth);
                    }
                } else {
                    match self.draft.nestrip.auth_mode {
                        NestripAuthMode::OAuth => {
                            let has_client_id = !self.draft.nestrip.client_id.trim().is_empty();
                            let can_connect = has_client_id && !busy;
                            let resp = ui
                                .add_enabled_ui(can_connect, |ui| {
                                    components::primary_button(
                                        ui,
                                        Some(Icon::Upload),
                                        "Connect nest.rip",
                                    )
                                })
                                .inner
                                .on_hover_text(
                                    "Authorize cliprs in your browser with nest.rip OAuth 2.0",
                                )
                                .on_disabled_hover_text("Enter your Client ID below first");
                            if can_connect && resp.clicked() {
                                actions.push(SettingsAction::NestripConnectOAuth {
                                    config: self.draft.nestrip.clone(),
                                    client_secret: self.nestrip_client_secret.clone(),
                                });
                            }
                        }
                        NestripAuthMode::ApiKey => {
                            let has_api_key = !self.nestrip_api_key.trim().is_empty();
                            let can_verify = has_api_key && !busy;
                            let label = if nestrip_status.verifying {
                                "Verifying…"
                            } else {
                                "Verify API key"
                            };
                            let resp = ui
                                .add_enabled_ui(can_verify, |ui| {
                                    components::primary_button(ui, Some(Icon::Check), label)
                                })
                                .inner
                                .on_hover_text("Verify your nest.rip API key and fetch folders")
                                .on_disabled_hover_text("Enter your API key below first");
                            if can_verify && resp.clicked() {
                                actions.push(SettingsAction::NestripVerifyApiKey {
                                    config: self.draft.nestrip.clone(),
                                    api_key: self.nestrip_api_key.clone(),
                                });
                            }
                        }
                    }
                }
            });
        });

        ui.add_space(ROW_PAD_Y);
    }

    fn render_about_diagnostics_group(&mut self, ui: &mut Ui, actions: &mut Vec<SettingsAction>) {
        if let Some(rx) = &self.diag_bundle_rx {
            match rx.try_recv() {
                Ok(result) => {
                    self.diag_bundle_rx = None;
                    match result {
                        Ok(report) => {
                            let name = report
                                .output_path
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_else(|| "cliprs-diagnostics.zip".to_string());
                            actions.push(SettingsAction::ToastSuccess(format!(
                                "Saved {name} ({} files, {})",
                                report.files_included,
                                format_bytes(report.bytes_written)
                            )));
                            let _ = open_folder_selecting(&report.output_path);
                        }
                        Err(err) => {
                            actions.push(SettingsAction::ToastError(format!(
                                "Could not save diagnostic bundle: {err}"
                            )));
                        }
                    }
                }
                Err(crossbeam_channel::TryRecvError::Empty) => {
                    ui.ctx()
                        .request_repaint_after(std::time::Duration::from_millis(120));
                }
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    self.diag_bundle_rx = None;
                }
            }
        }
        if let Some(rx) = &self.update_rx {
            if let Ok(state) = rx.try_recv() {
                self.update_state = state;
                self.update_rx = None;
            } else {
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(120));
            }
        }
        if let Some(dl) = &self.update_download {
            match dl.rx.try_recv() {
                Ok(state) => {
                    let restart =
                        matches!(state, crate::updates::UpdateCheckState::ReadyToRestart(_));
                    self.update_state = state;
                    self.update_download = None;
                    if restart {
                        actions.push(SettingsAction::RestartForUpdate);
                    }
                }
                Err(crossbeam_channel::TryRecvError::Empty) => {
                    let downloaded = dl.downloaded.load(std::sync::atomic::Ordering::Relaxed);
                    let total = dl.total.load(std::sync::atomic::Ordering::Relaxed);
                    if let crate::updates::UpdateCheckState::Downloading {
                        downloaded: d,
                        total: t,
                        ..
                    } = &mut self.update_state
                    {
                        *d = downloaded;
                        *t = total;
                    }
                    ui.ctx()
                        .request_repaint_after(std::time::Duration::from_millis(80));
                }
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    self.update_download = None;
                    self.update_state = crate::updates::UpdateCheckState::Error(
                        "Update download stopped".to_string(),
                    );
                }
            }
        }
        let log_path = crate::logging::log_file_path();
        let log_path_str = log_path.display().to_string();

        components::settings_group(ui, "About & Diagnostics", None, |ui| {
            // 1. cliprs version & license + manual update checker (zero background telemetry)
            components::settings_row(
                ui,
                "cliprs version",
                Some("MIT / Apache-2.0 · Zero telemetry"),
                |ui| {
                    ui.spacing_mut().item_spacing.x = SPACE_2;
                    render_mono_code_pill(ui, concat!("v", env!("CARGO_PKG_VERSION")));
                    match &self.update_state {
                        crate::updates::UpdateCheckState::Idle => {
                            if components::secondary_button(ui, None, "Check for updates").clicked()
                            {
                                self.update_state = crate::updates::UpdateCheckState::Checking;
                                self.update_rx = Some(crate::updates::spawn_update_check(env!(
                                    "CARGO_PKG_VERSION"
                                )));
                            }
                        }
                        crate::updates::UpdateCheckState::Checking => {
                            ui.label(
                                RichText::new("Checking…")
                                    .font(font_regular(12.0))
                                    .color(TEXT_MUTED),
                            );
                        }
                        crate::updates::UpdateCheckState::UpToDate(_) => {
                            ui.label(
                                RichText::new("Up to date")
                                    .font(font_regular(12.0))
                                    .color(TEXT_SECONDARY),
                            );
                            if components::secondary_button(ui, None, "Check again").clicked() {
                                self.update_state = crate::updates::UpdateCheckState::Checking;
                                self.update_rx = Some(crate::updates::spawn_update_check(env!(
                                    "CARGO_PKG_VERSION"
                                )));
                            }
                        }
                        crate::updates::UpdateCheckState::UpdateAvailable { tag, url, asset } => {
                            let release_url = url.clone();
                            let tag_clone = tag.clone();
                            let asset_clone = asset.clone();
                            if let Some(dl_asset) = asset_clone {
                                let label = format!("Update to {tag_clone}");
                                if components::primary_button(ui, None, &label).clicked() {
                                    self.update_state =
                                        crate::updates::UpdateCheckState::Downloading {
                                            tag: tag_clone.clone(),
                                            downloaded: 0,
                                            total: dl_asset.size,
                                        };
                                    self.update_download = Some(
                                        crate::updates::spawn_update_download(tag_clone, dl_asset),
                                    );
                                }
                                if components::secondary_button(ui, None, "Notes").clicked() {
                                    if let Err(err) = open_url_in_browser(&release_url) {
                                        actions.push(SettingsAction::ToastError(format!(
                                            "Failed to open release page: {err}"
                                        )));
                                    }
                                }
                            } else {
                                let label = format!("Get {tag_clone}");
                                if components::primary_button(ui, None, &label).clicked() {
                                    if let Err(err) = open_url_in_browser(&release_url) {
                                        actions.push(SettingsAction::ToastError(format!(
                                            "Failed to open release page: {err}"
                                        )));
                                    }
                                }
                            }
                        }
                        crate::updates::UpdateCheckState::Downloading {
                            tag,
                            downloaded,
                            total,
                        } => {
                            let text = if *total > 0 {
                                let pct = ((*downloaded as f64 / *total as f64) * 100.0)
                                    .clamp(0.0, 100.0);
                                format!("Downloading {tag}… {pct:.0}%")
                            } else {
                                format!("Downloading {tag}… {}", format_bytes(*downloaded))
                            };
                            ui.label(
                                RichText::new(text)
                                    .font(font_regular(12.0))
                                    .color(TEXT_SECONDARY),
                            );
                        }
                        crate::updates::UpdateCheckState::ReadyToRestart(tag) => {
                            ui.label(
                                RichText::new(format!("Restarting into {tag}…"))
                                    .font(font_regular(12.0))
                                    .color(STATUS_LIVE),
                            );
                        }
                        crate::updates::UpdateCheckState::OpenedInstaller(file_name) => {
                            ui.label(
                                RichText::new(format!("Opened {file_name}"))
                                    .font(font_regular(12.0))
                                    .color(TEXT_SECONDARY),
                            );
                            if components::secondary_button(ui, None, "Check again").clicked() {
                                self.update_state = crate::updates::UpdateCheckState::Checking;
                                self.update_rx = Some(crate::updates::spawn_update_check(env!(
                                    "CARGO_PKG_VERSION"
                                )));
                            }
                        }
                        crate::updates::UpdateCheckState::Error(msg) => {
                            ui.label(
                                RichText::new("Check failed")
                                    .font(font_regular(12.0))
                                    .color(DESTRUCTIVE),
                            )
                            .on_hover_text(msg);
                            if components::secondary_button(ui, None, "Retry").clicked() {
                                self.update_state = crate::updates::UpdateCheckState::Checking;
                                self.update_rx = Some(crate::updates::spawn_update_check(env!(
                                    "CARGO_PKG_VERSION"
                                )));
                            }
                        }
                    }
                    components::icon_widget(ui, Icon::Info, 15.0, TEXT_MUTED)
                        .on_hover_text("Native Rust game clipper — all media stays local");
                },
            );
            components::settings_divider(ui);

            // 2. Persistent logs & crash reports folder
            const ROW_PAD_Y: f32 = 10.0;
            ui.add_space(ROW_PAD_Y);

            let full_w = ui.available_width().max(200.0);
            let max_left_w = ((full_w - SPACE_4) * 0.62).max(140.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = SPACE_3;
                ui.allocate_ui_with_layout(
                    Vec2::new(max_left_w, 0.0),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_max_width(max_left_w);
                        ui.spacing_mut().item_spacing.y = 3.0;
                        ui.label(
                            RichText::new("Logs & crash reports")
                                .font(font_medium(13.0))
                                .color(TEXT_PRIMARY),
                        );
                        render_truncated_mono_path(ui, &log_path_str, max_left_w);
                    },
                );

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = SPACE_2;
                    if components::secondary_button(ui, Some(Icon::Folder), "Open logs folder")
                        .on_hover_text(crate::logging::logs_dir().display().to_string())
                        .clicked()
                    {
                        let dir = crate::logging::logs_dir();
                        let _ = std::fs::create_dir_all(&dir);
                        if let Err(err) = open_folder_selecting(&dir) {
                            actions.push(SettingsAction::ToastError(format!(
                                "Failed to open logs folder: {err}"
                            )));
                        }
                    }
                    let bundling = self.diag_bundle_rx.is_some();
                    let label = if bundling {
                        "Saving…"
                    } else {
                        "Save diagnostic bundle"
                    };
                    if ui
                        .add_enabled_ui(!bundling, |ui| {
                            components::secondary_button(ui, Some(Icon::Download), label)
                                .on_hover_text(
                                    "Save a redacted ZIP with system summary, cliprs.log, and crash report",
                                )
                        })
                        .inner
                        .clicked()
                    {
                        let default_name = crate::logging::default_diagnostic_bundle_filename();
                        let default_dir = self.draft.output_dir.clone();
                        let cfg = self.draft.clone();
                        let (tx, rx) = crossbeam_channel::bounded(1);
                        self.diag_bundle_rx = Some(rx);
                        let _ = std::thread::Builder::new()
                            .name("cliprs-diag-bundle".to_string())
                            .spawn(move || {
                                let picked = rfd::FileDialog::new()
                                    .set_title("Save cliprs diagnostic bundle")
                                    .set_directory(default_dir)
                                    .set_file_name(&default_name)
                                    .add_filter("ZIP archive", &["zip"])
                                    .save_file();
                                let Some(dest) = picked else {
                                    // User cancelled dialog — don't emit an error toast.
                                    return;
                                };
                                let res = crate::logging::export_diagnostic_bundle(&dest, &cfg)
                                    .map_err(|e| e.to_string());
                                let _ = tx.send(res);
                            });
                    }
                });
            });

            ui.add_space(ROW_PAD_Y);
        });
    }
}

// ============================================================================
// Grouped Inset Layout & Sub-Row Helpers
// ============================================================================

/// Renders a macOS inset settings group identical in surface/padding to [`components::settings_group`],
/// with a right-aligned custom action widget (such as a ghost button) in the group header.
fn settings_group_with_action(
    ui: &mut Ui,
    title: &str,
    add_header_action: impl FnOnce(&mut Ui),
    add_rows: impl FnOnce(&mut Ui),
) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 0.0;

        ui.horizontal(|ui| {
            ui.add_space(SPACE_1);
            ui.label(
                RichText::new(title)
                    .font(font_semibold(17.0))
                    .color(TEXT_PRIMARY),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                add_header_action(ui);
            });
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

fn render_audio_track_header(
    ui: &mut Ui,
    live_icon: Icon,
    muted_icon: Icon,
    title: &str,
    description: &str,
    track: &mut AudioTrackSettings,
) {
    ui.add_space(SPACE_3);

    ui.horizontal(|ui| {
        ui.set_min_height(36.0);
        ui.spacing_mut().item_spacing.x = SPACE_2;

        let icon = if track.muted { muted_icon } else { live_icon };
        let icon_color = if !track.enabled {
            TEXT_MUTED
        } else if track.muted {
            DESTRUCTIVE
        } else {
            TEXT_SECONDARY
        };
        components::icon_widget(ui, icon, 16.0, icon_color);

        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.label(
                RichText::new(title)
                    .font(font_medium(13.0))
                    .color(if track.enabled {
                        TEXT_PRIMARY
                    } else {
                        TEXT_SECONDARY
                    }),
            );
            ui.label(
                RichText::new(description)
                    .font(font_regular(12.0))
                    .color(if track.enabled {
                        TEXT_SECONDARY
                    } else {
                        TEXT_MUTED
                    }),
            );
        });

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = SPACE_2;
            let _ = components::toggle_switch(ui, &mut track.enabled);

            let mute_tooltip = if track.muted {
                "Unmute track"
            } else {
                "Mute track"
            };
            let mute_resp = ui
                .add_enabled_ui(track.enabled, |ui| {
                    components::icon_button(ui, icon, mute_tooltip, track.muted, false)
                })
                .inner;
            if track.enabled && mute_resp.clicked() {
                track.muted = !track.muted;
            }
        });
    });

    ui.add_space(SPACE_2);
}

fn render_audio_track_details(ui: &mut Ui, enabled: bool, add_contents: impl FnOnce(&mut Ui)) {
    ui.add_enabled_ui(enabled, |ui| {
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.add_space(AUDIO_SUBROW_INDENT);

            let inner_w = ui.available_width().max(160.0);
            ui.allocate_ui_with_layout(
                Vec2::new(inner_w, 0.0),
                Layout::top_down(Align::Min),
                |ui| {
                    ui.set_width(inner_w);
                    ui.spacing_mut().item_spacing.y = SPACE_2;
                    add_contents(ui);
                },
            );
        });
    });
    ui.add_space(SPACE_3);
}

fn render_subrow_layout(
    ui: &mut Ui,
    label: &str,
    description: Option<&str>,
    enabled: bool,
    add_control: impl FnOnce(&mut Ui),
) {
    let label_color = if enabled { TEXT_SECONDARY } else { TEXT_MUTED };
    let desc_color = TEXT_MUTED;

    ui.horizontal(|ui| {
        ui.set_min_height(32.0);
        ui.spacing_mut().item_spacing.x = SPACE_3;
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.label(
                RichText::new(label)
                    .font(font_medium(12.5))
                    .color(label_color),
            );
            if let Some(desc) = description {
                ui.label(
                    RichText::new(desc)
                        .font(font_regular(11.5))
                        .color(desc_color),
                );
            }
        });

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            add_control(ui);
        });
    });
}

fn render_device_subrow(
    ui: &mut Ui,
    id_salt: &str,
    label: &str,
    selected_id: &mut Option<String>,
    devices: &[AudioDeviceInfo],
    enabled: bool,
) {
    let mut options: Vec<(Option<String>, String)> = Vec::with_capacity(devices.len() + 1);
    options.push((None, "System default".to_string()));
    for dev in devices {
        let display = if dev.is_default {
            format!("{} (Default)", dev.name)
        } else {
            dev.name.clone()
        };
        options.push((Some(dev.id.clone()), display));
    }

    let selected_label = match selected_id.as_deref() {
        None => "System default".to_string(),
        Some(id) => devices
            .iter()
            .find(|d| d.id == id)
            .map(|d| {
                if d.is_default {
                    format!("{} (Default)", d.name)
                } else {
                    d.name.clone()
                }
            })
            .unwrap_or_else(|| format!("Saved device ({id})")),
    };

    render_subrow_layout(ui, label, None, enabled, |ui| {
        let drop_w = ui.available_width().clamp(180.0, 290.0);
        let _ = components::dropdown_select(
            ui,
            id_salt,
            selected_id,
            &selected_label,
            &options,
            drop_w,
        );
    });
}

fn render_gain_subrow(ui: &mut Ui, id_salt: &str, gain_db: &mut f32, enabled: bool) {
    render_subrow_layout(ui, "Gain", None, enabled, |ui| {
        ui.spacing_mut().item_spacing.x = SPACE_2;
        let clean_db = if gain_db.abs() < 0.05 { 0.0 } else { *gain_db };
        let readout_color = if enabled { TEXT_PRIMARY } else { TEXT_MUTED };
        render_mono_readout(ui, &format!("{clean_db:+.1} dB"), readout_color);

        let mut val = (*gain_db).clamp(-24.0, 12.0);
        if components::sleek_slider(ui, id_salt, &mut val, -24.0..=12.0, SLIDER_WIDTH).changed() {
            let snapped = (val * 2.0).round() * 0.5;
            *gain_db = if snapped.abs() < 0.05 {
                0.0
            } else {
                snapped.clamp(-24.0, 12.0)
            };
        }
    });
}

fn render_toggle_subrow(
    ui: &mut Ui,
    label: &str,
    description: &str,
    value: &mut bool,
    enabled: bool,
) {
    render_subrow_layout(ui, label, Some(description), enabled, |ui| {
        let _ = components::toggle_switch(ui, value);
    });
}

fn render_hotkey_settings_row(
    ui: &mut Ui,
    id_salt: &str,
    title: &str,
    description: &str,
    value: &mut String,
    required: bool,
    issue: Option<&str>,
) -> bool {
    let mut changed = false;
    let mut status = validate_hotkey_field(value, required);
    if let Some(msg) = issue {
        status = HotkeyValidation::Invalid(msg.to_string());
    }

    let unavailable = issue == Some("Unavailable");
    let hint = if unavailable {
        "Unavailable. Another app may be using this shortcut."
    } else {
        description
    };
    components::settings_row(ui, title, Some(hint), |ui| {
        ui.spacing_mut().item_spacing.x = SPACE_2;

        // Trailing fixed-width status slot keeps all hotkey controls vertically aligned.
        let (slot_rect, slot_resp) =
            ui.allocate_exact_size(Vec2::new(HOTKEY_STATUS_SLOT_WIDTH, 24.0), Sense::hover());
        match &status {
            HotkeyValidation::Valid => {
                if ui.is_rect_visible(slot_rect) {
                    let icon_rect = Rect::from_center_size(slot_rect.center(), Vec2::splat(15.0));
                    components::paint_icon(ui.painter(), icon_rect, Icon::Check, STATUS_LIVE, 1.85);
                }
                let _ = slot_resp.on_hover_text("Valid hotkey");
            }
            HotkeyValidation::Unbound => {
                if ui.is_rect_visible(slot_rect) {
                    let painter = ui.painter();
                    let galley =
                        painter.layout_no_wrap("Off".to_owned(), font_mono(10.5), TEXT_MUTED);
                    let pill_size = Vec2::new(32.0, 20.0);
                    let pill_rect = Rect::from_center_size(slot_rect.center(), pill_size);
                    painter.rect(
                        pill_rect,
                        CORNER_SM,
                        BG_CONTROL,
                        Stroke::new(1.0, BORDER_SUBTLE),
                        StrokeKind::Inside,
                    );
                    painter.galley(pill_rect.center() - galley.size() * 0.5, galley, TEXT_MUTED);
                }
                let _ = slot_resp.on_hover_text("Optional binding disabled");
            }
            HotkeyValidation::Invalid(msg) => {
                if ui.is_rect_visible(slot_rect) {
                    let icon_rect = Rect::from_center_size(slot_rect.center(), Vec2::splat(15.0));
                    components::paint_icon(
                        ui.painter(),
                        icon_rect,
                        Icon::AlertCircle,
                        DESTRUCTIVE,
                        1.75,
                    );
                }
                let _ = slot_resp.on_hover_text(msg);
            }
        }

        // Fixed-width clear slot beside optional bindings so all 4 keycap buttons stay aligned.
        let can_clear = !required && !value.trim().is_empty();
        if can_clear {
            let (clear_rect, clear_resp) =
                ui.allocate_exact_size(Vec2::splat(HOTKEY_CLEAR_SLOT_WIDTH), Sense::click());
            if clear_resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            if ui.is_rect_visible(clear_rect) {
                let hover_t = ui
                    .ctx()
                    .animate_bool_responsive(clear_resp.id.with("h"), clear_resp.hovered());
                if hover_t > 0.01 {
                    ui.painter().rect_filled(
                        clear_rect,
                        CORNER_SM,
                        BG_CONTROL.lerp_to_gamma(DESTRUCTIVE_SOFT, hover_t),
                    );
                }
                components::paint_icon(
                    ui.painter(),
                    Rect::from_center_size(clear_rect.center(), Vec2::splat(13.0)),
                    Icon::Close,
                    TEXT_MUTED.lerp_to_gamma(DESTRUCTIVE, hover_t),
                    1.6,
                );
            }
            if clear_resp.on_hover_text("Clear shortcut").clicked() {
                value.clear();
                changed = true;
            }
        } else {
            let _ = ui.allocate_exact_size(Vec2::splat(HOTKEY_CLEAR_SLOT_WIDTH), Sense::hover());
        }

        // Fixed 148px click-to-record tactile keycap button
        let recorder =
            components::hotkey_recorder(ui, id_salt, value, required, HOTKEY_FIELD_WIDTH);
        changed |= recorder.changed();
        if unavailable {
            if ui.button("Rebind").clicked() {
                components::start_rebind(ui.ctx(), recorder.id);
            }
            return;
        }

        // Concise DESTRUCTIVE inline error message beside the control when invalid
        if let HotkeyValidation::Invalid(ref msg) = status {
            let max_msg_w = ui.available_width().max(0.0);
            if max_msg_w >= 48.0 {
                let font = font_regular(11.5);
                let display = fit_text_head(ui.painter(), msg, &font, max_msg_w);
                ui.add(
                    egui::Label::new(RichText::new(display).font(font).color(DESTRUCTIVE))
                        .selectable(false),
                )
                .on_hover_text(msg);
            }
        }
    });

    changed
}

fn format_mb_compact(mb: f64) -> String {
    if mb >= 1000.0 {
        format!("{:.2} GB", mb / 1000.0)
    } else if mb >= 100.0 {
        format!("{mb:.0} MB")
    } else {
        format!("{mb:.1} MB")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CacheFeedback {
    Success(String),
    Error(String),
}

enum CacheTaskMessage {
    Scanned(StorageUsageReport),
    Cleared {
        scope: CacheClearScope,
        rebuild: bool,
        report: std::result::Result<CacheCleanupReport, String>,
    },
    CleanedUnused(std::result::Result<CacheCleanupReport, String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CacheBusyKind {
    Scanning,
    Clearing(CacheClearScope),
    Rebuilding,
    CleaningUnused,
}

#[derive(Default)]
struct CacheManagerState {
    folder: PathBuf,
    report: Option<StorageUsageReport>,
    checked_at: Option<std::time::Instant>,
    busy: Option<CacheBusyKind>,
    rx: Option<crossbeam_channel::Receiver<CacheTaskMessage>>,
    feedback: Option<CacheFeedback>,
}

impl CacheManagerState {
    fn is_busy(&self) -> bool {
        self.busy.is_some()
    }

    fn mark_stale(&mut self) {
        self.checked_at = None;
    }

    fn busy_label(&self) -> &'static str {
        match self.busy {
            Some(CacheBusyKind::Scanning) => "Scanning storage and cache…",
            Some(CacheBusyKind::Clearing(CacheClearScope::Thumbnails)) => {
                "Clearing thumbnail cache…"
            }
            Some(CacheBusyKind::Clearing(CacheClearScope::Metadata)) => "Clearing metadata cache…",
            Some(CacheBusyKind::Clearing(CacheClearScope::All)) => "Clearing all cache…",
            Some(CacheBusyKind::Rebuilding) => "Rebuilding library metadata…",
            Some(CacheBusyKind::CleaningUnused) => "Cleaning unused cache entries…",
            None => "",
        }
    }

    fn poll(&mut self, ctx: &egui::Context, clips_dir: &Path, actions: &mut Vec<SettingsAction>) {
        let Some(ref rx) = self.rx else {
            return;
        };
        match rx.try_recv() {
            Ok(msg) => {
                self.rx = None;
                self.busy = None;
                match msg {
                    CacheTaskMessage::Scanned(usage) => {
                        self.report = Some(usage);
                        self.checked_at = Some(std::time::Instant::now());
                    }
                    CacheTaskMessage::Cleared {
                        scope,
                        rebuild,
                        report,
                    } => match report {
                        Ok(r) => {
                            if rebuild {
                                self.feedback = Some(CacheFeedback::Success(
                                    format_cleanup_feedback("Rebuilding library metadata", &r),
                                ));
                                actions.push(SettingsAction::RebuildLibraryMetadata);
                            } else {
                                let label = match scope {
                                    CacheClearScope::Thumbnails => "thumbnail cache",
                                    CacheClearScope::Metadata => "metadata cache",
                                    CacheClearScope::All => "all cache",
                                };
                                self.feedback = Some(CacheFeedback::Success(
                                    format_cleanup_feedback(&format!("Cleared {label}"), &r),
                                ));
                                actions.push(SettingsAction::CacheCleared(scope));
                            }
                            self.start_scan(ctx, clips_dir);
                        }
                        Err(err) => {
                            self.feedback =
                                Some(CacheFeedback::Error(format!("Cache cleanup failed: {err}")));
                        }
                    },
                    CacheTaskMessage::CleanedUnused(report) => match report {
                        Ok(r) => {
                            self.feedback = Some(CacheFeedback::Success(format_cleanup_feedback(
                                "Cleaned unused cache entries",
                                &r,
                            )));
                            self.start_scan(ctx, clips_dir);
                        }
                        Err(err) => {
                            self.feedback =
                                Some(CacheFeedback::Error(format!("Cleanup failed: {err}")));
                        }
                    },
                }
            }
            Err(crossbeam_channel::TryRecvError::Disconnected) => {
                self.rx = None;
                self.busy = None;
                self.feedback = Some(CacheFeedback::Error(
                    "Storage task stopped unexpectedly".to_string(),
                ));
            }
            Err(crossbeam_channel::TryRecvError::Empty) => {}
        }
    }

    fn ensure_scan(&mut self, ctx: &egui::Context, clips_dir: &Path) {
        if self.is_busy() || clips_dir.as_os_str().is_empty() {
            return;
        }
        let needs_scan = self.folder != clips_dir
            || self.report.is_none()
            || self.checked_at.is_none_or(|t| t.elapsed().as_secs() >= 30);
        if needs_scan {
            self.start_scan(ctx, clips_dir);
        }
    }

    fn start_scan(&mut self, ctx: &egui::Context, clips_dir: &Path) {
        if self.folder != clips_dir {
            self.report = None;
            self.folder = clips_dir.to_path_buf();
        }
        self.busy = Some(CacheBusyKind::Scanning);
        let dir = clips_dir.to_path_buf();
        let ctx = ctx.clone();
        let (tx, rx) = crossbeam_channel::bounded(1);
        self.rx = Some(rx);
        std::thread::Builder::new()
            .name("cliprs-cache-scan".into())
            .spawn(move || {
                let usage = storage::scan_storage_usage(&dir);
                let _ = tx.send(CacheTaskMessage::Scanned(usage));
                ctx.request_repaint();
            })
            .ok();
    }

    fn start_clear(&mut self, ctx: &egui::Context, clips_dir: &Path, scope: CacheClearScope) {
        self.folder = clips_dir.to_path_buf();
        self.busy = Some(CacheBusyKind::Clearing(scope));
        self.feedback = None;
        let ctx = ctx.clone();
        let (tx, rx) = crossbeam_channel::bounded(1);
        self.rx = Some(rx);
        std::thread::Builder::new()
            .name("cliprs-cache-clear".into())
            .spawn(move || {
                let res = storage::clear_cache(scope).map_err(|e| e.to_string());
                let _ = tx.send(CacheTaskMessage::Cleared {
                    scope,
                    rebuild: false,
                    report: res,
                });
                ctx.request_repaint();
            })
            .ok();
    }

    fn start_rebuild(&mut self, ctx: &egui::Context, clips_dir: &Path) {
        self.folder = clips_dir.to_path_buf();
        self.busy = Some(CacheBusyKind::Rebuilding);
        self.feedback = None;
        let ctx = ctx.clone();
        let (tx, rx) = crossbeam_channel::bounded(1);
        self.rx = Some(rx);
        std::thread::Builder::new()
            .name("cliprs-cache-rebuild".into())
            .spawn(move || {
                let res =
                    storage::clear_cache(CacheClearScope::Metadata).map_err(|e| e.to_string());
                let _ = tx.send(CacheTaskMessage::Cleared {
                    scope: CacheClearScope::Metadata,
                    rebuild: true,
                    report: res,
                });
                ctx.request_repaint();
            })
            .ok();
    }

    fn start_clean_unused(&mut self, ctx: &egui::Context, clips_dir: &Path) {
        self.folder = clips_dir.to_path_buf();
        self.busy = Some(CacheBusyKind::CleaningUnused);
        self.feedback = None;
        let dir = clips_dir.to_path_buf();
        let ctx = ctx.clone();
        let (tx, rx) = crossbeam_channel::bounded(1);
        self.rx = Some(rx);
        std::thread::Builder::new()
            .name("cliprs-cache-clean".into())
            .spawn(move || {
                let res = storage::clean_orphaned_cache(&dir).map_err(|e| e.to_string());
                let _ = tx.send(CacheTaskMessage::CleanedUnused(res));
                ctx.request_repaint();
            })
            .ok();
    }
}

fn format_cleanup_feedback(prefix: &str, report: &CacheCleanupReport) -> String {
    let base = if report.removed_files == 0 {
        format!("{prefix} — nothing to remove")
    } else {
        let word = if report.removed_files == 1 {
            "entry"
        } else {
            "entries"
        };
        format!(
            "{prefix} — removed {} {word}, freed {}",
            report.removed_files,
            format_bytes(report.reclaimed_bytes)
        )
    };
    if report.skipped_unsafe > 0 {
        format!("{base} (skipped {} unsafe item(s))", report.skipped_unsafe)
    } else {
        base
    }
}

#[derive(Default)]
struct DiskStatus {
    folder: PathBuf,
    checked: Option<std::time::Instant>,
    pending: Option<crossbeam_channel::Receiver<Option<u64>>>,
    free: Option<u64>,
}

impl DiskStatus {
    fn show(&mut self, ui: &mut Ui, folder: &Path) {
        if folder.as_os_str().is_empty() {
            return;
        }
        if let Some(rx) = &self.pending {
            match rx.try_recv() {
                Ok(free) => {
                    self.free = free;
                    self.pending = None;
                }
                Err(crossbeam_channel::TryRecvError::Disconnected) => self.pending = None,
                Err(_) => {}
            }
        }
        if self.pending.is_none()
            && (self.folder != folder || self.checked.is_none_or(|t| t.elapsed().as_secs() >= 15))
        {
            self.checked = Some(std::time::Instant::now());
            if self.folder != folder {
                self.free = None;
            }
            self.folder = folder.to_owned();
            let path = folder.to_owned();
            let ctx = ui.ctx().clone();
            let (tx, rx) = crossbeam_channel::bounded(1);
            self.pending = Some(rx);
            std::thread::spawn(move || {
                let _ = tx.send(cliprs_common::storage::available(&path));
                ctx.request_repaint();
            });
        }
        let (msg, color) = match self.free.filter(|_| self.folder == folder) {
            Some(n) if n < cliprs_common::storage::LOW_SPACE => (
                format!(
                    "Low disk space · {} free. Free space or change the clips folder.",
                    format_bytes(n)
                ),
                STATUS_WARNING,
            ),
            Some(n) => (
                format!("{} available on the clips drive", format_bytes(n)),
                TEXT_MUTED,
            ),
            None if self.pending.is_some() => ("Checking disk space…".into(), TEXT_MUTED),
            None => ("Available space unknown".into(), TEXT_MUTED),
        };
        ui.label(RichText::new(msg).color(color).font(font_regular(12.0)));
    }
}

fn render_storage_estimate_strip(ui: &mut Ui, cfg: &AppConfig, est: &StorageEstimate) {
    let duration_label = format!("Est. clip ({}s)", cfg.buffer.duration_secs);
    let clip_val = format!("~{}", format_mb_compact(est.clip_mb));
    let min_val = format!("~{}/min", format_mb_compact(est.mb_per_minute));
    let ten_val = format!("~{}", format_mb_compact(est.ten_clips_mb));
    let ram_val = format!("~{:.0} / {} MB", est.ram_mib, cfg.buffer.max_memory_mb);
    let ram_color = if est.exceeds_ram_cap {
        STATUS_WARNING
    } else {
        TEXT_PRIMARY
    };

    ui.add_space(SPACE_1);
    Frame::NONE
        .fill(BG_INPUT)
        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
        .corner_radius(CORNER_SM)
        .inner_margin(Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(SPACE_4, SPACE_1);
                render_estimate_metric(ui, &duration_label, &clip_val, TEXT_PRIMARY);
                render_estimate_metric(ui, "Per minute", &min_val, TEXT_SECONDARY);
                render_estimate_metric(ui, "10 clips", &ten_val, TEXT_SECONDARY);
                render_estimate_metric(ui, "Buffer RAM", &ram_val, ram_color);
                if cfg.auto_compress {
                    render_mono_code_pill(ui, "40% auto-compress");
                }
            });
        });
    ui.add_space(SPACE_2);
}

fn render_estimate_metric(ui: &mut Ui, label: &str, value: &str, value_color: Color32) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 1.0;
        ui.label(
            RichText::new(label)
                .font(font_regular(10.5))
                .color(TEXT_MUTED),
        );
        ui.label(
            RichText::new(value)
                .font(font_mono(11.5))
                .color(value_color),
        );
    });
}

fn render_mono_readout(ui: &mut Ui, text: &str, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(VALUE_READOUT_WIDTH, 20.0), Sense::hover());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let galley = painter.layout_no_wrap(text.to_owned(), font_mono(12.0), color);
        let pos = Pos2::new(
            rect.right() - galley.size().x,
            rect.center().y - galley.size().y * 0.5,
        );
        painter.galley(pos, galley, color);
    }
}

fn render_validation_error_pill(ui: &mut Ui, err: &str, max_width: f32) {
    let font = font_medium(11.5);
    // Horizontal chrome: 10px left pad + 13px icon + 6px gap + 10px right pad = 39px
    let text_budget = (max_width - 39.0).max(24.0);
    let display = fit_text_head(ui.painter(), err, &font, text_budget);
    let text_galley = ui.painter().layout_no_wrap(display, font, DESTRUCTIVE);
    let pill_w = (39.0 + text_galley.size().x).min(max_width);

    let (rect, resp) = ui.allocate_exact_size(Vec2::new(pill_w, 26.0), Sense::hover());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        painter.rect(
            rect,
            CORNER_PILL,
            DESTRUCTIVE_SOFT,
            Stroke::new(1.0, DESTRUCTIVE_BORDER),
            StrokeKind::Inside,
        );
        let icon_rect = Rect::from_center_size(
            Pos2::new(rect.left() + 10.0 + 6.5, rect.center().y),
            Vec2::splat(13.0),
        );
        components::paint_icon(painter, icon_rect, Icon::AlertCircle, DESTRUCTIVE, 1.65);

        let text_pos = Pos2::new(
            rect.left() + 29.0,
            rect.center().y - text_galley.size().y * 0.5,
        );
        painter.galley(text_pos, text_galley, DESTRUCTIVE);
    }
    let _ = resp.on_hover_text(err);
}

fn render_inline_warning_banner(ui: &mut Ui, message: &str) {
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
                components::icon_widget(ui, Icon::AlertCircle, 14.0, STATUS_WARNING);
                ui.label(
                    RichText::new(message)
                        .font(font_regular(12.0))
                        .color(STATUS_WARNING),
                );
            });
        });
}

fn render_inline_error_banner(ui: &mut Ui, message: &str) {
    Frame::NONE
        .fill(DESTRUCTIVE_SOFT)
        .stroke(Stroke::new(1.0, DESTRUCTIVE_BORDER))
        .corner_radius(CORNER_CONTROL)
        .inner_margin(Margin::symmetric(SPACE_3 as i8, SPACE_2 as i8))
        .shadow(Shadow::NONE)
        .show(ui, |ui| {
            let inner_w = ui.available_width().max(120.0);
            ui.set_width(inner_w);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = SPACE_2;
                components::icon_widget(ui, Icon::AlertCircle, 14.0, DESTRUCTIVE);
                ui.allocate_ui_with_layout(
                    Vec2::new((inner_w - 24.0).max(80.0), 0.0),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(message)
                                    .font(font_regular(12.0))
                                    .color(TEXT_PRIMARY),
                            )
                            .wrap(),
                        );
                    },
                );
            });
        });
}

fn render_mono_code_pill(ui: &mut Ui, text: &str) {
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font_mono(11.5), TEXT_SECONDARY);
    let desired = Vec2::new(galley.size().x + 20.0, 30.0);
    let (rect, resp) = ui.allocate_exact_size(desired, Sense::hover());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        painter.rect(
            rect,
            CORNER_CONTROL,
            BG_INPUT,
            Stroke::new(1.0, BORDER_SUBTLE),
            StrokeKind::Inside,
        );
        painter.galley(
            Pos2::new(rect.left() + 10.0, rect.center().y - galley.size().y * 0.5),
            galley,
            TEXT_SECONDARY,
        );
    }
    let _ = resp.on_hover_text(text);
}

fn format_nestrip_quota_summary(stats: &NestripFileStats) -> String {
    let file_word = if stats.total_files == 1 {
        "file"
    } else {
        "files"
    };
    if stats.max_quota > 0 {
        format!(
            "{} / {} used · {} {file_word}",
            format_bytes(stats.used_quota),
            format_bytes(stats.max_quota),
            stats.total_files
        )
    } else {
        format!(
            "{} used · {} {file_word}",
            format_bytes(stats.total_size),
            stats.total_files
        )
    }
}

fn render_truncated_mono_path(ui: &mut Ui, full_path: &str, max_width: f32) {
    if max_width < 48.0 || full_path.is_empty() {
        return;
    }
    let font = font_mono(11.5);
    let display = fit_mono_tail(ui.painter(), full_path, &font, max_width);
    ui.add(egui::Label::new(RichText::new(display).font(font).color(TEXT_MUTED)).selectable(false))
        .on_hover_text(full_path);
}

fn fit_mono_tail(painter: &Painter, text: &str, font: &FontId, max_width: f32) -> String {
    let full_w = painter
        .layout_no_wrap(text.to_owned(), font.clone(), TEXT_MUTED)
        .size()
        .x;
    if full_w <= max_width {
        return text.to_owned();
    }
    let char_w = painter
        .layout_no_wrap("0".to_owned(), font.clone(), TEXT_MUTED)
        .size()
        .x
        .max(6.0);
    let max_chars = ((max_width / char_w).floor() as usize).max(4);
    truncate_tail_chars(text, max_chars)
}

fn fit_text_head(painter: &Painter, text: &str, font: &FontId, max_width: f32) -> String {
    if max_width <= 0.0 || text.is_empty() {
        return String::new();
    }
    let full_w = painter
        .layout_no_wrap(text.to_owned(), font.clone(), TEXT_PRIMARY)
        .size()
        .x;
    if full_w <= max_width {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let candidate: String = chars[..mid]
            .iter()
            .copied()
            .chain(std::iter::once('…'))
            .collect();
        let w = painter
            .layout_no_wrap(candidate, font.clone(), TEXT_PRIMARY)
            .size()
            .x;
        if w <= max_width {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    chars[..lo]
        .iter()
        .copied()
        .chain(std::iter::once('…'))
        .collect()
}

fn truncate_tail_chars(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars || max_chars == 0 {
        return text.to_owned();
    }
    if max_chars == 1 {
        return "…".to_owned();
    }
    let skip = total.saturating_sub(max_chars - 1);
    let tail: String = text.chars().skip(skip).collect();
    format!("…{tail}")
}

fn detect_duplicate_hotkeys(specs: &[&str; 8]) -> [bool; 8] {
    let mut seen = HashSet::new();
    let mut duplicates = [false; 8];
    for (idx, spec) in specs.iter().enumerate() {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(parsed) = parse_hotkey(trimmed) {
            if !seen.insert(parsed.id()) {
                duplicates[idx] = true;
            }
        }
    }
    duplicates
}

/// Build the encoder preference list showing only hardware encoders actually detected on this
/// machine (`Auto` + detected GPU vendors + `Software`), while preserving a saved preference from
/// another PC so it renders visibly as unavailable instead of disappearing silently.
fn available_encoder_preferences(
    detected: &[EncoderDescriptor],
    current: EncoderPreference,
) -> Vec<EncoderPreference> {
    let mut options = vec![EncoderPreference::Auto];
    for candidate in [
        EncoderPreference::Nvenc,
        EncoderPreference::Amf,
        EncoderPreference::QuickSync,
    ] {
        let present = detected
            .iter()
            .any(|enc| enc.is_hardware && enc.preference == candidate);
        if present || current == candidate {
            options.push(candidate);
        }
    }
    options.push(EncoderPreference::Software);
    options
}

/// Return a user-facing warning when recording will fall back to CPU software encoding
/// (especially for AV1 without native hardware AV1 support) or when a saved GPU vendor is absent.
fn software_encoding_warning(
    codec: VideoCodec,
    preference: EncoderPreference,
    detected: &[EncoderDescriptor],
) -> Option<String> {
    let has_any_hw = detected.iter().any(|enc| enc.is_hardware);
    if codec == VideoCodec::Av1 && !has_any_hw {
        return Some(
            "No hardware AV1 encoder detected — recording will use CPU software encoding (high CPU usage, possible frame drops). Consider H.264 or HEVC."
                .to_string(),
        );
    }
    if preference == EncoderPreference::Software {
        return Some(
            "Software (CPU) encoding selected — uses significantly more CPU during gameplay than hardware encoding."
                .to_string(),
        );
    }
    if matches!(
        preference,
        EncoderPreference::Nvenc | EncoderPreference::Amf | EncoderPreference::QuickSync
    ) {
        let selected_present = detected
            .iter()
            .any(|enc| enc.is_hardware && enc.preference == preference);
        if !selected_present {
            return Some(
                "Selected hardware encoder is not available on this GPU — Auto fallback will be used."
                    .to_string(),
            );
        }
    }
    None
}

fn encoder_preference_label(pref: EncoderPreference, detected: &[EncoderDescriptor]) -> String {
    let hw_tag = |enc: &EncoderDescriptor| if enc.is_hardware { "[HW]" } else { "[SW]" };

    match pref {
        EncoderPreference::Auto => {
            if let Some(best) = detected.first() {
                format!("Auto · {} {}", hw_tag(best), best.name)
            } else {
                "Auto (Software fallback)".to_string()
            }
        }
        EncoderPreference::Nvenc => {
            if let Some(enc) = detected
                .iter()
                .find(|e| e.preference == EncoderPreference::Nvenc)
            {
                format!("{} {}", hw_tag(enc), enc.name)
            } else {
                "[HW] NVIDIA NVENC (unavailable)".to_string()
            }
        }
        EncoderPreference::Amf => {
            if let Some(enc) = detected
                .iter()
                .find(|e| e.preference == EncoderPreference::Amf)
            {
                format!("{} {}", hw_tag(enc), enc.name)
            } else {
                "[HW] AMD AMF (unavailable)".to_string()
            }
        }
        EncoderPreference::QuickSync => {
            if let Some(enc) = detected
                .iter()
                .find(|e| e.preference == EncoderPreference::QuickSync)
            {
                format!("{} {}", hw_tag(enc), enc.name)
            } else {
                "[HW] Intel QuickSync (unavailable)".to_string()
            }
        }
        EncoderPreference::Software => {
            if let Some(enc) = detected.iter().find(|e| !e.is_hardware) {
                format!("[SW] {}", enc.name)
            } else {
                "[SW] Software (CPU fallback)".to_string()
            }
        }
    }
}

// ============================================================================
// Pure Settings Validation & Diffing Helpers (Unit-Tested)
// ============================================================================

/// Validate an individual hotkey string using `crate::hotkey::parse_hotkey`.
pub fn validate_hotkey_field(spec: &str, required: bool) -> HotkeyValidation {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        if required {
            return HotkeyValidation::Invalid("Save Clip hotkey cannot be empty".to_string());
        }
        return HotkeyValidation::Unbound;
    }
    match parse_hotkey(trimmed) {
        Ok(_) => HotkeyValidation::Valid,
        Err(err) => HotkeyValidation::Invalid(err.to_string()),
    }
}

/// Validate all hotkey bindings (required `save_clip`, syntax via `parse_hotkey`, and uniqueness).
pub fn validate_hotkeys_only(hotkeys: &HotkeyConfig) -> std::result::Result<(), String> {
    let mut seen_ids = HashSet::new();
    let bindings = [
        ("Save Clip", hotkeys.save_clip.as_str(), true),
        ("Toggle Recording", hotkeys.toggle_recording.as_str(), false),
        ("Toggle Mic Mute", hotkeys.toggle_mic_mute.as_str(), false),
        ("Open Library", hotkeys.open_library.as_str(), false),
        ("Open Latest Clip", hotkeys.open_latest_clip.as_str(), false),
        ("Save Screenshot", hotkeys.save_screenshot.as_str(), false),
        ("Quick save A", hotkeys.quick_save[0].as_str(), false),
        ("Quick save B", hotkeys.quick_save[1].as_str(), false),
    ];

    for (name, spec, required) in bindings {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            if required {
                return Err(format!("{name} hotkey cannot be empty"));
            }
            continue;
        }
        let parsed = parse_hotkey(trimmed).map_err(|e| format!("{name}: {e}"))?;
        if !seen_ids.insert(parsed.id()) {
            return Err(format!(
                "Duplicate hotkey '{trimmed}' assigned to {name}; shortcuts must be unique"
            ));
        }
    }

    Ok(())
}

/// Validate the full settings draft including core `AppConfig::validate()` and all hotkey bindings
/// plus duplicate hotkey conflict detection.
pub fn validate_settings_draft(config: &AppConfig) -> std::result::Result<(), String> {
    config.validate().map_err(|e| e.to_string())?;
    validate_hotkeys_only(&config.hotkeys)?;
    Ok(())
}

/// Returns `true` when transitioning from `old` to `new` requires restarting [`crate::RecordingPipeline`].
///
/// Changes strictly to hotkeys, chime, clipboard-on-save, start-minimized, or autostart do not
/// require interrupting the live replay buffer. Changes to `capture`, `encoder`, `buffer`, `audio`,
/// or `output_dir` restart the pipeline so the new settings take effect immediately.
pub fn needs_pipeline_restart(old: &AppConfig, new: &AppConfig) -> bool {
    old.auto_compress != new.auto_compress
        || old.clip_everything != new.clip_everything
        || old.capture != new.capture
        || old.encoder != new.encoder
        || old.buffer != new.buffer
        || old.audio != new.audio
        || old.output_dir != new.output_dir
}

/// Parse a comma-separated list of executable names (e.g. `"Discord.exe, ts3client_win64.exe"`).
pub fn parse_process_name_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

/// Join executable names into a compact comma-separated string for text inputs.
pub fn format_process_name_list(names: &[String]) -> String {
    names.join(", ")
}

#[cfg(test)]
mod tests {
    use cliprs_encoder::EncoderVendor;

    use super::*;
    use crate::ui::theme::{apply_cliprs_theme, BG_CANVAS};

    #[test]
    fn validates_hotkeys_and_rejects_duplicates_or_invalid_specs() {
        let mut cfg = AppConfig::default();
        cfg.hotkeys.save_clip = "F8".to_string();
        assert!(validate_settings_draft(&cfg).is_ok());

        // Empty save_clip rejected
        cfg.hotkeys.save_clip = "   ".to_string();
        assert!(validate_settings_draft(&cfg).is_err());

        // Invalid key token rejected
        cfg.hotkeys.save_clip = "Ctrl+NotAKey".to_string();
        assert!(validate_settings_draft(&cfg).is_err());

        // Duplicate binding rejected
        cfg.hotkeys.save_clip = "F8".to_string();
        cfg.hotkeys.toggle_recording = "f8".to_string();
        let dup_err = validate_settings_draft(&cfg).unwrap_err();
        assert!(dup_err.contains("Duplicate hotkey"));

        // Optional bindings may be left empty
        cfg.hotkeys.toggle_recording.clear();
        cfg.hotkeys.toggle_mic_mute.clear();
        cfg.hotkeys.open_library.clear();
        assert!(validate_settings_draft(&cfg).is_ok());
    }

    #[test]
    fn detects_when_pipeline_restart_is_required() {
        let base = AppConfig::default();

        let mut ui_only = base.clone();
        ui_only.play_save_chime = !base.play_save_chime;
        ui_only.hotkeys.save_clip = "F8".to_string();
        ui_only.start_minimized = !base.start_minimized;
        ui_only.close_to_tray = !base.close_to_tray;
        ui_only.overlay.enabled = !base.overlay.enabled;
        ui_only.overlay.position = OverlayPosition::BottomRight;
        ui_only.nestrip.auto_upload = !base.nestrip.auto_upload;
        ui_only.nestrip.copy_url_on_upload = !base.nestrip.copy_url_on_upload;
        ui_only.nestrip.server = NestripServer::Beta;
        ui_only.nestrip.auth_mode = NestripAuthMode::ApiKey;
        ui_only.nestrip.client_id = "demo-client-id".to_string();
        assert!(!needs_pipeline_restart(&base, &ui_only));

        let mut mode = base.clone();
        mode.clip_everything = true;
        assert!(needs_pipeline_restart(&base, &mode));
        let mut storage = base.clone();
        storage.auto_compress = true;
        assert!(needs_pipeline_restart(&base, &storage));
        assert_eq!(storage.video_bitrate_kbps(), 4000);
        assert!(storage.estimated_clip_mb() < base.estimated_clip_mb() * 0.5);

        let mut encoder_changed = base.clone();
        encoder_changed.encoder.bitrate_kbps = 16_000;
        assert!(needs_pipeline_restart(&base, &encoder_changed));

        let mut buffer_changed = base.clone();
        buffer_changed.buffer.duration_secs = 60;
        assert!(needs_pipeline_restart(&base, &buffer_changed));

        let mut audio_changed = base.clone();
        audio_changed.audio.microphone.noise_suppression = !base.audio.microphone.noise_suppression;
        assert!(needs_pipeline_restart(&base, &audio_changed));
    }

    #[test]
    fn parses_and_formats_voice_chat_process_names() {
        let parsed =
            parse_process_name_list(" Discord.exe, , DiscordPTB.exe , ts3client_win64.exe ");
        assert_eq!(
            parsed,
            vec!["Discord.exe", "DiscordPTB.exe", "ts3client_win64.exe"]
        );
        assert_eq!(
            format_process_name_list(&parsed),
            "Discord.exe, DiscordPTB.exe, ts3client_win64.exe"
        );
    }

    #[test]
    fn formats_encoder_preferences_with_hw_and_sw_tags() {
        let detected = vec![
            EncoderDescriptor {
                id: "mf-h264-nvenc".to_string(),
                name: "NVIDIA H.264 Encoder MFT".to_string(),
                codec: VideoCodec::H264,
                vendor: EncoderVendor::Nvenc,
                preference: EncoderPreference::Nvenc,
                is_hardware: true,
            },
            EncoderDescriptor {
                id: "pure-rust-h264".to_string(),
                name: "Pure-Rust H.264 Fallback".to_string(),
                codec: VideoCodec::H264,
                vendor: EncoderVendor::Software,
                preference: EncoderPreference::Software,
                is_hardware: false,
            },
        ];

        assert_eq!(
            encoder_preference_label(EncoderPreference::Auto, &detected),
            "Auto · [HW] NVIDIA H.264 Encoder MFT"
        );
        assert_eq!(
            encoder_preference_label(EncoderPreference::Nvenc, &detected),
            "[HW] NVIDIA H.264 Encoder MFT"
        );
        assert_eq!(
            encoder_preference_label(EncoderPreference::Software, &detected),
            "[SW] Pure-Rust H.264 Fallback"
        );

        // NVENC-only system must NOT offer AMD AMF or Intel QuickSync.
        let opts = available_encoder_preferences(&detected, EncoderPreference::Auto);
        assert_eq!(
            opts,
            vec![
                EncoderPreference::Auto,
                EncoderPreference::Nvenc,
                EncoderPreference::Software
            ]
        );
        // Saved unavailable preference remains visible for clarity and triggers warning.
        let opts_missing = available_encoder_preferences(&detected, EncoderPreference::Amf);
        assert!(opts_missing.contains(&EncoderPreference::Amf));
        assert!(encoder_preference_label(EncoderPreference::Amf, &detected).contains("unavailable"));
        assert!(
            software_encoding_warning(VideoCodec::H264, EncoderPreference::Amf, &detected)
                .is_some()
        );
        assert!(
            software_encoding_warning(VideoCodec::H264, EncoderPreference::Auto, &detected)
                .is_none()
        );
        assert!(software_encoding_warning(VideoCodec::Av1, EncoderPreference::Auto, &[]).is_some());
        assert!(software_encoding_warning(
            VideoCodec::H264,
            EncoderPreference::Software,
            &detected
        )
        .is_some());
    }

    #[test]
    fn truncates_long_paths_preserving_tail_safely() {
        let path = "/Users/alex/Library/Application Support/org.cliprs.cliprs/config.toml";
        let truncated = truncate_tail_chars(path, 20);
        assert!(truncated.starts_with('…'));
        assert!(truncated.ends_with("cliprs/config.toml"));
        assert_eq!(truncated.chars().count(), 20);
        assert_eq!(truncate_tail_chars("config.toml", 20), "config.toml");
    }

    #[test]
    fn headless_smoke_renders_settings_view_at_wide_and_narrow_widths() {
        let ctx = egui::Context::default();
        apply_cliprs_theme(&ctx);
        let cfg = AppConfig::default();
        let config_path =
            PathBuf::from("/Users/test/Library/Application Support/cliprs/config.toml");
        let mut view = SettingsView::new(&cfg);
        let disconnected = NestripUiStatus::default();

        for (section, _) in SECTIONS {
            view.section = section;
            for (w, h) in [(1080.0, 800.0), (740.0, 620.0)] {
                let input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h))),
                    ..Default::default()
                };
                let mut output = ctx.run_ui(input, |ui| {
                    egui::CentralPanel::default()
                        .frame(Frame::NONE.fill(BG_CANVAS))
                        .show(ui, |ui| {
                            let actions = view.show(ui, &cfg, &config_path, &disconnected);
                            assert!(actions.is_empty());
                        });
                });
                assert!(!output.shapes.is_empty());
                output.textures_delta.clear();
            }
        }
        view.open_sharing();
        // Exercise connected, connecting, API key, and error states in Cloud Upload card.
        let connected = NestripUiStatus {
            connected: true,
            connecting: false,
            verifying: false,
            loading_folders: false,
            username: Some("acepilot".to_string()),
            stats: Some(NestripFileStats {
                total_files: 42,
                total_size: 1_288_490_188,
                used_quota: 1_288_490_188,
                max_quota: 53_687_091_200,
            }),
            folders: vec![NestripFolder {
                id: "folder-1".to_string(),
                name: "Valorant".to_string(),
                slug: Some("valorant".to_string()),
                created_at: None,
                updated_at: None,
                file_count: 14,
                public: false,
            }],
            last_error: Some("Simulated token warning".to_string()),
        };
        let connecting = NestripUiStatus {
            connecting: true,
            ..NestripUiStatus::default()
        };

        // Exercise validation error pill, unbound hotkey pill, and invalid inline message paths.
        view.draft.hotkeys.save_clip = "Ctrl+NotAKey".to_string();
        view.draft.hotkeys.open_library.clear();
        view.audio_enum_error = Some("Simulated device scan warning".to_string());
        for (mode, status) in [
            (NestripAuthMode::OAuth, &connected),
            (NestripAuthMode::ApiKey, &connecting),
        ] {
            view.draft.nestrip.auth_mode = mode;
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(740.0, 620.0))),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(BG_CANVAS))
                    .show(ui, |ui| {
                        let actions = view.show(ui, &cfg, &config_path, status);
                        assert!(actions.is_empty());
                    });
            });
            assert!(!output.shapes.is_empty());
            output.textures_delta.clear();
        }

        // Verify redacted Debug on secret-carrying SettingsAction variants.
        let secret_action = SettingsAction::SaveNestripSecrets {
            client_secret: "super-secret-oauth-val".to_string(),
            api_key: "super-secret-api-key".to_string(),
        };
        let debug_str = format!("{secret_action:?}");
        assert!(!debug_str.contains("super-secret-oauth-val"));
        assert!(!debug_str.contains("super-secret-api-key"));
        assert!(debug_str.contains("[REDACTED]"));

        // Verify quota summary formatting handles bounded, unbounded, and singular file counts.
        let bounded = NestripFileStats {
            total_files: 42,
            total_size: 1_288_490_188,
            used_quota: 1_288_490_188,
            max_quota: 53_687_091_200,
        };
        assert!(format_nestrip_quota_summary(&bounded).contains("42 files"));
        assert!(format_nestrip_quota_summary(&bounded).contains('/'));

        let unbounded = NestripFileStats {
            total_files: 1,
            total_size: 10_485_760,
            used_quota: 0,
            max_quota: 0,
        };
        assert_eq!(
            format_nestrip_quota_summary(&unbounded),
            "10.0 MB used · 1 file"
        );

        // Verify syncing & reverting secret fields keeps draft aligned with saved credentials.
        let creds = NestripCredentials {
            client_secret: "saved-secret".to_string(),
            api_key: "saved-key".to_string(),
            ..NestripCredentials::default()
        };
        view.sync_nestrip_credentials(&creds);
        view.nestrip_client_secret = "edited-secret".to_string();
        view.reset_from(&cfg);
        assert_eq!(view.nestrip_client_secret, "saved-secret");
        assert_eq!(view.nestrip_api_key, "saved-key");
    }

    #[test]
    fn settings_emits_apply_hotkeys_immediately_on_record_clear_and_default_reset() {
        let ctx = egui::Context::default();
        apply_cliprs_theme(&ctx);

        let mut cfg = AppConfig::default();
        cfg.hotkeys.save_clip = "Alt+F10".to_string();
        cfg.hotkeys.toggle_recording = "Alt+F9".to_string();
        cfg.hotkeys.toggle_mic_mute = "Alt+M".to_string();
        cfg.hotkeys.open_library = "Alt+F11".to_string();

        let config_path = PathBuf::from("/tmp/cliprs_test_config.toml");
        let mut view = SettingsView::new(&cfg);
        let status = NestripUiStatus::default();

        view.section = Section::Hotkeys;
        let run_settings = |ctx: &egui::Context,
                            view: &mut SettingsView,
                            active: &AppConfig,
                            mut events: Vec<egui::Event>,
                            modifiers: egui::Modifiers|
         -> Vec<SettingsAction> {
            events.insert(0, egui::Event::ModifiersChanged(modifiers));
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1080.0, 2600.0))),
                events,
                ..Default::default()
            };
            let mut emitted = Vec::new();
            let mut output = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(BG_CANVAS))
                    .show(ui, |ui| {
                        emitted = view.show(ui, active, &config_path, &status);
                    });
            });
            output.textures_delta.clear();
            emitted
        };

        let click_at = |ctx: &egui::Context,
                        view: &mut SettingsView,
                        active: &AppConfig,
                        pos: Pos2|
         -> Vec<SettingsAction> {
            let _ = run_settings(
                ctx,
                view,
                active,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                egui::Modifiers::NONE,
            );
            run_settings(
                ctx,
                view,
                active,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                egui::Modifiers::NONE,
            )
        };

        // Simulate an OS reservation so the alternative entry point is exercised too.
        view.unavailable_keys.push(cfg.hotkeys.save_clip.clone());
        // Initial render so widgets register their exact rects.
        assert!(run_settings(&ctx, &mut view, &cfg, vec![], egui::Modifiers::NONE).is_empty());

        // Locate the Save Clip hotkey recorder widget directly via ctx memory/response rect by
        // scanning the rendered hotkey row region cleanly: render once more and find the exact
        // widget rect from `hotkey_recorder`'s persistent ID (`settings_hotkey_save_clip`).
        let mut save_clip_rect = Rect::NOTHING;
        let mut reset_btn_rect = Rect::NOTHING;
        let probe_input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1080.0, 2600.0))),
            ..Default::default()
        };
        let mut probe_out = ctx.run_ui(probe_input, |ui| {
            egui::CentralPanel::default()
                .frame(Frame::NONE.fill(BG_CANVAS))
                .show(ui, |ui| {
                    let _ = view.show(ui, &cfg, &config_path, &status);
                });
        });
        let reset_label = format!("Use {DEFAULT_SAVE_CLIP_HOTKEY} default");
        let mut toggle_rec_rect = Rect::NOTHING;
        for clipped in &probe_out.shapes {
            if let egui::Shape::Text(text_shape) = &clipped.shape {
                let txt = text_shape.galley.text();
                if txt == "Alt+F10" {
                    save_clip_rect = clipped.shape.visual_bounding_rect();
                } else if txt == "Alt+F9" {
                    toggle_rec_rect = clipped.shape.visual_bounding_rect();
                } else if txt == reset_label {
                    reset_btn_rect = clipped.shape.visual_bounding_rect();
                }
            }
        }
        probe_out.textures_delta.clear();
        assert!(
            save_clip_rect.is_positive(),
            "expected Alt+F10 hotkey pill text in SettingsView"
        );
        assert!(
            toggle_rec_rect.is_positive(),
            "expected Alt+F9 hotkey pill text in SettingsView"
        );
        assert!(
            reset_btn_rect.is_positive(),
            "expected '{reset_label}' button text in SettingsView"
        );

        let rebind = probe_out
            .shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == "Rebind" => {
                    Some(s.shape.visual_bounding_rect().center())
                }
                _ => None,
            })
            .expect("unavailable binding should show Rebind");
        assert!(click_at(&ctx, &mut view, &cfg, rebind).is_empty());
        assert!(components::is_recording_hotkey(&ctx));
        components::cancel_hotkey_recording(&ctx);
        view.unavailable_keys.clear();
        let _ = run_settings(&ctx, &mut view, &cfg, vec![], egui::Modifiers::NONE);

        // 1. Click Save Clip pill -> enters recording mode.
        let click_actions = click_at(&ctx, &mut view, &cfg, save_clip_rect.center());
        assert!(click_actions.is_empty());
        assert!(components::is_recording_hotkey(&ctx));

        // 2. Press Option+K (Alt+K) -> IMMEDIATELY emits SettingsAction::ApplyHotkeys!
        let alt_mod = egui::Modifiers {
            alt: true,
            ..egui::Modifiers::NONE
        };
        let record_actions = run_settings(
            &ctx,
            &mut view,
            &cfg,
            vec![egui::Event::Key {
                key: egui::Key::K,
                physical_key: Some(egui::Key::K),
                pressed: true,
                repeat: false,
                modifiers: alt_mod,
            }],
            alt_mod,
        );
        assert!(!components::is_recording_hotkey(&ctx));
        let applied = record_actions.iter().find_map(|a| match a {
            SettingsAction::ApplyHotkeys(hk) => Some(hk.clone()),
            _ => None,
        });
        let applied = applied.expect("recording a valid hotkey must emit ApplyHotkeys immediately");
        assert_eq!(applied.save_clip, "Alt+K");
        cfg.hotkeys = applied;

        // 3. Duplicate hotkey must NOT emit ApplyHotkeys (stays blocked until resolved).
        let _ = click_at(&ctx, &mut view, &cfg, save_clip_rect.center());
        assert!(components::is_recording_hotkey(&ctx));
        let dup_actions = run_settings(
            &ctx,
            &mut view,
            &cfg,
            vec![egui::Event::Key {
                key: egui::Key::F9,
                physical_key: Some(egui::Key::F9),
                pressed: true,
                repeat: false,
                modifiers: alt_mod,
            }],
            alt_mod,
        );
        assert!(
            !dup_actions
                .iter()
                .any(|a| matches!(a, SettingsAction::ApplyHotkeys(_))),
            "duplicate hotkey must not emit ApplyHotkeys"
        );

        // 4. Clicking "Use <default> default" IMMEDIATELY emits ApplyHotkeys with platform default.
        let reset_actions = click_at(&ctx, &mut view, &cfg, reset_btn_rect.center());
        let reset_applied = reset_actions.iter().find_map(|a| match a {
            SettingsAction::ApplyHotkeys(hk) => Some(hk.clone()),
            _ => None,
        });
        let reset_applied =
            reset_applied.expect("clicking Use default must emit ApplyHotkeys immediately");
        assert_eq!(reset_applied.save_clip, DEFAULT_SAVE_CLIP_HOTKEY);
        cfg.hotkeys = reset_applied;

        // 5. Clearing an optional hotkey (Backspace while recording) IMMEDIATELY emits ApplyHotkeys.
        let _ = click_at(&ctx, &mut view, &cfg, toggle_rec_rect.center());
        assert!(components::is_recording_hotkey(&ctx));
        let clear_actions = run_settings(
            &ctx,
            &mut view,
            &cfg,
            vec![egui::Event::Key {
                key: egui::Key::Backspace,
                physical_key: Some(egui::Key::Backspace),
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            egui::Modifiers::NONE,
        );
        let cleared = clear_actions.iter().find_map(|a| match a {
            SettingsAction::ApplyHotkeys(hk) => Some(hk.clone()),
            _ => None,
        });
        let cleared =
            cleared.expect("clearing an optional hotkey must emit ApplyHotkeys immediately");
        assert!(cleared.toggle_recording.is_empty());
    }

    #[test]
    fn sticky_unsaved_bar_renders_when_pipeline_setting_dirty_and_saves_on_click() {
        let ctx = egui::Context::default();
        apply_cliprs_theme(&ctx);

        let cfg = AppConfig::default();
        let config_path = PathBuf::from("/tmp/cliprs_sticky_test.toml");
        let mut view = SettingsView::new(&cfg);
        let status = NestripUiStatus::default();

        // Dirty a pipeline setting (encoder bitrate).
        view.draft.encoder.bitrate_kbps = 16_000;

        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1080.0, 720.0))),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default()
                .frame(Frame::NONE.fill(BG_CANVAS))
                .show(ui, |ui| {
                    let actions = view.show(ui, &cfg, &config_path, &status);
                    assert!(actions.is_empty());
                });
        });

        let mut saw_unsaved_label = false;
        let mut save_apply_rect = Rect::NOTHING;
        for clipped in &out.shapes {
            if let egui::Shape::Text(text_shape) = &clipped.shape {
                let txt = text_shape.galley.text();
                if txt == "You have unsaved changes" {
                    saw_unsaved_label = true;
                } else if txt == "Save & Apply" {
                    save_apply_rect = clipped.shape.visual_bounding_rect();
                }
            }
        }
        out.textures_delta.clear();
        assert!(
            saw_unsaved_label,
            "sticky unsaved bar must display 'You have unsaved changes'"
        );
        assert!(
            save_apply_rect.is_positive(),
            "sticky unsaved bar must display 'Save & Apply' CTA"
        );
        assert!(
            save_apply_rect.bottom() <= 720.0,
            "sticky unsaved bar must sit visibly docked at bottom of viewport"
        );

        // Click "Save & Apply" -> emits ApplyConfig immediately.
        let click_pos = save_apply_rect.center();
        let mut emitted = Vec::new();
        for pressed in [true, false] {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1080.0, 720.0))),
                events: vec![
                    egui::Event::PointerMoved(click_pos),
                    egui::Event::PointerButton {
                        pos: click_pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(BG_CANVAS))
                    .show(ui, |ui| {
                        emitted.extend(view.show(ui, &cfg, &config_path, &status));
                    });
            });
            out.textures_delta.clear();
        }
        assert!(
            emitted.iter().any(|a| matches!(
                a,
                SettingsAction::ApplyConfig(c) if c.encoder.bitrate_kbps == 16_000
            )),
            "clicking 'Save & Apply' on sticky bar must emit ApplyConfig"
        );
    }

    #[test]
    fn quality_preset_buttons_apply_expected_values_and_render_estimates() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config_path = dir.path().join("config.toml");
        let cfg = AppConfig::default();
        let status = NestripUiStatus::default();
        let mut view = SettingsView::new(&cfg);
        view.section = Section::Capture;

        let ctx = egui::Context::default();
        apply_cliprs_theme(&ctx);

        // Render Settings once and locate each preset pill by its label text.
        let mut preset_rects: Vec<(&str, Rect)> = Vec::new();
        let mut saw_estimate = false;
        let run_frame = |view: &mut SettingsView, events: Vec<egui::Event>| -> egui::FullOutput {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1080.0, 2400.0))),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(BG_CANVAS))
                    .show(ui, |ui| {
                        let _ = view.show(ui, &cfg, &config_path, &status);
                    });
            });
            out.textures_delta.clear();
            out
        };

        let _ = run_frame(&mut view, Vec::new());
        let out = run_frame(&mut view, Vec::new());
        for clipped in &out.shapes {
            if let egui::Shape::Text(t) = &clipped.shape {
                let s = t.galley.text();
                if matches!(s, "Low" | "Medium" | "High" | "Lossless") {
                    preset_rects.push((
                        match s {
                            "Low" => "Low",
                            "Medium" => "Medium",
                            "High" => "High",
                            _ => "Lossless",
                        },
                        clipped.shape.visual_bounding_rect(),
                    ));
                }
                if s.contains("Est. clip (30s)") {
                    saw_estimate = true;
                }
            }
        }
        assert!(
            saw_estimate,
            "Settings must show estimated clip space strip"
        );
        for expected in ["Low", "Medium", "High", "Lossless"] {
            assert!(
                preset_rects.iter().any(|(label, _)| *label == expected),
                "missing quality preset button '{expected}'"
            );
        }

        // Click each preset and confirm draft config updates immediately.
        let cases = [
            ("Low", QualityPreset::Low),
            ("Medium", QualityPreset::Medium),
            ("High", QualityPreset::High),
            ("Lossless", QualityPreset::Lossless),
        ];
        for (name, preset) in cases {
            let pos = preset_rects
                .iter()
                .find(|(l, _)| *l == name)
                .expect("preset rect")
                .1
                .center();
            for pressed in [true, false] {
                let _ = run_frame(
                    &mut view,
                    vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                );
            }
            assert_eq!(view.draft.detect_quality_preset(), Some(preset));
            assert_eq!(view.draft.capture.resolution, preset.resolution());
            assert_eq!(view.draft.capture.fps, preset.fps());
            assert_eq!(view.draft.encoder.bitrate_kbps, preset.bitrate_kbps());
        }
    }

    #[test]
    fn hotkey_duplicate_check_covers_open_latest_clip_and_save_screenshot() {
        let mut cfg = AppConfig::default();
        cfg.hotkeys.save_clip = "F8".to_string();
        cfg.hotkeys.open_latest_clip = SUGGESTED_OPEN_LATEST_HOTKEY.to_string();
        cfg.hotkeys.save_screenshot = "Ctrl+Shift+P".to_string();
        assert!(validate_settings_draft(&cfg).is_ok());

        // Duplicate between save_clip and open_latest_clip
        cfg.hotkeys.open_latest_clip = "f8".to_string();
        let err = validate_hotkeys_only(&cfg.hotkeys).unwrap_err();
        assert!(err.contains("Duplicate hotkey"));

        // Duplicate between open_latest_clip and save_screenshot
        cfg.hotkeys.open_latest_clip = "Ctrl+Shift+P".to_string();
        cfg.hotkeys.save_screenshot = "ctrl+shift+p".to_string();
        let err2 = validate_hotkeys_only(&cfg.hotkeys).unwrap_err();
        assert!(err2.contains("Duplicate hotkey"));

        let specs = [
            "F8",
            "Alt+F9",
            "Alt+M",
            "Alt+F11",
            "Ctrl+Shift+P",
            "ctrl+shift+p",
            "",
            "",
        ];
        let dups = detect_duplicate_hotkeys(&specs);
        assert_eq!(
            dups,
            [false, false, false, false, false, true, false, false]
        );
    }

    #[test]
    fn resetting_editor_preferences_emits_apply_and_never_restarts_pipeline() {
        let mut base = AppConfig::default();
        base.editor.compression_preset = EditorCompressionPreset::DiscordNitro;
        base.editor.custom_target_mb = Some(15.0);
        base.editor.export_mode = EditorExportMode::Precise;
        base.editor.keyframe_snapping = false;
        base.editor.loop_selection = true;
        base.editor.preview_volume_pct = 145.0;

        let mut reset_cfg = base.clone();
        reset_cfg.editor.reset();
        assert_eq!(reset_cfg.editor, EditorPreferences::default());
        assert!(!needs_pipeline_restart(&base, &reset_cfg));

        // Changing screenshots_dir also does NOT require pipeline restart.
        let mut shots_cfg = base.clone();
        shots_cfg.screenshots_dir = Some(PathBuf::from("D:/Screenshots"));
        assert!(!needs_pipeline_restart(&base, &shots_cfg));

        let ctx = egui::Context::default();
        apply_cliprs_theme(&ctx);
        let config_path = PathBuf::from("/tmp/cliprs_editor_reset.toml");
        let mut view = SettingsView::new(&base);
        let status = NestripUiStatus::default();
        view.section = Section::General;

        let mut reset_rect = Rect::NOTHING;
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1080.0, 1400.0))),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(BG_CANVAS))
                    .show(ui, |ui| {
                        let _ = view.show(ui, &base, &config_path, &status);
                    });
            },
        );
        for clipped in &out.shapes {
            if let egui::Shape::Text(t) = &clipped.shape {
                if t.galley.text() == "Reset editor preferences" {
                    reset_rect = clipped.shape.visual_bounding_rect();
                }
            }
        }
        out.textures_delta.clear();
        assert!(
            reset_rect.is_positive(),
            "expected Reset editor preferences button"
        );

        let pos = reset_rect.center();
        let mut emitted = Vec::new();
        for pressed in [true, false] {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1080.0, 1400.0))),
                    events: vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default()
                        .frame(Frame::NONE.fill(BG_CANVAS))
                        .show(ui, |ui| {
                            emitted.extend(view.show(ui, &base, &config_path, &status));
                        });
                },
            );
            out.textures_delta.clear();
        }
        assert!(
            emitted.iter().any(|a| matches!(
                a,
                SettingsAction::ApplyEditorPreferences(p) if *p == EditorPreferences::default()
            )),
            "clicking Reset editor preferences must emit ApplyEditorPreferences(default)"
        );
        assert_eq!(view.draft.editor, EditorPreferences::default());
    }

    #[test]
    fn cache_management_ui_states_and_feedback_formatting() {
        let empty = CacheCleanupReport {
            removed_files: 0,
            reclaimed_bytes: 0,
            skipped_unsafe: 0,
        };
        assert_eq!(
            format_cleanup_feedback("Cleared thumbnail cache", &empty),
            "Cleared thumbnail cache — nothing to remove"
        );

        let cleaned = CacheCleanupReport {
            removed_files: 3,
            reclaimed_bytes: 2 * 1024 * 1024,
            skipped_unsafe: 1,
        };
        let msg = format_cleanup_feedback("Cleaned unused cache entries", &cleaned);
        assert!(msg.contains("removed 3 entries"));
        assert!(msg.contains("2.0 MB"));
        assert!(msg.contains("skipped 1 unsafe item(s)"));

        // Verify Storage section renders loaded metrics, busy state, success, and error states
        // across all target viewports without panics.
        let ctx = egui::Context::default();
        apply_cliprs_theme(&ctx);
        let cfg = AppConfig::default();
        let config_path = PathBuf::from("/tmp/cliprs_cache_ui.toml");
        let status = NestripUiStatus::default();
        let mut view = SettingsView::new(&cfg);
        view.section = Section::Storage;
        view.cache_manager.folder = cfg.output_dir.clone();
        view.cache_manager.checked_at = Some(std::time::Instant::now());
        view.cache_manager.report = Some(StorageUsageReport {
            clips_bytes: 512 * 1024 * 1024,
            clips_count: 12,
            thumbnail_cache_bytes: 3 * 1024 * 1024,
            thumbnail_cache_count: 12,
            metadata_cache_bytes: 256 * 1024,
            metadata_cache_count: 12,
            total_cache_bytes: 3 * 1024 * 1024 + 256 * 1024,
            total_cache_count: 24,
            available_disk_bytes: Some(120 * 1024 * 1024 * 1024),
        });
        view.cache_manager.feedback = Some(CacheFeedback::Success(msg));

        for (w, h) in [
            (1024.0, 700.0),
            (1280.0, 800.0),
            (1920.0, 1080.0),
            (2560.0, 1440.0),
        ] {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h))),
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default()
                        .frame(Frame::NONE.fill(BG_CANVAS))
                        .show(ui, |ui| {
                            let _ = view.show(ui, &cfg, &config_path, &status);
                        });
                },
            );
            let texts: Vec<_> = out
                .shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Text(t) => Some(t.galley.text().to_owned()),
                    _ => None,
                })
                .collect();
            assert!(texts.iter().any(|t| t == "Cache Management"));
            assert!(texts.iter().any(|t| t == "Saved clips"));
            assert!(texts.iter().any(|t| t == "Thumbnail cache"));
            assert!(texts.iter().any(|t| t == "Metadata cache"));
            assert!(texts.iter().any(|t| t == "Total cache"));
            assert!(texts.iter().any(|t| t == "Available disk"));
            out.textures_delta.clear();
        }

        // Verify poll emits RebuildLibraryMetadata on rebuild completion and CacheCleared otherwise.
        let (tx, rx) = crossbeam_channel::bounded(1);
        view.cache_manager.rx = Some(rx);
        view.cache_manager.busy = Some(CacheBusyKind::Rebuilding);
        tx.send(CacheTaskMessage::Cleared {
            scope: CacheClearScope::Metadata,
            rebuild: true,
            report: Ok(cleaned),
        })
        .unwrap();
        let mut actions = Vec::new();
        view.cache_manager.poll(&ctx, &cfg.output_dir, &mut actions);
        assert!(actions
            .iter()
            .any(|a| matches!(a, SettingsAction::RebuildLibraryMetadata)));
    }
}
