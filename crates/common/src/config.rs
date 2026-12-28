use std::fs;
use std::path::{Path, PathBuf};

use directories::{ProjectDirs, UserDirs};
use serde::{Deserialize, Serialize};

use crate::error::{ClipError, Result};
use crate::frame::CaptureTarget;
use crate::media::{AudioCodec, EncoderPreference, QualityPreset, ResolutionPreset, VideoCodec};

/// Video capture backend settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptureConfig {
    pub target: CaptureTarget,
    pub fps: u32,
    pub resolution: ResolutionPreset,
    pub capture_cursor: bool,
    pub capture_border: bool,
    /// Optional additional executable names (e.g. `["MyIndieGame.exe"]`) treated as games
    /// by `CaptureTarget::AutoGame`.
    pub game_process_allowlist: Vec<String>,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            target: CaptureTarget::AutoGame,
            fps: 60,
            resolution: ResolutionPreset::P1080,
            capture_cursor: true,
            capture_border: false,
            game_process_allowlist: Vec::new(),
        }
    }
}

impl CaptureConfig {
    pub fn validate(&self) -> Result<()> {
        if self.fps == 0 || self.fps > 240 {
            return Err(ClipError::Config(format!(
                "capture.fps must be in 1..=240, got {}",
                self.fps
            )));
        }
        if let ResolutionPreset::Custom { width, height } = self.resolution {
            if width < 64 || height < 64 || width > 7680 || height > 4320 {
                return Err(ClipError::Config(format!(
                    "custom resolution {}x{} out of bounds (64x64..=7680x4320)",
                    width, height
                )));
            }
            if width % 2 != 0 || height % 2 != 0 {
                return Err(ClipError::Config(format!(
                    "custom resolution {}x{} must use even dimensions",
                    width, height
                )));
            }
        }
        Ok(())
    }
}

/// Hardware/software video encoder settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EncoderConfig {
    pub codec: VideoCodec,
    pub preference: EncoderPreference,
    pub bitrate_kbps: u32,
    pub keyframe_interval_secs: u32,
    pub low_latency: bool,
}

impl Default for EncoderConfig {
    fn default() -> Self {
        Self {
            codec: VideoCodec::H264,
            preference: EncoderPreference::Auto,
            bitrate_kbps: 10_000,
            keyframe_interval_secs: 2,
            low_latency: true,
        }
    }
}

impl EncoderConfig {
    pub fn validate(&self) -> Result<()> {
        if !(500..=150_000).contains(&self.bitrate_kbps) {
            return Err(ClipError::Config(format!(
                "encoder.bitrate_kbps must be in 500..=150000, got {}",
                self.bitrate_kbps
            )));
        }
        if !(1..=10).contains(&self.keyframe_interval_secs) {
            return Err(ClipError::Config(format!(
                "encoder.keyframe_interval_secs must be in 1..=10, got {}",
                self.keyframe_interval_secs
            )));
        }
        Ok(())
    }
}

/// In-memory GOP-aligned replay ring buffer settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BufferConfig {
    /// Target replay window duration in seconds (5..=300).
    pub duration_secs: u32,
    /// Hard upper bound on encoded packet memory in MiB to guarantee bounded RAM usage.
    pub max_memory_mb: u32,
    /// Extra GOP slack in seconds retained to ensure complete keyframe-aligned replay windows.
    pub pre_roll_margin_secs: u32,
}

impl Default for BufferConfig {
    fn default() -> Self {
        Self {
            duration_secs: 30,
            max_memory_mb: 64,
            pre_roll_margin_secs: 2,
        }
    }
}

impl BufferConfig {
    pub fn validate(&self) -> Result<()> {
        if !(5..=300).contains(&self.duration_secs) {
            return Err(ClipError::Config(format!(
                "buffer.duration_secs must be in 5..=300, got {}",
                self.duration_secs
            )));
        }
        if !(16..=4096).contains(&self.max_memory_mb) {
            return Err(ClipError::Config(format!(
                "buffer.max_memory_mb must be in 16..=4096, got {}",
                self.max_memory_mb
            )));
        }
        if self.pre_roll_margin_secs > 10 {
            return Err(ClipError::Config(format!(
                "buffer.pre_roll_margin_secs must be <= 10, got {}",
                self.pre_roll_margin_secs
            )));
        }
        Ok(())
    }

    /// Maximum ring buffer capacity in bytes.
    pub fn max_memory_bytes(&self) -> usize {
        (self.max_memory_mb as usize).saturating_mul(1024 * 1024)
    }
}

/// Per-track audio capture and processing settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioTrackSettings {
    pub enabled: bool,
    /// OS audio endpoint identifier; `None` selects the default system endpoint.
    pub device_id: Option<String>,
    /// Linear gain adjustment in decibels (`-60.0..=24.0`).
    pub gain_db: f32,
    pub muted: bool,
    /// Enable pure-Rust RNNoise (`nnnoiseless`) suppression (intended for microphone input).
    pub noise_suppression: bool,
    /// Executable names targeted for Windows WASAPI process-loopback capture (e.g. `Discord.exe`).
    pub process_names: Vec<String>,
}

impl Default for AudioTrackSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            device_id: None,
            gain_db: 0.0,
            muted: false,
            noise_suppression: false,
            process_names: Vec::new(),
        }
    }
}

impl AudioTrackSettings {
    pub fn validate(&self, track_name: &str) -> Result<()> {
        if !self.gain_db.is_finite() || !(-60.0..=24.0).contains(&self.gain_db) {
            return Err(ClipError::Config(format!(
                "audio.{track_name}.gain_db must be in -60.0..=24.0, got {}",
                self.gain_db
            )));
        }
        Ok(())
    }

    /// Convert `gain_db` into a linear amplitude multiplier (0.0 when muted).
    pub fn linear_gain(&self) -> f32 {
        if self.muted {
            0.0
        } else {
            10.0_f32.powf(self.gain_db / 20.0)
        }
    }
}

/// Multi-track audio subsystem configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    pub sample_rate: u32,
    pub channels: u16,
    pub bitrate_kbps: u32,
    pub codec: AudioCodec,
    pub game_system: AudioTrackSettings,
    pub microphone: AudioTrackSettings,
    pub voice_chat: AudioTrackSettings,
    /// Store each enabled source as an independent MP4 audio track.
    pub separate_tracks: bool,
    /// When enabled on Windows 10 2004+, isolate only the captured game process via
    /// WASAPI process loopback instead of full desktop audio.
    pub game_only_loopback: bool,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            channels: 2,
            bitrate_kbps: 192,
            codec: AudioCodec::Aac,
            game_system: AudioTrackSettings {
                enabled: true,
                noise_suppression: false,
                ..AudioTrackSettings::default()
            },
            microphone: AudioTrackSettings {
                enabled: true,
                noise_suppression: true,
                ..AudioTrackSettings::default()
            },
            voice_chat: AudioTrackSettings {
                enabled: false,
                noise_suppression: false,
                process_names: vec![
                    "Discord.exe".to_string(),
                    "DiscordPTB.exe".to_string(),
                    "DiscordCanary.exe".to_string(),
                    "ts3client_win64.exe".to_string(),
                ],
                ..AudioTrackSettings::default()
            },
            separate_tracks: true,
            game_only_loopback: false,
        }
    }
}

impl AudioConfig {
    pub fn validate(&self) -> Result<()> {
        if !matches!(self.sample_rate, 44_100 | 48_000) {
            return Err(ClipError::Config(format!(
                "audio.sample_rate must be 44100 or 48000, got {}",
                self.sample_rate
            )));
        }
        if !matches!(self.channels, 1 | 2) {
            return Err(ClipError::Config(format!(
                "audio.channels must be 1 or 2, got {}",
                self.channels
            )));
        }
        if !(64..=512).contains(&self.bitrate_kbps) {
            return Err(ClipError::Config(format!(
                "audio.bitrate_kbps must be in 64..=512, got {}",
                self.bitrate_kbps
            )));
        }
        self.game_system.validate("game_system")?;
        self.microphone.validate("microphone")?;
        self.voice_chat.validate("voice_chat")?;
        Ok(())
    }
}

/// System-wide hotkey bindings (human-readable shortcut strings such as `"Ctrl+Shift+S"` or `"F8"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeyConfig {
    pub save_clip: String,
    pub quick_save: [String; 2],
    pub toggle_recording: String,
    pub toggle_mic_mute: String,
    pub open_library: String,
    /// Optional shortcut to restore `cliprs` and open the latest completed clip in the Editor.
    /// Unbound (`""`) by default; UI suggests `"Ctrl+Shift+F8"`.
    pub open_latest_clip: String,
    /// Optional shortcut to save a full-resolution screenshot from the Editor's current frame.
    /// Unbound (`""`) by default.
    pub save_screenshot: String,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        #[cfg(target_os = "macos")]
        let default_save_clip = "Ctrl+Shift+S";
        #[cfg(not(target_os = "macos"))]
        let default_save_clip = "F8";

        Self {
            save_clip: default_save_clip.to_string(),
            quick_save: Default::default(),
            toggle_recording: "Alt+F9".to_string(),
            toggle_mic_mute: "Alt+M".to_string(),
            open_library: "Alt+F11".to_string(),
            open_latest_clip: String::new(),
            save_screenshot: String::new(),
        }
    }
}

impl HotkeyConfig {
    pub fn validate(&self) -> Result<()> {
        if self.save_clip.trim().is_empty() {
            return Err(ClipError::Config(
                "hotkeys.save_clip must not be empty".to_string(),
            ));
        }
        Ok(())
    }
}

/// Screen corner anchor for the non-intrusive HUD overlay notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlayPosition {
    #[default]
    #[serde(alias = "TopRight")]
    TopRight,
    #[serde(alias = "TopLeft")]
    TopLeft,
    #[serde(alias = "BottomRight")]
    BottomRight,
    #[serde(alias = "BottomLeft")]
    BottomLeft,
}

/// Non-intrusive corner HUD overlay notification settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OverlayConfig {
    /// Show a sleek corner HUD overlay when clips save or buffer state changes.
    pub enabled: bool,
    /// Screen corner where the HUD notification slides in.
    pub position: OverlayPosition,
    /// Steady visibility duration in milliseconds (`500..=10_000`).
    pub duration_ms: u32,
}

impl Default for OverlayConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            position: OverlayPosition::TopRight,
            duration_ms: 2_800,
        }
    }
}

impl OverlayConfig {
    pub fn validate(&self) -> Result<()> {
        if !(500..=10_000).contains(&self.duration_ms) {
            return Err(ClipError::Config(format!(
                "overlay.duration_ms must be in 500..=10000, got {}",
                self.duration_ms
            )));
        }
        Ok(())
    }
}

/// Default local loopback port used for the `nest.rip` OAuth 2.0 redirect callback.
pub const DEFAULT_NESTRIP_REDIRECT_PORT: u16 = 24680;

/// Target `nest.rip` deployment environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NestripServer {
    #[default]
    #[serde(alias = "Production")]
    Production,
    #[serde(alias = "Beta")]
    Beta,
}

impl NestripServer {
    /// Base REST API URL (without trailing slash).
    pub const fn api_base_url(self) -> &'static str {
        match self {
            Self::Production => "https://nest.rip/api",
            Self::Beta => "https://beta.nest.rip/api",
        }
    }

    /// Base web application URL (without trailing slash).
    pub const fn web_base_url(self) -> &'static str {
        match self {
            Self::Production => "https://nest.rip",
            Self::Beta => "https://beta.nest.rip",
        }
    }

    /// Default OAuth 2.0 browser authorization URL.
    pub const fn default_authorize_url(self) -> &'static str {
        match self {
            Self::Production => "https://nest.rip/oauth/authorize",
            Self::Beta => "https://beta.nest.rip/oauth/authorize",
        }
    }

    /// Short human-readable label for settings UI controls.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Production => "Production (nest.rip)",
            Self::Beta => "Beta (beta.nest.rip)",
        }
    }
}

/// Authentication method used to connect to `nest.rip`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NestripAuthMode {
    #[default]
    #[serde(alias = "OAuth", alias = "oauth2")]
    OAuth,
    #[serde(alias = "ApiKey", alias = "api-key")]
    ApiKey,
}

impl NestripAuthMode {
    /// Short human-readable label for settings UI controls.
    pub const fn label(self) -> &'static str {
        match self {
            Self::OAuth => "OAuth 2.0",
            Self::ApiKey => "API Key",
        }
    }
}

/// Non-secret `nest.rip` upload and OAuth 2.0 client preferences persisted in `config.toml`.
///
/// Secrets (`client_secret`, OAuth tokens, API key) are intentionally excluded from this struct
/// and stored in a restricted sibling credentials file (`nestrip_credentials.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NestripConfig {
    pub server: NestripServer,
    pub auth_mode: NestripAuthMode,
    pub client_id: String,
    pub redirect_port: u16,
    pub authorize_url_override: Option<String>,
    pub folder_id: Option<String>,
    pub folder_name: Option<String>,
    pub copy_url_on_upload: bool,
    pub auto_upload: bool,
}

impl Default for NestripConfig {
    fn default() -> Self {
        Self {
            server: NestripServer::Production,
            auth_mode: NestripAuthMode::OAuth,
            client_id: String::new(),
            redirect_port: DEFAULT_NESTRIP_REDIRECT_PORT,
            authorize_url_override: None,
            folder_id: None,
            folder_name: None,
            copy_url_on_upload: true,
            auto_upload: false,
        }
    }
}

/// Validate that `url` is a syntactically safe `http://` or `https://` URL with a non-empty host
/// and no whitespace, control characters, or shell/HTML injection metacharacters.
pub fn validate_http_url_syntax(url: &str) -> std::result::Result<(), &'static str> {
    let after_scheme = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .ok_or("URL must start with https:// or http://")?;

    if url.chars().any(|c| {
        c.is_control()
            || c.is_whitespace()
            || matches!(
                c,
                '"' | '\'' | '`' | '\\' | '<' | '>' | '|' | '^' | '{' | '}' | '$' | ';'
            )
    }) {
        return Err("URL must not contain whitespace, control characters, or shell metacharacters");
    }

    let has_valid_host = if let Some(rest) = after_scheme.strip_prefix('[') {
        rest.find(']').is_some_and(|idx| idx > 0)
    } else {
        let host_end = after_scheme
            .find(['/', '?', '#', ':', '@'])
            .unwrap_or(after_scheme.len());
        host_end > 0
    };
    if !has_valid_host {
        return Err("URL must contain a non-empty host");
    }

    Ok(())
}

impl NestripConfig {
    /// Local loopback OAuth 2.0 callback URI (`http://127.0.0.1:<port>/callback`).
    pub fn redirect_uri(&self) -> String {
        format!("http://127.0.0.1:{}/callback", self.redirect_port)
    }

    /// Effective OAuth 2.0 browser authorize URL, honoring a non-empty override if configured.
    pub fn authorize_url(&self) -> &str {
        self.authorize_url_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.server.default_authorize_url())
    }

    /// Validate non-secret `nest.rip` preferences.
    pub fn validate(&self) -> Result<()> {
        if self.redirect_port < 1024 {
            return Err(ClipError::Config(format!(
                "nestrip.redirect_port must be in 1024..=65535, got {}",
                self.redirect_port
            )));
        }
        if let Some(override_url) = self
            .authorize_url_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Err(reason) = validate_http_url_syntax(override_url) {
                return Err(ClipError::Config(format!(
                    "nestrip.authorize_url_override is invalid: {reason}"
                )));
            }
        }
        Ok(())
    }
}

/// Default target-size compression preset remembered by the built-in clip editor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditorCompressionPreset {
    #[default]
    #[serde(alias = "DiscordFree", alias = "discord_9_5mb", alias = "9.5mb")]
    DiscordFree,
    #[serde(alias = "Target25Mb", alias = "25mb")]
    Target25Mb,
    #[serde(alias = "DiscordNitro", alias = "48mb")]
    DiscordNitro,
}

impl EditorCompressionPreset {
    pub const ALL: [Self; 3] = [Self::DiscordFree, Self::Target25Mb, Self::DiscordNitro];

    /// Target output ceiling in decimal megabytes.
    pub const fn target_mb(self) -> f64 {
        match self {
            Self::DiscordFree => 9.5,
            Self::Target25Mb => 25.0,
            Self::DiscordNitro => 48.0,
        }
    }

    /// Human-readable label for Settings and Editor controls.
    pub const fn label(self) -> &'static str {
        match self {
            Self::DiscordFree => "9.5 MB (Discord)",
            Self::Target25Mb => "25 MB",
            Self::DiscordNitro => "48 MB (Nitro Basic)",
        }
    }
}

/// Preferred export mode remembered by the built-in clip editor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditorExportMode {
    #[default]
    #[serde(alias = "Lossless")]
    Lossless,
    #[serde(alias = "Precise")]
    Precise,
    #[serde(alias = "Compress")]
    Compress,
}

impl EditorExportMode {
    pub const ALL: [Self; 3] = [Self::Lossless, Self::Precise, Self::Compress];

    /// Human-readable label for Settings and Editor controls.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Lossless => "Lossless (Keyframe)",
            Self::Precise => "Precise (Re-encode)",
            Self::Compress => "Compress",
        }
    }
}

/// Non-destructive editor preferences persisted in `config.toml`.
///
/// Intentionally excludes transient per-clip state such as trim in/out points or per-track mutes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EditorPreferences {
    pub compression_preset: EditorCompressionPreset,
    /// Optional custom target size in MB overriding `compression_preset` when set (`0.5..=2048.0`).
    pub custom_target_mb: Option<f64>,
    pub export_mode: EditorExportMode,
    pub keyframe_snapping: bool,
    pub loop_selection: bool,
    /// Master preview playback volume percentage (`0.0..=200.0`, default `100.0`).
    pub preview_volume_pct: f32,
}

impl Default for EditorPreferences {
    fn default() -> Self {
        Self {
            compression_preset: EditorCompressionPreset::DiscordFree,
            custom_target_mb: None,
            export_mode: EditorExportMode::Lossless,
            keyframe_snapping: true,
            loop_selection: false,
            preview_volume_pct: 100.0,
        }
    }
}

impl EditorPreferences {
    /// Reset all remembered editor preferences back to defaults.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Effective compression target size in MB (custom override if valid, otherwise preset).
    pub fn effective_target_mb(&self) -> f64 {
        self.custom_target_mb
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or_else(|| self.compression_preset.target_mb())
    }

    /// Validate persisted editor preference bounds.
    pub fn validate(&self) -> Result<()> {
        if !self.preview_volume_pct.is_finite() || !(0.0..=200.0).contains(&self.preview_volume_pct)
        {
            return Err(ClipError::Config(format!(
                "editor.preview_volume_pct must be in 0.0..=200.0, got {}",
                self.preview_volume_pct
            )));
        }
        if let Some(target_mb) = self.custom_target_mb {
            if !target_mb.is_finite() || !(0.5..=2048.0).contains(&target_mb) {
                return Err(ClipError::Config(format!(
                    "editor.custom_target_mb must be in 0.5..=2048.0, got {target_mb}"
                )));
            }
        }
        Ok(())
    }
}

fn default_true() -> bool {
    true
}

/// Top-level `cliprs` user configuration persisted as TOML.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub clip_everything: bool,
    pub auto_compress: bool,
    pub capture: CaptureConfig,
    pub encoder: EncoderConfig,
    pub buffer: BufferConfig,
    pub audio: AudioConfig,
    pub hotkeys: HotkeyConfig,
    pub favorites: std::collections::BTreeSet<PathBuf>,
    pub quick_save_secs: [u32; 2],
    #[serde(default)]
    pub overlay: OverlayConfig,
    #[serde(default)]
    pub nestrip: NestripConfig,
    #[serde(default)]
    pub editor: EditorPreferences,
    pub output_dir: PathBuf,
    /// Optional custom destination directory for editor screenshots.
    /// Defaults to `<output_dir>/Screenshots` when `None`.
    #[serde(default)]
    pub screenshots_dir: Option<PathBuf>,
    pub start_with_windows: bool,
    pub start_minimized: bool,
    #[serde(default = "default_true")]
    pub close_to_tray: bool,
    pub play_save_chime: bool,
    pub copy_path_on_save: bool,
    pub auto_delete_after_days: Option<u32>,
    pub max_library_gb: Option<u32>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            clip_everything: false,
            auto_compress: false,
            capture: CaptureConfig::default(),
            encoder: EncoderConfig::default(),
            buffer: BufferConfig::default(),
            audio: AudioConfig::default(),
            hotkeys: HotkeyConfig::default(),
            favorites: Default::default(),
            quick_save_secs: [60, 120],
            overlay: OverlayConfig::default(),
            nestrip: NestripConfig::default(),
            editor: EditorPreferences::default(),
            output_dir: Self::default_output_dir(),
            screenshots_dir: None,
            start_with_windows: false,
            start_minimized: false,
            close_to_tray: true,
            play_save_chime: true,
            copy_path_on_save: false,
            auto_delete_after_days: None,
            max_library_gb: None,
        }
    }
}

pub fn wayland_session() -> bool {
    cfg!(target_os = "linux")
        && std::env::var("XDG_SESSION_TYPE").map_or_else(
            |_| std::env::var_os("WAYLAND_DISPLAY").is_some(),
            |s| s == "wayland" || (s != "x11" && std::env::var_os("WAYLAND_DISPLAY").is_some()),
        )
}

/// Estimated disk and RAM footprint for the current replay & quality configuration.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StorageEstimate {
    /// Estimated single saved clip size in decimal megabytes (`10^6` bytes).
    pub clip_mb: f64,
    /// Estimated in-memory replay buffer usage in MiB (`2^20` bytes).
    pub ram_mib: f64,
    /// Estimated storage consumed per minute of saved footage (decimal MB/min).
    pub mb_per_minute: f64,
    /// Estimated storage consumed by 10 clips of the current replay duration (decimal MB).
    pub ten_clips_mb: f64,
    /// Effective encoded video bitrate in kbps (after `auto_compress` if enabled).
    pub effective_video_kbps: u32,
    /// Combined bitrate of all enabled audio tracks in kbps.
    pub total_audio_kbps: u32,
    /// `true` when `ram_mib` exceeds `buffer.max_memory_mb`.
    pub exceeds_ram_cap: bool,
}

impl AppConfig {
    pub fn games_only(&self) -> bool {
        !self.clip_everything && self.capture.target != CaptureTarget::TestPattern
    }

    pub fn uses_portal(&self) -> bool {
        self.capture.target != CaptureTarget::TestPattern && wayland_session()
    }

    pub fn needs_game_detector(&self) -> bool {
        !self.uses_portal() && (self.games_only() || self.capture.target == CaptureTarget::AutoGame)
    }

    pub fn video_bitrate_kbps(&self) -> u32 {
        let rate = self.encoder.bitrate_kbps;
        if self.auto_compress {
            (rate * 2 / 5).max(500)
        } else {
            rate
        }
    }

    /// Combined bitrate of all currently enabled audio tracks in kbps.
    pub fn active_audio_bitrate_kbps(&self) -> u32 {
        let audio = &self.audio;
        let tracks = [
            audio.game_system.enabled,
            audio.microphone.enabled,
            audio.voice_chat.enabled,
        ]
        .into_iter()
        .filter(|enabled| *enabled)
        .count() as u32;
        tracks.saturating_mul(audio.bitrate_kbps)
    }

    pub fn retention_secs(&self) -> u32 {
        self.hotkeys
            .quick_save
            .iter()
            .zip(self.quick_save_secs)
            .filter(|(key, _)| !key.trim().is_empty())
            .fold(self.buffer.duration_secs, |longest, (_, secs)| {
                longest.max(secs)
            })
    }

    /// Estimated single clip size in decimal megabytes (`10^6` bytes) for `buffer.duration_secs`.
    pub fn estimated_clip_mb(&self) -> f64 {
        let rate = self.video_bitrate_kbps() + self.active_audio_bitrate_kbps();
        f64::from(rate) * f64::from(self.buffer.duration_secs) / 8000.0
    }

    /// Detailed clip/library storage and replay-buffer RAM estimate for the current settings.
    pub fn storage_estimate(&self) -> StorageEstimate {
        let effective_video_kbps = self.video_bitrate_kbps();
        let total_audio_kbps = self.active_audio_bitrate_kbps();
        let total_kbps = f64::from(effective_video_kbps.saturating_add(total_audio_kbps));
        let clip_mb = total_kbps * f64::from(self.buffer.duration_secs) / 8000.0;
        let ram_mib = total_kbps * f64::from(self.retention_secs()) / 8000.0 / 1.048_576;
        let mb_per_minute = total_kbps * 60.0 / 8000.0;
        StorageEstimate {
            clip_mb,
            ram_mib,
            mb_per_minute,
            ten_clips_mb: clip_mb * 10.0,
            effective_video_kbps,
            total_audio_kbps,
            exceeds_ram_cap: ram_mib > f64::from(self.buffer.max_memory_mb),
        }
    }

    /// Detect which built-in [`QualityPreset`] exactly matches the current capture/encoder
    /// settings, or `None` when the user has customized them manually.
    pub fn detect_quality_preset(&self) -> Option<QualityPreset> {
        QualityPreset::ALL.into_iter().find(|&preset| {
            self.capture.resolution == preset.resolution()
                && self.capture.fps == preset.fps()
                && self.encoder.bitrate_kbps == preset.bitrate_kbps()
        })
    }

    /// Apply a built-in [`QualityPreset`] to capture and encoder settings.
    ///
    /// Automatically raises `buffer.max_memory_mb` (rounded up to 16 MiB steps, clamped to
    /// `32..=512 MiB`) if the new preset's estimated replay buffer RAM would exceed the current
    /// cap, so presets like `Lossless` do not silently truncate the replay window.
    pub fn apply_quality_preset(&mut self, preset: QualityPreset) {
        self.capture.resolution = preset.resolution();
        self.capture.fps = preset.fps();
        self.encoder.bitrate_kbps = preset.bitrate_kbps();
        self.encoder.keyframe_interval_secs = preset.keyframe_interval_secs();

        let needed_mib = (self.storage_estimate().ram_mib * 1.1).ceil() as u32;
        if needed_mib > self.buffer.max_memory_mb {
            let rounded = needed_mib.div_ceil(16).saturating_mul(16);
            self.buffer.max_memory_mb = rounded.clamp(32, 512);
        }
    }

    /// Validate all nested configuration sections.
    pub fn validate(&self) -> Result<()> {
        self.capture.validate()?;
        self.encoder.validate()?;
        self.buffer.validate()?;
        self.audio.validate()?;
        self.hotkeys.validate()?;
        if self.quick_save_secs.iter().any(|s| !(5..=300).contains(s)) {
            return Err(ClipError::Config(
                "Quick saves must be 5 to 300 seconds".into(),
            ));
        }
        self.overlay.validate()?;
        self.nestrip.validate()?;
        self.editor.validate()?;
        if self.output_dir.as_os_str().is_empty() {
            return Err(ClipError::Config(
                "output_dir must not be empty".to_string(),
            ));
        }
        if let Some(ref dir) = self.screenshots_dir {
            if dir.as_os_str().to_string_lossy().trim().is_empty() {
                return Err(ClipError::Config(
                    "screenshots_dir must not be empty when set".to_string(),
                ));
            }
        }
        if let Some(days) = self.auto_delete_after_days {
            if days == 0 {
                return Err(ClipError::Config(
                    "auto_delete_after_days must be >= 1 when set".to_string(),
                ));
            }
        }
        if let Some(gb) = self.max_library_gb {
            if gb == 0 {
                return Err(ClipError::Config(
                    "max_library_gb must be >= 1 when set".to_string(),
                ));
            }
        }
        Ok(())
    }

    /// Effective destination directory for editor screenshots (`<output_dir>/Screenshots`
    /// unless a custom `screenshots_dir` is configured).
    pub fn effective_screenshots_dir(&self) -> PathBuf {
        self.screenshots_dir
            .as_deref()
            .filter(|p| !p.as_os_str().to_string_lossy().trim().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.output_dir.join("Screenshots"))
    }

    /// Standard clip output directory (`~/Videos/cliprs`, falling back to `./clips`).
    pub fn default_output_dir() -> PathBuf {
        if let Some(user_dirs) = UserDirs::new() {
            if let Some(video_dir) = user_dirs.video_dir() {
                return video_dir.join("cliprs");
            }
            return user_dirs.home_dir().join("Videos").join("cliprs");
        }
        PathBuf::from("clips")
    }

    /// Standard per-user configuration file path (`config.toml`).
    pub fn default_config_path() -> PathBuf {
        if let Some(proj_dirs) = ProjectDirs::from("org", "cliprs", "cliprs") {
            return proj_dirs.config_dir().join("config.toml");
        }
        PathBuf::from("cliprs.toml")
    }

    /// Load configuration from `path`, returning `AppConfig::default()` if the file does not exist.
    pub fn load_or_default(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)?;
        let cfg: Self = toml::from_str(&raw)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validate and atomically-ish write configuration as pretty TOML.
    pub fn save(&self, path: &Path) -> Result<()> {
        self.validate()?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let serialized = toml::to_string_pretty(self)?;
        fs::write(path, serialized)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_saves_and_favorites_migrate_and_roundtrip() {
        let mut cfg: AppConfig = toml::from_str("[hotkeys]\nsave_clip = 'Alt+K'").unwrap();
        assert!(cfg.favorites.is_empty());
        assert_eq!(cfg.retention_secs(), cfg.buffer.duration_secs);
        let base = cfg.storage_estimate();
        cfg.hotkeys.quick_save[1] = "F10".into();
        cfg.favorites.insert(PathBuf::from("clips/Café.webm"));
        assert_eq!(cfg.retention_secs(), 120);
        assert!(cfg.storage_estimate().ram_mib > base.ram_mib);
        assert_eq!(cfg.storage_estimate().clip_mb, base.clip_mb);
        let decoded: AppConfig = toml::from_str(&toml::to_string_pretty(&cfg).unwrap()).unwrap();
        assert_eq!(decoded, cfg);
        cfg.quick_save_secs[0] = 301;
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn close_to_tray_defaults_true_and_roundtrips() {
        let defaults = AppConfig::default();
        assert!(defaults.close_to_tray);

        // Legacy TOML files without `close_to_tray` must deserialize as `true`.
        let legacy: AppConfig = toml::from_str("output_dir = \"clips\"\n").expect("parse legacy");
        assert!(legacy.close_to_tray);

        let custom = AppConfig {
            close_to_tray: false,
            ..AppConfig::default()
        };
        let encoded = toml::to_string_pretty(&custom).expect("serialize");
        let decoded: AppConfig = toml::from_str(&encoded).expect("deserialize");
        assert!(!decoded.close_to_tray);
    }

    #[test]
    fn start_minimized_defaults_false_and_roundtrips() {
        let defaults = AppConfig::default();
        assert!(
            !defaults.start_minimized,
            "manual launches must open the UI window by default (autostart passes --minimized)"
        );

        let legacy: AppConfig = toml::from_str("output_dir = \"clips\"\n").expect("parse legacy");
        assert!(!legacy.start_minimized);

        let custom = AppConfig {
            start_minimized: true,
            ..AppConfig::default()
        };
        let encoded = toml::to_string_pretty(&custom).expect("serialize");
        let decoded: AppConfig = toml::from_str(&encoded).expect("deserialize");
        assert!(decoded.start_minimized);
    }

    #[test]
    fn default_save_clip_hotkey_matches_platform() {
        let hotkeys = HotkeyConfig::default();
        #[cfg(target_os = "macos")]
        assert_eq!(hotkeys.save_clip, "Ctrl+Shift+S");
        #[cfg(not(target_os = "macos"))]
        assert_eq!(hotkeys.save_clip, "F8");
        assert!(hotkeys.open_latest_clip.is_empty());
        assert!(hotkeys.save_screenshot.is_empty());
        hotkeys.validate().expect("default hotkeys must validate");
    }

    #[test]
    fn editor_preferences_and_new_fields_migrate_roundtrip_and_validate() {
        let legacy: AppConfig = toml::from_str("output_dir = \"clips\"\n").expect("legacy parse");
        assert_eq!(legacy.editor, EditorPreferences::default());
        assert_eq!(legacy.screenshots_dir, None);
        assert_eq!(
            legacy.effective_screenshots_dir(),
            PathBuf::from("clips").join("Screenshots")
        );
        assert!(legacy.hotkeys.open_latest_clip.is_empty());
        assert!(legacy.hotkeys.save_screenshot.is_empty());
        legacy.validate().expect("legacy config must validate");

        let mut cfg = AppConfig::default();
        cfg.editor.compression_preset = EditorCompressionPreset::Target25Mb;
        cfg.editor.custom_target_mb = Some(15.5);
        cfg.editor.export_mode = EditorExportMode::Precise;
        cfg.editor.keyframe_snapping = false;
        cfg.editor.loop_selection = true;
        cfg.editor.preview_volume_pct = 135.0;
        cfg.screenshots_dir = Some(PathBuf::from("my_shots"));
        cfg.hotkeys.open_latest_clip = "Ctrl+Shift+F8".to_string();
        cfg.hotkeys.save_screenshot = "Ctrl+Shift+P".to_string();
        cfg.validate().expect("customized config must validate");

        assert_eq!(cfg.effective_screenshots_dir(), PathBuf::from("my_shots"));
        assert_eq!(cfg.editor.effective_target_mb(), 15.5);

        let serialized = toml::to_string_pretty(&cfg).expect("serialize");
        let reparsed: AppConfig = toml::from_str(&serialized).expect("deserialize");
        assert_eq!(reparsed, cfg);

        // Reset restores defaults without touching unrelated settings.
        let mut prefs = cfg.editor.clone();
        prefs.reset();
        assert_eq!(prefs, EditorPreferences::default());
        assert_eq!(prefs.effective_target_mb(), 9.5);

        // Validation bounds.
        let mut bad = AppConfig::default();
        bad.editor.preview_volume_pct = 201.0;
        assert!(bad.validate().is_err());

        let mut bad = AppConfig::default();
        bad.editor.preview_volume_pct = f32::NAN;
        assert!(bad.validate().is_err());

        let mut bad = AppConfig::default();
        bad.editor.custom_target_mb = Some(0.1);
        assert!(bad.validate().is_err());

        let mut bad = AppConfig::default();
        bad.editor.custom_target_mb = Some(3000.0);
        assert!(bad.validate().is_err());

        let bad = AppConfig {
            screenshots_dir: Some(PathBuf::from("   ")),
            ..AppConfig::default()
        };
        assert!(bad.validate().is_err());
    }
}
