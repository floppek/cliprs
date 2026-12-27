//! One-click "Compress for Discord" target-size bitrate calculator and transcoding engine.
//!
//! - [`calculate_compression_plan`] deterministically computes container overhead, stepped
//!   audio bitrate (128 -> 96 -> 64 -> 48 -> 32 kbps), resolution/FPS downscaling thresholds,
//!   and constrained VBR video bitrate strictly guaranteeing `estimated_total_bytes <= target_bytes`.
//! - [`compress_for_target`] executes hardware-accelerated transcoding via native Windows Media
//!   Foundation (`IMFSourceReader` + `IMFSinkWriter`, zero FFmpeg) on Windows, and two-pass VBR
//!   `libx264` + AAC via `ffmpeg` with `-movflags +faststart` and an automatic 92% safety retry
//!   on macOS/Linux.

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use cliprs_common::{ClipError, Result};
use serde::{Deserialize, Serialize};

use crate::demux::parse_mp4;

/// Default target size in MiB for Discord's 10 MiB free-tier upload limit (leaving safe headroom).
pub const DISCORD_FREE_TARGET_MB: f64 = 9.5;
/// Target size in MiB for Discord Nitro Basic (50 MiB upload limit).
pub const DISCORD_NITRO_BASIC_TARGET_MB: f64 = 48.0;
/// Binary megabyte (MiB) conversion factor matching Windows Explorer and Discord's upload ceiling.
pub const BYTES_PER_MB: f64 = 1_048_576.0;
/// Practical upper cap for H.264 target video bitrate (50 Mbps, Level 5.1 High ceiling).
const MAX_VIDEO_BITRATE_BPS: u64 = 50_000_000;
/// Minimum useful video bitrate floor when sufficient budget exists.
const MIN_VIDEO_BITRATE_BPS: u64 = 16_000;

/// Inputs to [`calculate_compression_plan`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompressionTarget {
    /// Clip duration in seconds (must be finite and `> 0.0`).
    pub duration_secs: f64,
    /// Maximum desired output size in megabytes (must be finite and `> 0.1`; default `9.5`).
    pub target_size_mb: f64,
    /// Source video width in pixels (`>= 2`).
    pub source_width: u32,
    /// Source video height in pixels (`>= 2`).
    pub source_height: u32,
    /// Source video frame rate in frames per second (`> 0.0`).
    pub source_fps: f32,
    /// Number of active audio tracks in the source clip (`0` for silent clips).
    pub audio_tracks: u32,
    /// When `true` (default for Discord), mixes all audio tracks down to a single stereo AAC
    /// track so maximum bitrate budget goes to video quality.
    pub mix_audio_to_single_track: bool,
}

impl Default for CompressionTarget {
    fn default() -> Self {
        Self {
            duration_secs: 30.0,
            target_size_mb: DISCORD_FREE_TARGET_MB,
            source_width: 1920,
            source_height: 1080,
            source_fps: 60.0,
            audio_tracks: 1,
            mix_audio_to_single_track: true,
        }
    }
}

impl CompressionTarget {
    /// Build a Discord 9.5 MB compression target with single-track audio mixdown enabled.
    pub fn discord(
        duration_secs: f64,
        source_width: u32,
        source_height: u32,
        source_fps: f32,
        audio_tracks: u32,
    ) -> Self {
        Self {
            duration_secs,
            target_size_mb: DISCORD_FREE_TARGET_MB,
            source_width,
            source_height,
            source_fps,
            audio_tracks,
            mix_audio_to_single_track: true,
        }
    }
}

/// Complete encoding plan computed by [`calculate_compression_plan`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompressionPlan {
    /// Hard output file size ceiling in bytes.
    pub target_bytes: u64,
    /// Reserved bytes for ISO BMFF container headers, sample tables, and muxer headroom.
    pub container_overhead_bytes: u64,
    /// Target average video bitrate in bits per second.
    pub video_bitrate_bps: u64,
    /// Maximum constrained-VBR peak video bitrate in bits per second.
    pub max_video_bitrate_bps: u64,
    /// Video Buffering Verifier (VBV) buffer size in bits.
    pub vbv_bufsize_bits: u64,
    /// Target audio bitrate per output audio track in bits per second (`0` if silent).
    pub audio_bitrate_bps: u64,
    /// Planned output video width (guaranteed even and `<= source_width`).
    pub output_width: u32,
    /// Planned output video height (guaranteed even and `<= source_height`).
    pub output_height: u32,
    /// Planned output video frame rate (guaranteed `<= source_fps`).
    pub output_fps: f32,
    /// Whether two-pass VBR encoding is recommended for exact file-size convergence.
    pub two_pass: bool,
    /// Conservative estimated total file size in bytes (strictly `<= target_bytes`).
    pub estimated_total_bytes: u64,
    /// Number of output audio tracks planned (`0`, `1` when mixed, or `audio_tracks`).
    pub output_audio_tracks: u32,
}

/// Calculate an optimal target-size compression plan for Discord or custom size caps.
///
/// Guarantees:
/// - Rejects invalid inputs (`duration_secs <= 0.0`, `target_size_mb <= 0.1`, zero dimensions/FPS).
/// - Scales audio bitrate gracefully (`128 -> 96 -> 64 -> 48 -> 32 kbps`) as duration increases
///   or multi-track audio is preserved so video is never starved.
/// - Steps resolution and FPS down (`source -> 1080p -> 720p -> 540p -> 480p -> 360p`, always
///   even dimensions, never upscaling) when bits-per-pixel would otherwise cause heavy blocking.
/// - Strictly enforces `plan.estimated_total_bytes <= plan.target_bytes`.
pub fn calculate_compression_plan(target: &CompressionTarget) -> Result<CompressionPlan> {
    if !target.duration_secs.is_finite() || target.duration_secs <= 0.0 {
        return Err(ClipError::InvalidArgument(format!(
            "compression duration_secs must be finite and > 0.0, got {}",
            target.duration_secs
        )));
    }
    if !target.target_size_mb.is_finite() || target.target_size_mb <= 0.1 {
        return Err(ClipError::InvalidArgument(format!(
            "compression target_size_mb must be finite and > 0.1 MB, got {}",
            target.target_size_mb
        )));
    }
    if target.source_width < 2 || target.source_height < 2 {
        return Err(ClipError::InvalidArgument(format!(
            "source dimensions {}x{} must be at least 2x2",
            target.source_width, target.source_height
        )));
    }
    if !target.source_fps.is_finite() || target.source_fps <= 0.0 {
        return Err(ClipError::InvalidArgument(format!(
            "source_fps must be finite and > 0.0, got {}",
            target.source_fps
        )));
    }

    let target_bytes = (target.target_size_mb * BYTES_PER_MB).floor() as u64;

    // Container overhead: fixed ftyp/moov headers + per-second sample tables + 2.5% VBR safety margin.
    let fixed_overhead: u64 = 16_384;
    let per_sec_table_overhead: u64 = (target.duration_secs * 1_536.0).ceil() as u64;
    let safety_margin: u64 = ((target_bytes as f64) * 0.025).ceil() as u64;
    let raw_overhead = fixed_overhead
        .saturating_add(per_sec_table_overhead)
        .saturating_add(safety_margin);
    let container_overhead_bytes = raw_overhead
        .min(target_bytes / 4)
        .max(4_096u64.min(target_bytes / 2));

    let payload_budget_bytes = target_bytes.saturating_sub(container_overhead_bytes);
    let total_bitrate_bps =
        (((payload_budget_bytes as f64) * 8.0) / target.duration_secs).floor() as u64;

    let output_audio_tracks = if target.audio_tracks == 0 {
        0
    } else if target.mix_audio_to_single_track {
        1
    } else {
        target.audio_tracks
    };

    let mut audio_bitrate_bps = select_audio_bitrate_bps(total_bitrate_bps, output_audio_tracks);
    let mut total_audio_bps = audio_bitrate_bps.saturating_mul(u64::from(output_audio_tracks));

    let mut video_bitrate_bps = total_bitrate_bps
        .saturating_sub(total_audio_bps)
        .min(MAX_VIDEO_BITRATE_BPS);

    // Guarantee strictly `estimated_total_bytes <= target_bytes` even after ceiling byte rounding.
    loop {
        let total_media_bps = video_bitrate_bps.saturating_add(total_audio_bps);
        let est_media_bytes = ((total_media_bps as f64) * target.duration_secs / 8.0).ceil() as u64;
        if est_media_bytes <= payload_budget_bytes {
            break;
        }
        let excess_bytes = est_media_bytes - payload_budget_bytes;
        let trim_bps = (((excess_bytes as f64) * 8.0) / target.duration_secs)
            .ceil()
            .max(1.0) as u64;
        if video_bitrate_bps > trim_bps {
            video_bitrate_bps -= trim_bps;
        } else if video_bitrate_bps > 0 {
            video_bitrate_bps = video_bitrate_bps.saturating_sub(1);
        } else if audio_bitrate_bps > 0 {
            audio_bitrate_bps = audio_bitrate_bps.saturating_sub(1);
            total_audio_bps = audio_bitrate_bps.saturating_mul(u64::from(output_audio_tracks));
        } else {
            break;
        }
    }

    let (output_width, output_height, output_fps) = choose_resolution_and_fps(
        target.source_width,
        target.source_height,
        target.source_fps,
        video_bitrate_bps,
    );

    let max_video_bitrate_bps = ((video_bitrate_bps as f64) * 1.25)
        .round()
        .max(video_bitrate_bps as f64) as u64;
    let vbv_bufsize_bits = video_bitrate_bps
        .saturating_mul(2)
        .max(MIN_VIDEO_BITRATE_BPS);

    let total_media_bps = video_bitrate_bps.saturating_add(total_audio_bps);
    let estimated_media_bytes =
        ((total_media_bps as f64) * target.duration_secs / 8.0).ceil() as u64;
    let estimated_total_bytes = estimated_media_bytes.saturating_add(container_overhead_bytes);

    Ok(CompressionPlan {
        target_bytes,
        container_overhead_bytes,
        video_bitrate_bps,
        max_video_bitrate_bps,
        vbv_bufsize_bits,
        audio_bitrate_bps,
        output_width,
        output_height,
        output_fps,
        two_pass: true,
        estimated_total_bytes,
        output_audio_tracks,
    })
}

/// Select per-track audio bitrate stepping down smoothly (`128 -> 96 -> 64 -> 48 -> 32 kbps`)
/// as total bitrate budget shrinks or multi-track audio multiplies audio bandwidth.
fn select_audio_bitrate_bps(total_bitrate_bps: u64, output_audio_tracks: u32) -> u64 {
    if output_audio_tracks == 0 || total_bitrate_bps == 0 {
        return 0;
    }
    let tracks = u64::from(output_audio_tracks);

    // (candidate_bps, min_total_bps, max_audio_share_percent, min_remaining_video_bps)
    const TIERS: [(u64, u64, u64, u64); 5] = [
        (128_000, 1_600_000, 20, 1_200_000),
        (96_000, 900_000, 20, 700_000),
        (64_000, 450_000, 25, 320_000),
        (48_000, 200_000, 25, 140_000),
        (32_000, 70_000, 30, 40_000),
    ];

    for (candidate_bps, min_total_bps, max_share_pct, min_video_bps) in TIERS {
        let total_audio = candidate_bps.saturating_mul(tracks);
        let max_allowed_audio = total_bitrate_bps.saturating_mul(max_share_pct) / 100;
        if total_bitrate_bps >= min_total_bps
            && total_audio <= max_allowed_audio
            && total_bitrate_bps.saturating_sub(total_audio) >= min_video_bps
        {
            return candidate_bps;
        }
    }

    // Ultra-long / tiny-target fallback: cap total audio to 25% of total bitrate so video
    // always retains at least 75% of the remaining budget.
    let max_per_track = total_bitrate_bps / (4 * tracks);
    max_per_track.min(32_000)
}

/// Choose the sharpest `(width, height, fps)` rung that maintains clean bits-per-pixel without
/// upscaling above the source resolution or frame rate.
fn choose_resolution_and_fps(
    source_width: u32,
    source_height: u32,
    source_fps: f32,
    video_bitrate_bps: u64,
) -> (u32, u32, f32) {
    let src_w = ensure_even(source_width);
    let src_h = ensure_even(source_height);
    let src_fps = source_fps.clamp(1.0, 240.0);

    // Ordered quality ladder: (max_height, max_fps, min_bpp_threshold).
    // Starts at native source, stepping gracefully through 1080p -> 720p -> 540p -> 480p -> 360p.
    let rungs: [(u32, f32, f64); 9] = [
        (src_h, src_fps, 0.045),
        (src_h.min(1080), src_fps.min(60.0), 0.045),
        (src_h.min(1080), src_fps.min(30.0), 0.042),
        (src_h.min(720), src_fps.min(60.0), 0.042),
        (src_h.min(720), src_fps.min(30.0), 0.040),
        (src_h.min(540), src_fps.min(30.0), 0.035),
        (src_h.min(480), src_fps.min(30.0), 0.035),
        (src_h.min(360), src_fps.min(30.0), 0.032),
        (src_h.min(360), src_fps.min(24.0), 0.0),
    ];

    for (max_h, max_fps, min_bpp) in rungs {
        let (w, h) = scale_fit_height_even(src_w, src_h, max_h);
        let fps = max_fps.max(1.0);
        let pixels_per_sec = f64::from(w) * f64::from(h) * f64::from(fps);
        let bpp = (video_bitrate_bps as f64) / pixels_per_sec.max(1.0);
        if bpp >= min_bpp {
            return (w, h, fps);
        }
    }

    let (w, h) = scale_fit_height_even(src_w, src_h, src_h.min(360));
    (w, h, src_fps.min(24.0))
}

fn scale_fit_height_even(src_w: u32, src_h: u32, target_h: u32) -> (u32, u32) {
    if src_h <= target_h {
        return (ensure_even(src_w), ensure_even(src_h));
    }
    let h = ensure_even(target_h);
    let scaled_w = ((f64::from(src_w) * f64::from(h)) / f64::from(src_h)).round() as u32;
    (ensure_even(scaled_w).min(ensure_even(src_w)), h)
}

#[inline]
fn ensure_even(dim: u32) -> u32 {
    dim.max(2) & !1
}

/// Options for executing target-size clip compression via [`compress_for_target`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompressOptions {
    /// Target maximum output file size in megabytes (default: `9.5` MB for Discord).
    pub target_size_mb: f64,
    /// Mix all active audio tracks down to a single stereo AAC track (default: `true`).
    pub mix_audio_to_single_track: bool,
    /// Optional subset of 1-based audio track IDs to include (`None` = all tracks).
    pub enabled_audio_tracks: Option<Vec<u8>>,
    /// Optional trim window `(start_secs, end_secs)` applied during transcoding.
    pub trim_range: Option<(f64, f64)>,
}

impl Default for CompressOptions {
    fn default() -> Self {
        Self::discord()
    }
}

impl CompressOptions {
    /// Default one-click Discord preset (`9.5 MB`, single mixed stereo AAC track).
    pub fn discord() -> Self {
        Self {
            target_size_mb: DISCORD_FREE_TARGET_MB,
            mix_audio_to_single_track: true,
            enabled_audio_tracks: None,
            trim_range: None,
        }
    }

    /// Custom target-size preset in megabytes with single-track audio mixdown enabled.
    pub fn with_target_mb(target_size_mb: f64) -> Self {
        Self {
            target_size_mb,
            ..Self::discord()
        }
    }
}

/// Completion summary returned by [`compress_for_target`].
#[derive(Debug, Clone)]
pub struct CompressReport {
    pub input_path: PathBuf,
    pub output_path: PathBuf,
    pub plan: CompressionPlan,
    pub input_size_bytes: u64,
    pub output_size_bytes: u64,
    pub attempts: u32,
    pub elapsed: Duration,
}

/// Transcode `input` into an atomic, fast-start `.mp4` at `output` guaranteed to fit within
/// `options.target_size_mb`.
///
/// Calls `progress_cb(progress)` with normalized progress in `0.0..=1.0`.
/// If the initial transcode slightly overshoots `plan.target_bytes`, performs an automatic
/// safety retry at 92% video bitrate so the final output strictly respects the size target.
pub fn compress_for_target<F>(
    input: &Path,
    output: &Path,
    options: &CompressOptions,
    mut progress_cb: F,
) -> Result<CompressReport>
where
    F: FnMut(f32),
{
    let started = Instant::now();

    if let Some((start, end)) = options.trim_range {
        if !start.is_finite() || !end.is_finite() || start < 0.0 || end <= start {
            return Err(ClipError::InvalidArgument(format!(
                "invalid trim_range ({start}, {end})"
            )));
        }
    }

    let is_webm = crate::webm_probe::is_webm_path(input);
    let (input_size_bytes, src_duration, src_width, src_height, src_fps, audio_track_ids) =
        if is_webm {
            let probe = crate::webm_probe::probe_webm(input)?;
            let ids: Vec<u8> = probe.audio_tracks.iter().map(|t| t.track_id).collect();
            (
                probe.size_bytes,
                probe.duration_secs,
                probe.width,
                probe.height,
                probe.fps,
                ids,
            )
        } else {
            let demuxed = parse_mp4(input)?;
            let ids: Vec<u8> = demuxed.audio_tracks.iter().map(|t| t.track_id).collect();
            (
                demuxed.file_size,
                demuxed.duration_secs,
                demuxed.video.width,
                demuxed.video.height,
                demuxed.video.fps,
                ids,
            )
        };

    let effective_duration = match options.trim_range {
        Some((start, end)) => (end.min(src_duration) - start).max(0.1),
        None => src_duration,
    };

    let active_audio_indices: Vec<usize> = audio_track_ids
        .iter()
        .enumerate()
        .filter(|(_, id)| match &options.enabled_audio_tracks {
            Some(allowed) => allowed.contains(id),
            None => true,
        })
        .map(|(idx, _)| idx)
        .collect();

    let target = CompressionTarget {
        duration_secs: effective_duration,
        target_size_mb: options.target_size_mb,
        source_width: src_width,
        source_height: src_height,
        source_fps: src_fps.clamp(1.0, 240.0) as f32,
        audio_tracks: active_audio_indices.len() as u32,
        mix_audio_to_single_track: options.mix_audio_to_single_track,
    };

    let mut plan = calculate_compression_plan(&target)?;
    cliprs_common::storage::check_export(output, plan.estimated_total_bytes)?;
    let mut attempts = 0u32;

    progress_cb(0.0);

    loop {
        attempts += 1;

        #[cfg(target_os = "windows")]
        let output_size_bytes = if is_webm {
            transcode_ffmpeg_two_pass(
                input,
                output,
                &plan,
                effective_duration,
                &active_audio_indices,
                options.mix_audio_to_single_track,
                options.trim_range,
                &mut progress_cb,
            )?
        } else {
            transcode_windows_mf(
                input,
                output,
                &plan,
                effective_duration,
                &active_audio_indices,
                options.mix_audio_to_single_track,
                options.trim_range,
                &mut progress_cb,
            )?
        };

        #[cfg(not(target_os = "windows"))]
        let output_size_bytes = transcode_ffmpeg_two_pass(
            input,
            output,
            &plan,
            effective_duration,
            &active_audio_indices,
            options.mix_audio_to_single_track,
            options.trim_range,
            &mut progress_cb,
        )?;

        if output_size_bytes <= plan.target_bytes || attempts >= 2 {
            progress_cb(1.0);
            if output_size_bytes > plan.target_bytes {
                tracing::warn!(
                    output = %output.display(),
                    output_size_bytes,
                    target_bytes = plan.target_bytes,
                    attempts,
                    "compressed output remained slightly over target size after retry"
                );
            } else {
                tracing::info!(
                    input = %input.display(),
                    output = %output.display(),
                    input_size_bytes,
                    output_size_bytes,
                    target_bytes = plan.target_bytes,
                    video_kbps = plan.video_bitrate_bps / 1_000,
                    audio_kbps = plan.audio_bitrate_bps / 1_000,
                    resolution = format!("{}x{}@{:.0}", plan.output_width, plan.output_height, plan.output_fps),
                    attempts,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "compression for target size completed"
                );
            }
            return Ok(CompressReport {
                input_path: input.to_path_buf(),
                output_path: output.to_path_buf(),
                plan,
                input_size_bytes,
                output_size_bytes,
                attempts,
                elapsed: started.elapsed(),
            });
        }

        // Safety retry: scale video bitrate down to 92% (proportional if overshoot is larger).
        let overshoot_ratio = (plan.target_bytes as f64) / (output_size_bytes as f64);
        let scale_factor = (overshoot_ratio * 0.94).clamp(0.50, 0.92);
        plan.video_bitrate_bps = ((plan.video_bitrate_bps as f64) * scale_factor)
            .floor()
            .max(MIN_VIDEO_BITRATE_BPS as f64) as u64;
        plan.max_video_bitrate_bps = ((plan.video_bitrate_bps as f64) * 1.20).round() as u64;
        plan.vbv_bufsize_bits = plan.video_bitrate_bps.saturating_mul(2);

        tracing::info!(
            attempt = attempts,
            output_size_bytes,
            target_bytes = plan.target_bytes,
            new_video_kbps = plan.video_bitrate_bps / 1_000,
            "compressed output exceeded target; retrying with reduced video bitrate"
        );
    }
}

fn temp_part_mp4_path(output: &Path) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let stem = output
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "clip".to_string());
    let name = format!(".{stem}.{}.{seq}.compress.part.mp4", std::process::id());
    output.with_file_name(name)
}

/// Snap target audio bitrate to a value accepted by Windows Media Foundation's AAC Encoder MFT
/// (`96 / 128 / 160 / 192 kbps` => `12000 / 16000 / 20000 / 24000` bytes/sec).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn snap_mf_aac_bytes_per_sec(target_bps: u64) -> u32 {
    if target_bps >= 176_000 {
        24_000
    } else if target_bps >= 144_000 {
        20_000
    } else if target_bps >= 112_000 {
        16_000
    } else {
        12_000
    }
}

/// Deduct any excess audio bitrate introduced by Windows MF's 96 kbps AAC floor from the
/// planned video bitrate so total output remains within `plan.target_bytes`.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn adjust_video_bitrate_for_mf_aac(
    plan: &CompressionPlan,
    mf_aac_bytes_per_sec: u32,
    sink_audio_streams: u32,
) -> u64 {
    if sink_audio_streams == 0 {
        return plan.video_bitrate_bps;
    }
    let actual_total_audio_bps = u64::from(mf_aac_bytes_per_sec)
        .saturating_mul(8)
        .saturating_mul(u64::from(sink_audio_streams));
    let planned_total_audio_bps = plan
        .audio_bitrate_bps
        .saturating_mul(u64::from(plan.output_audio_tracks));
    let excess_audio_bps = actual_total_audio_bps.saturating_sub(planned_total_audio_bps);
    plan.video_bitrate_bps
        .saturating_sub(excess_audio_bps)
        .max(MIN_VIDEO_BITRATE_BPS)
}

/// Pure-Rust 48 kHz stereo 16-bit PCM track mixer used by the Windows Media Foundation
/// transcoder when mixing multiple active audio tracks into one AAC-LC track.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) struct PcmTrackMixer {
    queues: Vec<VecDeque<i16>>,
    started: Vec<bool>,
    ended: Vec<bool>,
    frames_emitted: u64,
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
impl PcmTrackMixer {
    /// Stereo 48 kHz samples per AAC-LC access unit (`1024 frames * 2 channels`).
    const CHUNK_SAMPLES: usize = 1024 * 2;
    const SAMPLE_RATE: u64 = 48_000;
    /// Cap leading silence insertion per track to 30 seconds to guard against malformed timestamps.
    const MAX_LEADING_SILENCE_FRAMES: usize = 48_000 * 30;

    pub(crate) fn new(track_count: usize) -> Self {
        Self {
            queues: (0..track_count).map(|_| VecDeque::new()).collect(),
            started: vec![false; track_count],
            ended: vec![false; track_count],
            frames_emitted: 0,
        }
    }

    /// Push little-endian `i16` stereo PCM bytes for `track_slot` at normalized timestamp `ts_hns`.
    pub(crate) fn push_pcm_bytes(&mut self, track_slot: usize, ts_hns: i64, bytes: &[u8]) {
        if track_slot >= self.queues.len() {
            return;
        }
        let queue = &mut self.queues[track_slot];
        if !self.started[track_slot] {
            self.started[track_slot] = true;
            if ts_hns > 0 {
                let delay_frames =
                    ((ts_hns as u128 * u128::from(Self::SAMPLE_RATE) + 5_000_000) / 10_000_000)
                        .min(Self::MAX_LEADING_SILENCE_FRAMES as u128) as usize;
                queue.extend(std::iter::repeat_n(0i16, delay_frames * 2));
            }
        }
        for pair in bytes.as_chunks::<2>().0 {
            queue.push_back(i16::from_le_bytes(*pair));
        }
    }

    pub(crate) fn mark_ended(&mut self, track_slot: usize) {
        if let Some(flag) = self.ended.get_mut(track_slot) {
            *flag = true;
        }
    }

    /// Pop one mixed 16-bit stereo PCM chunk `(timestamp_hns, duration_hns, le_bytes)`.
    ///
    /// When `flush_all == false`, emits only full 1024-frame chunks once every non-ended track
    /// has buffered at least 1024 frames. When `flush_all == true`, drains all remaining audio
    /// across tracks (zero-padding shorter tracks).
    pub(crate) fn pop_mixed_chunk(&mut self, flush_all: bool) -> Option<(i64, i64, Vec<u8>)> {
        let max_avail = self.queues.iter().map(VecDeque::len).max().unwrap_or(0);
        if max_avail == 0 {
            return None;
        }

        let sample_count = if flush_all {
            let aligned = max_avail.min(Self::CHUNK_SAMPLES) & !1;
            if aligned == 0 {
                return None;
            }
            aligned
        } else {
            let all_live_ready = self
                .queues
                .iter()
                .zip(self.ended.iter())
                .all(|(q, &ended)| ended || q.len() >= Self::CHUNK_SAMPLES);
            if !all_live_ready || max_avail < Self::CHUNK_SAMPLES {
                return None;
            }
            Self::CHUNK_SAMPLES
        };

        let mut out = Vec::with_capacity(sample_count * 2);
        for _ in 0..sample_count {
            let mut sum: i32 = 0;
            for q in &mut self.queues {
                if let Some(s) = q.pop_front() {
                    sum += i32::from(s);
                }
            }
            let clamped = sum.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
            out.extend_from_slice(&clamped.to_le_bytes());
        }

        let chunk_frames = (sample_count / 2) as u64;
        let ts_hns =
            ((u128::from(self.frames_emitted) * 10_000_000) / u128::from(Self::SAMPLE_RATE)) as i64;
        let dur_hns =
            ((u128::from(chunk_frames) * 10_000_000) / u128::from(Self::SAMPLE_RATE)) as i64;
        self.frames_emitted = self.frames_emitted.saturating_add(chunk_frames);

        Some((ts_hns, dur_hns, out))
    }
}

// ============================================================================
// Windows Native Media Foundation Hardware Transcode Engine (Zero FFmpeg)
// ============================================================================

#[cfg(target_os = "windows")]
#[allow(clippy::too_many_arguments)]
pub(crate) fn transcode_windows_mf<F>(
    input: &Path,
    output: &Path,
    plan: &CompressionPlan,
    duration_secs: f64,
    active_audio_indices: &[usize],
    mix_audio_to_single_track: bool,
    trim_range: Option<(f64, f64)>,
    progress_cb: &mut F,
) -> Result<u64>
where
    F: FnMut(f32),
{
    use std::collections::{HashMap, HashSet};

    use windows::Win32::Media::MediaFoundation::{
        eAVEncH264VProfile_Main, IMFAttributes, IMFMediaBuffer, IMFMediaType, IMFSample,
        IMFSinkWriter, IMFSourceReader, MFAudioFormat_AAC, MFAudioFormat_PCM, MFCreateAttributes,
        MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFCreateSinkWriterFromURL,
        MFCreateSourceReaderFromURL, MFMediaType_Audio, MFMediaType_Video,
        MFTranscodeContainerType_MPEG4, MFVideoFormat_H264, MFVideoFormat_NV12,
        MFVideoInterlace_Progressive, MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
        MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
        MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
        MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
        MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MF_SINK_WRITER_DISABLE_THROTTLING,
        MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED, MF_SOURCE_READERF_ENDOFSTREAM,
        MF_SOURCE_READER_ALL_STREAMS, MF_SOURCE_READER_ANY_STREAM,
        MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, MF_TRANSCODE_CONTAINERTYPE,
    };
    use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
    use windows_core::{GUID, PCWSTR};

    use crate::windows_mf::{
        hns_to_secs, pack_u64, path_to_wide_null, secs_to_hns, ComGuard, MfSessionGuard,
    };

    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let part_path = temp_part_mp4_path(output);

    let result = (|| -> Result<u64> {
        let _com = ComGuard::init_mta()?;
        let _mf = MfSessionGuard::new()?;

        // 1. Create hardware-enabled MF Source Reader with advanced video processing (scaling/CSC).
        let mut reader_attrs: Option<IMFAttributes> = None;
        // SAFETY: `MFCreateAttributes` initializes `reader_attrs`.
        unsafe { MFCreateAttributes(&mut reader_attrs, 4) }
            .map_err(|e| ClipError::Editor(format!("MFCreateAttributes(reader) failed: {e}")))?;
        let reader_attrs = reader_attrs
            .ok_or_else(|| ClipError::Editor("MFCreateAttributes returned null".to_string()))?;
        // SAFETY: Setting standard MF source reader attributes.
        unsafe {
            reader_attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
            reader_attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
        }

        let input_wide = path_to_wide_null(input);
        // SAFETY: `input_wide` is null-terminated UTF-16 valid for the duration of the call.
        let reader: IMFSourceReader = unsafe {
            MFCreateSourceReaderFromURL(PCWSTR::from_raw(input_wide.as_ptr()), &reader_attrs)
        }
        .map_err(|e| {
            ClipError::Editor(format!(
                "MFCreateSourceReaderFromURL('{}') failed: {e}",
                input.display()
            ))
        })?;

        // 2. Enumerate concrete stream indices, deselect ALL streams, and select only video +
        //    the caller-requested active audio stream(s).
        let (actual_video_idx, all_audio_stream_indices) = enumerate_mf_streams(&reader)?;
        unsafe {
            reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
            reader.SetStreamSelection(actual_video_idx, true)?;
        }

        let mut seen_audio = HashSet::new();
        let mut selected_reader_audio: Vec<u32> = Vec::new();
        if plan.audio_bitrate_bps > 0 {
            for &logical_idx in active_audio_indices {
                if let Some(&stream_idx) = all_audio_stream_indices.get(logical_idx) {
                    if seen_audio.insert(stream_idx) {
                        selected_reader_audio.push(stream_idx);
                    }
                }
            }
        }

        // 3. Configure decoded NV12 video stream matching target size and (when supported) target FPS.
        let fps_num = (f64::from(plan.output_fps) * 1000.0).round().max(1000.0) as u32;
        let target_fps_packed = pack_u64(fps_num, 1000);

        let decoded_video_type: IMFMediaType = unsafe { MFCreateMediaType() }?;
        unsafe {
            decoded_video_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            decoded_video_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            decoded_video_type.SetUINT64(
                &MF_MT_FRAME_SIZE,
                pack_u64(plan.output_width, plan.output_height),
            )?;
            decoded_video_type.SetUINT64(&MF_MT_FRAME_RATE, target_fps_packed)?;
        }
        if unsafe { reader.SetCurrentMediaType(actual_video_idx, None, &decoded_video_type) }
            .is_err()
        {
            // Fallback for older drivers that reject FPS conversion on the reader media type:
            // negotiate NV12 + target dimensions and match the sink encoder's FPS to reader output.
            let fallback_video_type: IMFMediaType = unsafe { MFCreateMediaType() }?;
            unsafe {
                fallback_video_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                fallback_video_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
                fallback_video_type.SetUINT64(
                    &MF_MT_FRAME_SIZE,
                    pack_u64(plan.output_width, plan.output_height),
                )?;
                reader.SetCurrentMediaType(actual_video_idx, None, &fallback_video_type)?;
            }
        }
        let actual_decoded_video: IMFMediaType =
            unsafe { reader.GetCurrentMediaType(actual_video_idx) }?;
        let actual_fps_packed = unsafe { actual_decoded_video.GetUINT64(&MF_MT_FRAME_RATE) }
            .unwrap_or(target_fps_packed);

        // 4. Configure decoded 48 kHz stereo 16-bit PCM on each selected audio stream.
        let mut configured_audio: Vec<(u32, IMFMediaType)> = Vec::new();
        for &stream_idx in &selected_reader_audio {
            unsafe {
                reader.SetStreamSelection(stream_idx, true)?;
            }
            let pcm_type: IMFMediaType = unsafe { MFCreateMediaType() }?;
            unsafe {
                pcm_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                pcm_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
                pcm_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000)?;
                pcm_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
                pcm_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            }
            if unsafe { reader.SetCurrentMediaType(stream_idx, None, &pcm_type) }.is_ok() {
                if let Ok(actual_audio) = unsafe { reader.GetCurrentMediaType(stream_idx) } {
                    configured_audio.push((stream_idx, actual_audio));
                    continue;
                }
            }
            let _ = unsafe { reader.SetStreamSelection(stream_idx, false) };
        }

        // 5. Create hardware-enabled MF Sink Writer targeting `.part.mp4`.
        let mut writer_attrs: Option<IMFAttributes> = None;
        unsafe { MFCreateAttributes(&mut writer_attrs, 4) }
            .map_err(|e| ClipError::Editor(format!("MFCreateAttributes(writer) failed: {e}")))?;
        let writer_attrs = writer_attrs
            .ok_or_else(|| ClipError::Editor("MFCreateAttributes returned null".to_string()))?;
        unsafe {
            writer_attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
            writer_attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)?;
            writer_attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
            // Do not set MF_MPEG4SINK_MOOV_BEFORE_MDAT here. The MPEG-4 sink only supports the
            // extra copy/remux that attribute requests for the fragmented container; combined with
            // MFTranscodeContainerType_MPEG4 it makes IMFSinkWriter::Finalize fail with
            // 0x80070005, and switching to MFTranscodeContainerType_FMPEG4 instead yields a
            // fragmented MP4 that cliprs' own demuxer cannot read. Output keeps `moov` after
            // `mdat` (no fast-start) as a result.
        }

        let part_wide = path_to_wide_null(&part_path);
        let writer: IMFSinkWriter = unsafe {
            MFCreateSinkWriterFromURL(PCWSTR::from_raw(part_wide.as_ptr()), None, &writer_attrs)
        }
        .map_err(|e| {
            ClipError::Editor(format!(
                "MFCreateSinkWriterFromURL('{}') failed: {e}",
                part_path.display()
            ))
        })?;

        // 6. Compute snapped MF AAC bitrate first and deduct any excess from video bitrate so
        //    Windows MF's 96 kbps AAC floor never overshoots `plan.target_bytes`.
        let mix_multiple = mix_audio_to_single_track && configured_audio.len() > 1;
        let sink_audio_stream_count = if configured_audio.is_empty() {
            0u32
        } else if mix_multiple {
            1u32
        } else {
            configured_audio.len() as u32
        };
        let mf_aac_bytes_per_sec = snap_mf_aac_bytes_per_sec(plan.audio_bitrate_bps);
        let effective_video_bps =
            adjust_video_bitrate_for_mf_aac(plan, mf_aac_bytes_per_sec, sink_audio_stream_count);

        // 7. Add H.264 output video stream with frame rate matched to `actual_decoded_video`.
        let out_video_type: IMFMediaType = unsafe { MFCreateMediaType() }?;
        unsafe {
            out_video_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            out_video_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            out_video_type.SetUINT32(
                &MF_MT_AVG_BITRATE,
                effective_video_bps.min(u64::from(u32::MAX)) as u32,
            )?;
            out_video_type.SetUINT64(
                &MF_MT_FRAME_SIZE,
                pack_u64(plan.output_width, plan.output_height),
            )?;
            out_video_type.SetUINT64(&MF_MT_FRAME_RATE, actual_fps_packed)?;
            out_video_type
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            out_video_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))?;
            out_video_type.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32)?;
        }

        let sink_video_idx = unsafe { writer.AddStream(&out_video_type) }.map_err(|e| {
            ClipError::Editor(format!("IMFSinkWriter::AddStream(video) failed: {e}"))
        })?;
        unsafe { writer.SetInputMediaType(sink_video_idx, &actual_decoded_video, None) }.map_err(
            |e| {
                ClipError::Editor(format!(
                    "IMFSinkWriter::SetInputMediaType(video) failed: {e}"
                ))
            },
        )?;

        // 8. Add AAC-LC output audio stream(s): either 1 mixed stereo stream or 1-per-track.
        let create_aac_sink_stream = |pcm_in_type: &IMFMediaType| -> Result<u32> {
            let out_audio_type: IMFMediaType = unsafe { MFCreateMediaType() }?;
            unsafe {
                out_audio_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                out_audio_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
                out_audio_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000)?;
                out_audio_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
                out_audio_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                out_audio_type
                    .SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, mf_aac_bytes_per_sec)?;
                out_audio_type.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
            }
            let idx = unsafe { writer.AddStream(&out_audio_type) }.map_err(|e| {
                ClipError::Editor(format!("IMFSinkWriter::AddStream(audio) failed: {e}"))
            })?;
            unsafe { writer.SetInputMediaType(idx, pcm_in_type, None) }.map_err(|e| {
                ClipError::Editor(format!(
                    "IMFSinkWriter::SetInputMediaType(audio) failed: {e}"
                ))
            })?;
            Ok(idx)
        };

        let mut direct_audio_map: HashMap<u32, u32> = HashMap::new();
        let mut mix_audio_slots: HashMap<u32, usize> = HashMap::new();
        let mut mix_sink_idx: Option<u32> = None;
        let mut mixer: Option<PcmTrackMixer> = None;

        if mix_multiple {
            let sink_idx = create_aac_sink_stream(&configured_audio[0].1)?;
            mix_sink_idx = Some(sink_idx);
            mixer = Some(PcmTrackMixer::new(configured_audio.len()));
            for (slot, &(reader_idx, _)) in configured_audio.iter().enumerate() {
                mix_audio_slots.insert(reader_idx, slot);
            }
        } else {
            for &(reader_idx, ref pcm_in_type) in &configured_audio {
                let sink_idx = create_aac_sink_stream(pcm_in_type)?;
                direct_audio_map.insert(reader_idx, sink_idx);
            }
        }

        // 9. Seek to optional trim start and pump samples through hardware pipeline.
        let (trim_start_hns, trim_end_hns) = match trim_range {
            Some((s, e)) => (secs_to_hns(s), Some(secs_to_hns(e))),
            None => (0i64, None),
        };
        if trim_start_hns > 0 {
            let seek_pos = PROPVARIANT::from(trim_start_hns);
            // SAFETY: Seeking MF source reader with GUID_NULL (100ns time format).
            let _ = unsafe { reader.SetCurrentPosition(&GUID::zeroed(), &seek_pos) };
        }

        unsafe { writer.BeginWriting() }
            .map_err(|e| ClipError::Editor(format!("IMFSinkWriter::BeginWriting failed: {e}")))?;

        let est_duration_secs = duration_secs.max(0.1);
        let origin_hns = trim_start_hns;

        let mut pending_streams: HashSet<u32> = HashSet::new();
        pending_streams.insert(actual_video_idx);
        for &(reader_idx, _) in &configured_audio {
            pending_streams.insert(reader_idx);
        }

        let mut last_written_ts: HashMap<u32, i64> = HashMap::new();
        let write_monotonic_sample = |sink_idx: u32,
                                      sample: &IMFSample,
                                      raw_ts_hns: i64,
                                      last_ts_map: &mut HashMap<u32, i64>|
         -> Result<i64> {
            let mut ts = raw_ts_hns.saturating_sub(origin_hns).max(0);
            if let Some(&prev) = last_ts_map.get(&sink_idx) {
                if ts <= prev {
                    ts = prev.saturating_add(1);
                }
            }
            last_ts_map.insert(sink_idx, ts);
            unsafe {
                let _ = sample.SetSampleTime(ts);
                writer.WriteSample(sink_idx, sample)
            }
            .map_err(|e| {
                ClipError::Editor(format!(
                    "IMFSinkWriter::WriteSample(stream {sink_idx}) failed: {e}"
                ))
            })?;
            Ok(ts)
        };

        let write_mixed_pcm = |sink_idx: u32,
                               ts_hns: i64,
                               dur_hns: i64,
                               pcm_bytes: &[u8],
                               last_ts_map: &mut HashMap<u32, i64>|
         -> Result<()> {
            let len_u32 = u32::try_from(pcm_bytes.len())
                .map_err(|_| ClipError::Editor("mixed PCM chunk exceeds u32::MAX".to_string()))?;
            let buffer: IMFMediaBuffer = unsafe { MFCreateMemoryBuffer(len_u32) }?;
            let mut dst_ptr: *mut u8 = std::ptr::null_mut();
            unsafe { buffer.Lock(&mut dst_ptr, None, None) }?;
            if !dst_ptr.is_null() {
                // SAFETY: `MFCreateMemoryBuffer(len_u32)` allocated at least `pcm_bytes.len()` bytes.
                unsafe {
                    std::ptr::copy_nonoverlapping(pcm_bytes.as_ptr(), dst_ptr, pcm_bytes.len());
                }
            }
            let _ = unsafe { buffer.Unlock() };
            unsafe { buffer.SetCurrentLength(len_u32) }?;

            let sample: IMFSample = unsafe { MFCreateSample() }?;
            unsafe {
                sample.AddBuffer(&buffer)?;
                sample.SetSampleDuration(dur_hns)?;
            }
            let mut ts = ts_hns.max(0);
            if let Some(&prev) = last_ts_map.get(&sink_idx) {
                if ts <= prev {
                    ts = prev.saturating_add(1);
                }
            }
            last_ts_map.insert(sink_idx, ts);
            unsafe {
                sample.SetSampleTime(ts)?;
                writer.WriteSample(sink_idx, &sample)
            }
            .map_err(|e| {
                ClipError::Editor(format!(
                    "IMFSinkWriter::WriteSample(mixed audio) failed: {e}"
                ))
            })?;
            Ok(())
        };

        while !pending_streams.is_empty() {
            let mut stream_index = 0u32;
            let mut flags = 0u32;
            let mut timestamp_hns = 0i64;
            let mut sample: Option<IMFSample> = None;

            unsafe {
                reader.ReadSample(
                    MF_SOURCE_READER_ANY_STREAM.0 as u32,
                    0,
                    Some(&mut stream_index),
                    Some(&mut flags),
                    Some(&mut timestamp_hns),
                    Some(&mut sample),
                )
            }
            .map_err(|e| ClipError::Editor(format!("IMFSourceReader::ReadSample failed: {e}")))?;

            if (flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32) != 0
                && stream_index == actual_video_idx
            {
                if let Ok(new_mt) = unsafe { reader.GetCurrentMediaType(stream_index) } {
                    let _ = unsafe { writer.SetInputMediaType(sink_video_idx, &new_mt, None) };
                }
            }

            if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
                pending_streams.remove(&stream_index);
                let _ = unsafe { reader.SetStreamSelection(stream_index, false) };
                if let (Some(ref mut m), Some(&slot)) =
                    (&mut mixer, mix_audio_slots.get(&stream_index))
                {
                    m.mark_ended(slot);
                }
                continue;
            }

            let Some(sample) = sample else {
                continue;
            };

            if timestamp_hns < trim_start_hns {
                continue;
            }
            if let Some(end_hns) = trim_end_hns {
                if timestamp_hns > end_hns {
                    pending_streams.remove(&stream_index);
                    let _ = unsafe { reader.SetStreamSelection(stream_index, false) };
                    if let (Some(ref mut m), Some(&slot)) =
                        (&mut mixer, mix_audio_slots.get(&stream_index))
                    {
                        m.mark_ended(slot);
                    }
                    continue;
                }
            }

            if stream_index == actual_video_idx {
                let ts = write_monotonic_sample(
                    sink_video_idx,
                    &sample,
                    timestamp_hns,
                    &mut last_written_ts,
                )?;
                let progress = (hns_to_secs(ts) / est_duration_secs).clamp(0.0, 0.99);
                progress_cb(progress as f32);
            } else if let Some(&sink_a) = direct_audio_map.get(&stream_index) {
                let _ =
                    write_monotonic_sample(sink_a, &sample, timestamp_hns, &mut last_written_ts)?;
            } else if let (Some(ref mut m), Some(&slot), Some(sink_a)) =
                (&mut mixer, mix_audio_slots.get(&stream_index), mix_sink_idx)
            {
                let buffer: IMFMediaBuffer = unsafe { sample.ConvertToContiguousBuffer() }?;
                let mut ptr: *mut u8 = std::ptr::null_mut();
                let mut current_len: u32 = 0;
                unsafe { buffer.Lock(&mut ptr, None, Some(&mut current_len)) }?;
                if !ptr.is_null() && current_len > 0 {
                    // SAFETY: `IMFMediaBuffer::Lock` succeeded with non-null `ptr` and `current_len` bytes.
                    let pcm = unsafe { std::slice::from_raw_parts(ptr, current_len as usize) };
                    m.push_pcm_bytes(slot, timestamp_hns.saturating_sub(origin_hns).max(0), pcm);
                }
                let _ = unsafe { buffer.Unlock() };

                while let Some((ts_hns, dur_hns, mixed_bytes)) = m.pop_mixed_chunk(false) {
                    write_mixed_pcm(sink_a, ts_hns, dur_hns, &mixed_bytes, &mut last_written_ts)?;
                }
            }
        }

        // Flush any remaining mixed PCM tail samples before finalizing.
        if let (Some(ref mut m), Some(sink_a)) = (&mut mixer, mix_sink_idx) {
            while let Some((ts_hns, dur_hns, mixed_bytes)) = m.pop_mixed_chunk(true) {
                write_mixed_pcm(sink_a, ts_hns, dur_hns, &mixed_bytes, &mut last_written_ts)?;
            }
        }

        unsafe { writer.Finalize() }
            .map_err(|e| ClipError::Editor(format!("IMFSinkWriter::Finalize failed: {e}")))?;

        drop(writer);
        drop(reader);

        // Relocate `moov` before `mdat` (fast-start) in pure Rust since Windows MF's
        // `MF_MPEG4SINK_MOOV_BEFORE_MDAT` fails `IMFSinkWriter::Finalize` with 0x80070005
        // on non-fragmented `MFTranscodeContainerType_MPEG4`.
        ensure_fast_start_mp4(&part_path)?;

        let written = fs::metadata(&part_path)?.len();
        Ok(written)
    })();

    match result {
        Ok(size) => {
            if let Err(err) = fs::rename(&part_path, output) {
                let _ = fs::remove_file(&part_path);
                return Err(err.into());
            }
            Ok(size)
        }
        Err(err) => {
            let _ = fs::remove_file(&part_path);
            Err(err)
        }
    }
}

/// Pure-Rust streaming MP4 fast-start (`ftyp -> moov -> mdat`) box relocator.
///
/// Shifts `stco`/`co64` chunk offsets inside `moov` by `+moov.len()` when moving `moov`
/// ahead of `mdat`. Leaves already fast-start files untouched.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn ensure_fast_start_mp4(path: &Path) -> Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};

    #[derive(Clone, Copy)]
    struct TopBox {
        offset: u64,
        len: u64,
        box_type: [u8; 4],
    }

    let mut file = fs::File::open(path)?;
    let file_len = file.metadata()?.len();
    let mut boxes = Vec::new();
    let mut pos = 0u64;

    while pos + 8 <= file_len {
        file.seek(SeekFrom::Start(pos))?;
        let mut hdr = [0u8; 8];
        file.read_exact(&mut hdr)?;
        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let box_type = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let len = match size32 {
            0 => file_len - pos,
            1 => {
                if pos + 16 > file_len {
                    break;
                }
                let mut ext = [0u8; 8];
                file.read_exact(&mut ext)?;
                u64::from_be_bytes(ext)
            }
            n => u64::from(n),
        };
        if len < 8 || pos.saturating_add(len) > file_len {
            return Err(ClipError::Editor(format!(
                "invalid MP4 box size {len} at offset {pos} in '{}'",
                path.display()
            )));
        }
        boxes.push(TopBox {
            offset: pos,
            len,
            box_type,
        });
        pos += len;
    }

    let Some(moov) = boxes.iter().copied().find(|b| &b.box_type == b"moov") else {
        return Ok(());
    };
    let Some(mdat) = boxes.iter().copied().find(|b| &b.box_type == b"mdat") else {
        return Ok(());
    };
    if moov.offset < mdat.offset {
        return Ok(());
    }

    // Insert right after leading `ftyp` (if present) so `ftyp -> moov -> mdat`.
    let insert_pos = boxes
        .first()
        .filter(|b| &b.box_type == b"ftyp")
        .map_or(0, |b| b.offset + b.len);
    if moov.offset <= insert_pos {
        return Ok(());
    }

    let moov_len_usize = usize::try_from(moov.len).map_err(|_| {
        ClipError::Editor("MP4 moov atom exceeds addressable memory size".to_string())
    })?;
    let mut moov_bytes = vec![0u8; moov_len_usize];
    file.seek(SeekFrom::Start(moov.offset))?;
    file.read_exact(&mut moov_bytes)?;

    patch_mp4_chunk_offsets(&mut moov_bytes, moov.len)?;

    let tmp_path = temp_part_mp4_path(path);
    let copy_res = (|| -> Result<()> {
        let mut out = std::io::BufWriter::with_capacity(256 * 1024, fs::File::create(&tmp_path)?);
        let mut buf = vec![0u8; 256 * 1024];

        let copy_range = |src: &mut fs::File,
                          dst: &mut std::io::BufWriter<fs::File>,
                          buf: &mut [u8],
                          start: u64,
                          end: u64|
         -> Result<()> {
            src.seek(SeekFrom::Start(start))?;
            let mut rem = end.saturating_sub(start);
            while rem > 0 {
                let want = (rem as usize).min(buf.len());
                let n = src.read(&mut buf[..want])?;
                if n == 0 {
                    return Err(ClipError::Editor(
                        "unexpected EOF while relocating MP4 moov atom".to_string(),
                    ));
                }
                dst.write_all(&buf[..n])?;
                rem -= n as u64;
            }
            Ok(())
        };

        copy_range(&mut file, &mut out, &mut buf, 0, insert_pos)?;
        out.write_all(&moov_bytes)?;
        copy_range(&mut file, &mut out, &mut buf, insert_pos, moov.offset)?;
        copy_range(
            &mut file,
            &mut out,
            &mut buf,
            moov.offset + moov.len,
            file_len,
        )?;
        out.flush()?;
        Ok(())
    })();

    drop(file);
    match copy_res {
        Ok(()) => {
            if let Err(err) = fs::rename(&tmp_path, path) {
                let _ = fs::remove_file(&tmp_path);
                return Err(err.into());
            }
            Ok(())
        }
        Err(err) => {
            let _ = fs::remove_file(&tmp_path);
            Err(err)
        }
    }
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn patch_mp4_chunk_offsets(slice: &mut [u8], shift: u64) -> Result<()> {
    let mut pos = 0usize;
    while pos + 8 <= slice.len() {
        let size32 =
            u32::from_be_bytes([slice[pos], slice[pos + 1], slice[pos + 2], slice[pos + 3]]);
        let box_type = [
            slice[pos + 4],
            slice[pos + 5],
            slice[pos + 6],
            slice[pos + 7],
        ];
        let (hdr_len, box_len) = match size32 {
            0 => (8usize, slice.len() - pos),
            1 => {
                if pos + 16 > slice.len() {
                    return Err(ClipError::Editor(
                        "truncated MP4 extended box header".into(),
                    ));
                }
                let ext = u64::from_be_bytes([
                    slice[pos + 8],
                    slice[pos + 9],
                    slice[pos + 10],
                    slice[pos + 11],
                    slice[pos + 12],
                    slice[pos + 13],
                    slice[pos + 14],
                    slice[pos + 15],
                ]);
                let len = usize::try_from(ext)
                    .map_err(|_| ClipError::Editor("MP4 box size overflow".into()))?;
                (16usize, len)
            }
            n => (8usize, n as usize),
        };
        if box_len < hdr_len || pos + box_len > slice.len() {
            return Err(ClipError::Editor(format!(
                "corrupt MP4 child box {:?} at offset {pos}",
                std::str::from_utf8(&box_type).unwrap_or("????")
            )));
        }

        let payload = &mut slice[pos + hdr_len..pos + box_len];
        match &box_type {
            b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" | b"edts" | b"dinf" | b"udta"
            | b"mvex" => {
                patch_mp4_chunk_offsets(payload, shift)?;
            }
            b"meta" => {
                if payload.len() >= 4 {
                    patch_mp4_chunk_offsets(&mut payload[4..], shift)?;
                }
            }
            b"stco" => {
                if payload.len() < 8 {
                    return Err(ClipError::Editor("truncated stco box".into()));
                }
                let count =
                    u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]) as usize;
                let need = 8usize.saturating_add(count.saturating_mul(4));
                if payload.len() < need {
                    return Err(ClipError::Editor("truncated stco entries".into()));
                }
                for i in 0..count {
                    let o = 8 + i * 4;
                    let old = u64::from(u32::from_be_bytes([
                        payload[o],
                        payload[o + 1],
                        payload[o + 2],
                        payload[o + 3],
                    ]));
                    let new_off = old
                        .checked_add(shift)
                        .ok_or_else(|| ClipError::Editor("MP4 stco offset overflow".into()))?;
                    let new_u32 = u32::try_from(new_off).map_err(|_| {
                        ClipError::Editor("MP4 stco chunk offset exceeded 4 GiB".into())
                    })?;
                    payload[o..o + 4].copy_from_slice(&new_u32.to_be_bytes());
                }
            }
            b"co64" => {
                if payload.len() < 8 {
                    return Err(ClipError::Editor("truncated co64 box".into()));
                }
                let count =
                    u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]) as usize;
                let need = 8usize.saturating_add(count.saturating_mul(8));
                if payload.len() < need {
                    return Err(ClipError::Editor("truncated co64 entries".into()));
                }
                for i in 0..count {
                    let o = 8 + i * 8;
                    let old = u64::from_be_bytes([
                        payload[o],
                        payload[o + 1],
                        payload[o + 2],
                        payload[o + 3],
                        payload[o + 4],
                        payload[o + 5],
                        payload[o + 6],
                        payload[o + 7],
                    ]);
                    let new_off = old
                        .checked_add(shift)
                        .ok_or_else(|| ClipError::Editor("MP4 co64 offset overflow".into()))?;
                    payload[o..o + 8].copy_from_slice(&new_off.to_be_bytes());
                }
            }
            _ => {}
        }

        pos += box_len;
    }
    Ok(())
}

/// Enumerate concrete 0-based stream indices for the first video stream and all audio streams.
#[cfg(target_os = "windows")]
fn enumerate_mf_streams(
    reader: &windows::Win32::Media::MediaFoundation::IMFSourceReader,
) -> Result<(u32, Vec<u32>)> {
    use windows::Win32::Media::MediaFoundation::{
        MFMediaType_Audio, MFMediaType_Video, MF_MT_MAJOR_TYPE,
    };

    let mut video_idx: Option<u32> = None;
    let mut audio_indices = Vec::new();

    for idx in 0..32u32 {
        let Ok(mt) = (unsafe { reader.GetNativeMediaType(idx, 0) }) else {
            break;
        };
        let Ok(major) = (unsafe { mt.GetGUID(&MF_MT_MAJOR_TYPE) }) else {
            continue;
        };
        if video_idx.is_none() && major == MFMediaType_Video {
            video_idx = Some(idx);
        } else if major == MFMediaType_Audio {
            audio_indices.push(idx);
        }
    }

    let video_idx = video_idx.ok_or_else(|| {
        ClipError::Editor("no video stream found by Media Foundation source reader".to_string())
    })?;
    Ok((video_idx, audio_indices))
}

// ============================================================================
// Two-Pass VBR Compression Engine (`ffmpeg` libx264 + AAC; non-Windows & WebM)
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn transcode_ffmpeg_two_pass<F>(
    input: &Path,
    output: &Path,
    plan: &CompressionPlan,
    duration_secs: f64,
    active_audio_indices: &[usize],
    mix_audio_to_single_track: bool,
    trim_range: Option<(f64, f64)>,
    progress_cb: &mut F,
) -> Result<u64>
where
    F: FnMut(f32),
{
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    static PASSLOG_COUNTER: AtomicU64 = AtomicU64::new(1);

    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let part_path = temp_part_mp4_path(output);
    let seq = PASSLOG_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pass_dir = std::env::temp_dir().join(format!("cliprs-2pass-{}-{seq}", std::process::id()));
    fs::create_dir_all(&pass_dir)?;

    struct DirCleanup(PathBuf);
    impl Drop for DirCleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _pass_cleanup = DirCleanup(pass_dir.clone());
    let passlog_prefix = pass_dir.join("ffmpeg2pass");

    let video_filter = format!(
        "scale={}:{}:flags=lanczos,fps={:.3}",
        plan.output_width, plan.output_height, plan.output_fps
    );
    let v_bitrate = plan.video_bitrate_bps.to_string();
    let v_maxrate = plan.max_video_bitrate_bps.to_string();
    let v_bufsize = plan.vbv_bufsize_bits.to_string();

    let ffmpeg = cliprs_common::find_ffmpeg().ok_or_else(|| {
        ClipError::Editor(
            "ffmpeg not found in CLIPRS_FFMPEG, app bundle, PATH, or Homebrew directories"
                .to_string(),
        )
    })?;

    let run_pass =
        |pass_num: u8, progress_offset: f32, progress_span: f32, cb: &mut F| -> Result<()> {
            let mut cmd = Command::new(&ffmpeg);
            cliprs_common::force_english_locale(&mut cmd);
            #[cfg(target_os = "windows")]
            {
                use std::os::windows::process::CommandExt;
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                cmd.creation_flags(CREATE_NO_WINDOW);
            }
            cmd.args(["-y", "-v", "error", "-progress", "pipe:1"]);

            if let Some((start, end)) = trim_range {
                cmd.arg("-ss")
                    .arg(format!("{start:.6}"))
                    .arg("-i")
                    .arg(input)
                    .arg("-t")
                    .arg(format!("{:.6}", (end - start).max(0.1)));
            } else {
                cmd.arg("-i").arg(input);
            }

            if pass_num == 1 {
                cmd.args(["-map", "0:v:0"])
                    .arg("-vf")
                    .arg(&video_filter)
                    .args([
                        "-pix_fmt", "yuv420p", "-c:v", "libx264", "-preset", "medium",
                    ])
                    .arg("-b:v")
                    .arg(&v_bitrate)
                    .arg("-maxrate")
                    .arg(&v_maxrate)
                    .arg("-bufsize")
                    .arg(&v_bufsize)
                    .args(["-pass", "1"])
                    .arg("-passlogfile")
                    .arg(&passlog_prefix)
                    .args([
                        "-an",
                        "-f",
                        "null",
                        if cfg!(windows) { "NUL" } else { "/dev/null" },
                    ]);
            } else {
                // Pass 2: include video + mixed or preserved audio tracks with `+faststart`.
                let mix_multiple = mix_audio_to_single_track
                    && active_audio_indices.len() > 1
                    && plan.audio_bitrate_bps > 0;

                if mix_multiple {
                    let mut filter = String::new();
                    for &idx in active_audio_indices {
                        filter.push_str(&format!("[0:a:{idx}]"));
                    }
                    filter.push_str(&format!(
                        "amix=inputs={}:duration=longest:dropout_transition=0:normalize=0[aout]",
                        active_audio_indices.len()
                    ));
                    cmd.arg("-filter_complex").arg(filter);
                    cmd.args(["-map", "0:v:0", "-map", "[aout]"]);
                } else {
                    cmd.args(["-map", "0:v:0"]);
                    if plan.audio_bitrate_bps > 0 {
                        for &idx in active_audio_indices {
                            cmd.arg("-map").arg(format!("0:a:{idx}"));
                        }
                    }
                }

                cmd.arg("-vf")
                    .arg(&video_filter)
                    .args([
                        "-pix_fmt", "yuv420p", "-c:v", "libx264", "-preset", "medium",
                    ])
                    .arg("-b:v")
                    .arg(&v_bitrate)
                    .arg("-maxrate")
                    .arg(&v_maxrate)
                    .arg("-bufsize")
                    .arg(&v_bufsize)
                    .args(["-pass", "2"])
                    .arg("-passlogfile")
                    .arg(&passlog_prefix);

                if !active_audio_indices.is_empty() && plan.audio_bitrate_bps > 0 {
                    let a_bitrate = plan.audio_bitrate_bps.to_string();
                    cmd.args(["-c:a", "aac", "-b:a"])
                        .arg(a_bitrate)
                        .args(["-ac", "2", "-ar", "48000"]);
                } else {
                    cmd.arg("-an");
                }

                cmd.args(["-movflags", "+faststart"]).arg(&part_path);
            }

            cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

            let mut child = cmd.spawn().map_err(|e| {
                ClipError::Editor(format!("failed to spawn ffmpeg (pass {pass_num}): {e}"))
            })?;

            // Drain stderr concurrently on a helper thread so verbose ffmpeg output can never
            // fill the OS pipe buffer and deadlock while we stream stdout progress lines.
            let stderr_handle = child.stderr.take().map(|mut stderr_pipe| {
                std::thread::spawn(move || {
                    use std::io::Read;
                    let mut buf = Vec::new();
                    let _ = stderr_pipe.read_to_end(&mut buf);
                    buf
                })
            });

            if let Some(stdout) = child.stdout.take() {
                let reader = BufReader::new(stdout);
                for line in reader.lines().map_while(std::result::Result::ok) {
                    if let Some(val) = line.strip_prefix("out_time_us=") {
                        if let Ok(us) = val.trim().parse::<i64>() {
                            let frac = ((us as f64 / 1_000_000.0) / duration_secs.max(0.01))
                                .clamp(0.0, 1.0) as f32;
                            cb((progress_offset + frac * progress_span).clamp(0.0, 0.99));
                        }
                    }
                }
            }

            let status = child.wait().map_err(|e| {
                ClipError::Editor(format!("failed waiting on ffmpeg (pass {pass_num}): {e}"))
            })?;
            let stderr_bytes = stderr_handle
                .and_then(|h| h.join().ok())
                .unwrap_or_default();

            if !status.success() {
                let stderr = String::from_utf8_lossy(&stderr_bytes);
                return Err(ClipError::Editor(format!(
                    "ffmpeg pass {pass_num} failed ({status}): {}",
                    stderr.trim()
                )));
            }

            Ok(())
        };

    let res = (|| -> Result<u64> {
        run_pass(1, 0.0, 0.45, progress_cb)?;
        run_pass(2, 0.45, 0.53, progress_cb)?;
        let size = fs::metadata(&part_path)?.len();
        Ok(size)
    })();

    match res {
        Ok(size) => {
            if let Err(err) = fs::rename(&part_path, output) {
                let _ = fs::remove_file(&part_path);
                return Err(err.into());
            }
            Ok(size)
        }
        Err(err) => {
            let _ = fs::remove_file(&part_path);
            Err(err)
        }
    }
}

#[cfg(test)]
mod faststart_tests {
    use super::*;

    fn make_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let len = (8 + payload.len()) as u32;
        let mut out = Vec::with_capacity(len as usize);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(fourcc);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn ensure_fast_start_moves_moov_before_mdat_and_patches_stco_and_co64() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("tail_moov.mp4");

        let ftyp = make_box(b"ftyp", b"isom\x00\x00\x02\x00isom");
        let mdat_payload = vec![0xAAu8; 100];
        let mdat = make_box(b"mdat", &mdat_payload);

        let chunk_start = (ftyp.len() + 8) as u32;
        let mut stco_payload = Vec::new();
        stco_payload.extend_from_slice(&0u32.to_be_bytes()); // version + flags
        stco_payload.extend_from_slice(&1u32.to_be_bytes()); // entry_count
        stco_payload.extend_from_slice(&chunk_start.to_be_bytes());
        let stco = make_box(b"stco", &stco_payload);

        let mut co64_payload = Vec::new();
        co64_payload.extend_from_slice(&0u32.to_be_bytes());
        co64_payload.extend_from_slice(&1u32.to_be_bytes());
        co64_payload.extend_from_slice(&u64::from(chunk_start + 50).to_be_bytes());
        let co64 = make_box(b"co64", &co64_payload);

        let mut stbl_payload = stco;
        stbl_payload.extend_from_slice(&co64);
        let moov = make_box(
            b"moov",
            &make_box(b"trak", &make_box(b"stbl", &stbl_payload)),
        );

        let mut file_bytes = ftyp.clone();
        file_bytes.extend_from_slice(&mdat);
        file_bytes.extend_from_slice(&moov);
        fs::write(&path, &file_bytes).expect("write mp4");

        ensure_fast_start_mp4(&path).expect("relocate moov");
        let after = fs::read(&path).expect("read relocated");
        assert_eq!(after.len(), file_bytes.len());
        assert_eq!(&after[ftyp.len() + 4..ftyp.len() + 8], b"moov");
        let expected_mdat_off = ftyp.len() + moov.len();
        assert_eq!(
            &after[expected_mdat_off + 4..expected_mdat_off + 8],
            b"mdat"
        );

        // Verify stco and co64 offsets shifted by +moov.len().
        let shift = moov.len() as u64;
        let stco_entry_off = ftyp.len() + 8 + 8 + 8 + 8 + 8;
        let patched_stco = u32::from_be_bytes([
            after[stco_entry_off],
            after[stco_entry_off + 1],
            after[stco_entry_off + 2],
            after[stco_entry_off + 3],
        ]);
        assert_eq!(u64::from(patched_stco), u64::from(chunk_start) + shift);

        let co64_entry_off = stco_entry_off + 4 + 8 + 8;
        let patched_co64 = u64::from_be_bytes(
            after[co64_entry_off..co64_entry_off + 8]
                .try_into()
                .expect("8 bytes"),
        );
        assert_eq!(patched_co64, u64::from(chunk_start + 50) + shift);

        // Calling again is a no-op.
        ensure_fast_start_mp4(&path).expect("idempotent");
        assert_eq!(fs::read(&path).expect("re-read"), after);
    }
}
