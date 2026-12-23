use std::fmt;

use bytes::Bytes;
use serde::{Deserialize, Serialize};

/// Supported video compression codecs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodec {
    H264,
    Hevc,
    Av1,
}

impl VideoCodec {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::Hevc => "hevc",
            Self::Av1 => "av1",
        }
    }

    /// Human-readable display label for UI controls and diagnostics.
    pub fn display_label(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "HEVC",
            Self::Av1 => "AV1",
        }
    }

    /// Default output container file extension (without leading dot).
    pub fn container_ext(self) -> &'static str {
        match self {
            Self::H264 | Self::Hevc => "mp4",
            Self::Av1 => "webm",
        }
    }

    /// Returns `true` when this codec targets the WebM (`.webm`) container instead of MP4.
    pub fn is_webm(self) -> bool {
        matches!(self, Self::Av1)
    }
}

impl fmt::Display for VideoCodec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Supported audio compression / transport codecs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioCodec {
    Aac,
    Opus,
    Pcm,
}

impl AudioCodec {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Aac => "aac",
            Self::Opus => "opus",
            Self::Pcm => "pcm",
        }
    }
}

impl fmt::Display for AudioCodec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Output resolution target for capture / scaling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "preset", rename_all = "lowercase")]
pub enum ResolutionPreset {
    /// Keep native source capture dimensions.
    Source,
    /// Scale to fit 1080p height (1920x1080 for 16:9) while preserving aspect ratio.
    P1080,
    /// Scale to fit 720p height (1280x720 for 16:9) while preserving aspect ratio.
    P720,
    /// Explicit output dimensions (width and height should be even for 4:2:0 encoders).
    Custom { width: u32, height: u32 },
}

impl ResolutionPreset {
    /// Resolve target `(width, height)` given source dimensions, clamped to even values >= 2
    /// as required by H.264 / HEVC 4:2:0 hardware encoders.
    pub fn resolve(self, source_width: u32, source_height: u32) -> (u32, u32) {
        let src_w = source_width.max(2);
        let src_h = source_height.max(2);

        let (raw_w, raw_h) = match self {
            Self::Source => (src_w, src_h),
            Self::P1080 => scale_to_height(src_w, src_h, 1080),
            Self::P720 => scale_to_height(src_w, src_h, 720),
            Self::Custom { width, height } => (width.max(2), height.max(2)),
        };

        (ensure_even(raw_w), ensure_even(raw_h))
    }
}

fn scale_to_height(src_w: u32, src_h: u32, target_h: u32) -> (u32, u32) {
    if src_h <= target_h {
        return (src_w, src_h);
    }
    let scaled_w = ((u64::from(src_w) * u64::from(target_h)) / u64::from(src_h)) as u32;
    (scaled_w.max(2), target_h)
}

fn ensure_even(dim: u32) -> u32 {
    let clamped = dim.max(2);
    clamped & !1
}

/// One-click clip recording quality preset mapping to resolution, frame rate, bitrate, and
/// keyframe interval. Derived cleanly from [`AppConfig`](crate::AppConfig) fields so existing
/// `config.toml` files remain 100% backward-compatible with no extra persisted state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QualityPreset {
    /// 720p · 30 fps · 4 Mbps — smallest files, easy sharing.
    Low,
    /// 1080p · 30 fps · 8 Mbps — balanced quality and disk footprint.
    Medium,
    /// 1080p · 60 fps · 16 Mbps — smooth high-clarity gameplay.
    High,
    /// Native source · 60 fps · 50 Mbps · 1s GOP — near-lossless master.
    Lossless,
}

impl QualityPreset {
    /// Ordered list of all built-in quality presets from smallest to highest quality.
    pub const ALL: [Self; 4] = [Self::Low, Self::Medium, Self::High, Self::Lossless];

    /// Short display label used in segmented controls and summaries.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Low => "Low",
            Self::Medium => "Medium",
            Self::High => "High",
            Self::Lossless => "Lossless",
        }
    }

    /// Concise technical summary of the preset parameters.
    pub const fn summary(self) -> &'static str {
        match self {
            Self::Low => "720p · 30 fps · 4 Mbps",
            Self::Medium => "1080p · 30 fps · 8 Mbps",
            Self::High => "1080p · 60 fps · 16 Mbps",
            Self::Lossless => "Source · 60 fps · 50 Mbps",
        }
    }

    /// Short user-facing description of when to pick this preset.
    pub const fn description(self) -> &'static str {
        match self {
            Self::Low => "720p · 30 fps · 4 Mbps — small files, easy to share",
            Self::Medium => "1080p · 30 fps · 8 Mbps — balanced size & sharpness",
            Self::High => "1080p · 60 fps · 16 Mbps — smooth, crisp gameplay",
            Self::Lossless => "Source · 60 fps · 50 Mbps — near-lossless master",
        }
    }

    /// Target output resolution preset.
    pub const fn resolution(self) -> ResolutionPreset {
        match self {
            Self::Low => ResolutionPreset::P720,
            Self::Medium | Self::High => ResolutionPreset::P1080,
            Self::Lossless => ResolutionPreset::Source,
        }
    }

    /// Target capture/encode frame rate.
    pub const fn fps(self) -> u32 {
        match self {
            Self::Low | Self::Medium => 30,
            Self::High | Self::Lossless => 60,
        }
    }

    /// Target video bitrate in kbps (before optional `auto_compress` scaling).
    pub const fn bitrate_kbps(self) -> u32 {
        match self {
            Self::Low => 4_000,
            Self::Medium => 8_000,
            Self::High => 16_000,
            Self::Lossless => 50_000,
        }
    }

    /// Keyframe (IDR) interval in seconds.
    pub const fn keyframe_interval_secs(self) -> u32 {
        match self {
            Self::Low | Self::Medium | Self::High => 2,
            Self::Lossless => 1,
        }
    }
}

impl fmt::Display for QualityPreset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Preferred hardware or software video encoder backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EncoderPreference {
    Auto,
    Nvenc,
    Amf,
    QuickSync,
    Software,
}

impl fmt::Display for EncoderPreference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Auto => "auto",
            Self::Nvenc => "nvenc",
            Self::Amf => "amf",
            Self::QuickSync => "quicksync",
            Self::Software => "software",
        };
        f.write_str(label)
    }
}

/// Logical role of an audio track stored in a multi-track clip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioTrackKind {
    /// Game audio or full desktop system loopback.
    GameSystem,
    /// User microphone input (optionally denoised with RNNoise).
    Microphone,
    /// Isolated voice chat audio (e.g. Discord / TeamSpeak process loopback).
    VoiceChat,
}

impl AudioTrackKind {
    /// Default 1-based audio track identifier used inside the pipeline and MP4 muxer.
    pub fn default_track_id(self) -> u8 {
        match self {
            Self::GameSystem => 1,
            Self::Microphone => 2,
            Self::VoiceChat => 3,
        }
    }

    /// Human-readable track name written into clip metadata and MP4 handler names.
    pub fn label(self) -> &'static str {
        match self {
            Self::GameSystem => "Game / System",
            Self::Microphone => "Microphone",
            Self::VoiceChat => "Voice Chat",
        }
    }
}

impl fmt::Display for AudioTrackKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Pixel memory layout for captured video frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PixelFormat {
    Bgra8,
    Nv12,
}

/// Encoded video access unit produced by a [`crate::VideoEncoder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedVideoPacket {
    /// Presentation timestamp in microseconds on a monotonic pipeline clock.
    pub pts_us: i64,
    /// Decode timestamp in microseconds (equals `pts_us` when B-frames are disabled).
    pub dts_us: i64,
    /// Nominal frame duration in microseconds.
    pub duration_us: u64,
    /// `true` when this access unit begins an Instantaneous Decoder Refresh (IDR) GOP.
    pub is_keyframe: bool,
    /// Codec used to encode `data`.
    pub codec: VideoCodec,
    /// Encoded frame width in pixels.
    pub width: u32,
    /// Encoded frame height in pixels.
    pub height: u32,
    /// Encoded bitstream payload (Annex-B or length-prefixed NAL units as produced by the encoder).
    pub data: Bytes,
    /// Optional codec configuration record (e.g., Annex-B SPS/PPS/VPS or ISO BMFF avcC/hvcC).
    pub codec_config: Option<Bytes>,
}

impl EncodedVideoPacket {
    /// Approximate in-memory payload footprint in bytes.
    pub fn byte_len(&self) -> usize {
        self.data.len() + self.codec_config.as_ref().map_or(0, Bytes::len)
    }
}

/// Encoded audio frame produced by an [`crate::AudioEncoder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedAudioPacket {
    /// Logical audio track identifier (e.g. 1 = GameSystem, 2 = Microphone, 3 = VoiceChat).
    pub track_id: u8,
    /// Logical track classification.
    pub kind: AudioTrackKind,
    /// Presentation timestamp in microseconds on the shared monotonic clock.
    pub pts_us: i64,
    /// Frame duration in microseconds (e.g. ~21_333 us for 1024 AAC samples @ 48 kHz).
    pub duration_us: u64,
    /// Audio sample rate in Hz (typically 48_000).
    pub sample_rate: u32,
    /// Channel count (1 = mono, 2 = stereo).
    pub channels: u16,
    /// Audio codec of `data`.
    pub codec: AudioCodec,
    /// Raw encoded audio frame payload (e.g. raw AAC frame without ADTS header, or PCM bytes).
    pub data: Bytes,
    /// Optional ISO 14496-3 `AudioSpecificConfig` (e.g. 2 bytes for AAC-LC 48kHz stereo).
    pub audio_specific_config: Option<Bytes>,
}

impl EncodedAudioPacket {
    /// Approximate in-memory payload footprint in bytes.
    pub fn byte_len(&self) -> usize {
        self.data.len() + self.audio_specific_config.as_ref().map_or(0, Bytes::len)
    }
}

/// Multiplexed stream item fed into the in-memory ring buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaPacket {
    Video(EncodedVideoPacket),
    Audio(EncodedAudioPacket),
}

impl MediaPacket {
    pub fn pts_us(&self) -> i64 {
        match self {
            Self::Video(v) => v.pts_us,
            Self::Audio(a) => a.pts_us,
        }
    }

    pub fn byte_len(&self) -> usize {
        match self {
            Self::Video(v) => v.byte_len(),
            Self::Audio(a) => a.byte_len(),
        }
    }

    pub fn is_video(&self) -> bool {
        matches!(self, Self::Video(_))
    }

    pub fn is_audio(&self) -> bool {
        matches!(self, Self::Audio(_))
    }
}

/// Uncompressed interleaved 32-bit float PCM audio frame (`[-1.0, 1.0]`).
#[derive(Debug, Clone, PartialEq)]
pub struct AudioPcmFrame {
    /// Logical audio track identifier.
    pub track_id: u8,
    /// Logical audio track role.
    pub kind: AudioTrackKind,
    /// Presentation timestamp in microseconds.
    pub pts_us: i64,
    /// Sample rate in Hz (e.g., 48_000).
    pub sample_rate: u32,
    /// Interleaved channel count (1 = mono, 2 = stereo).
    pub channels: u16,
    /// Interleaved float32 PCM samples (`samples.len() == frames * channels`).
    pub samples: Vec<f32>,
}

impl AudioPcmFrame {
    /// Number of per-channel sample frames contained in this buffer.
    pub fn frame_count(&self) -> usize {
        if self.channels == 0 {
            0
        } else {
            self.samples.len() / usize::from(self.channels)
        }
    }

    /// Duration of this PCM buffer in microseconds.
    pub fn duration_us(&self) -> u64 {
        if self.sample_rate == 0 {
            return 0;
        }
        (self.frame_count() as u64).saturating_mul(1_000_000) / u64::from(self.sample_rate)
    }
}
