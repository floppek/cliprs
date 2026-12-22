use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::media::{AudioCodec, AudioTrackKind};

/// Descriptor for a single audio track muxed into a saved clip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioTrackInfo {
    pub track_id: u8,
    pub kind: AudioTrackKind,
    pub codec: AudioCodec,
    pub sample_rate: u32,
    pub channels: u16,
    pub label: String,
}

/// Persisted and in-memory metadata for a saved video clip.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClipMetadata {
    /// Stable unique clip identifier (e.g. timestamp-based or UUID-style string).
    pub id: String,
    /// Full filesystem path to the `.mp4` clip file.
    pub path: PathBuf,
    /// File basename (e.g. `2026-12-15_20-58-00_Valorant.mp4`).
    pub filename: String,
    /// UTC timestamp when the clip was saved.
    pub created_at_utc: DateTime<Utc>,
    /// Clip playback duration in seconds.
    pub duration_secs: f64,
    /// Video width in pixels.
    pub width: u32,
    /// Video height in pixels.
    pub height: u32,
    /// File size on disk in bytes.
    pub size_bytes: u64,
    /// Detected or user-assigned game/application tag.
    pub game_tag: Option<String>,
    /// Independent audio tracks present in this clip.
    pub audio_tracks: Vec<AudioTrackInfo>,
    /// Optional cached thumbnail path on disk.
    #[serde(default)]
    pub thumbnail_path: Option<PathBuf>,
}
