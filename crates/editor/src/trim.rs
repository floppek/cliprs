//! Fast lossless keyframe-aligned MP4 clip trimmer and optional precise-boundary trimmer.
//!
//! [`trim_clip_lossless`] uses the pure-Rust ISO BMFF demuxer ([`crate::demux`]) and
//! fast-start MP4 muxer ([`cliprs_buffer::write_mp4_to_file`]) with zero external FFmpeg
//! dependencies and zero re-encoding, typically completing in < 50 ms while preserving
//! exact video quality and selectable independent audio tracks.

use std::collections::HashSet;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use bytes::Bytes;
use cliprs_buffer::{write_mp4_to_file, AudioTrackSnapshot, ClipSnapshot};
use cliprs_common::{ClipError, EncodedAudioPacket, EncodedVideoPacket, Result, VideoCodec};
use serde::{Deserialize, Serialize};

use crate::demux::{parse_mp4, DemuxedAudioTrack, DemuxedMp4};

/// Tolerance (1 ms) when matching a user-supplied start timestamp against an exact keyframe PTS.
const KEYFRAME_MATCH_TOLERANCE_US: i64 = 1_000;

/// Configuration for trimming a saved `.mp4` clip.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrimOptions {
    /// Trim start position in seconds from the beginning of the clip (`>= 0.0`).
    pub start_secs: f64,
    /// Trim end position in seconds (`> start_secs`).
    pub end_secs: f64,
    /// Optional subset of 1-based audio track IDs to retain (`None` keeps all audio tracks;
    /// `Some(vec![])` produces a video-only muted output).
    pub enabled_audio_tracks: Option<Vec<u8>>,
    /// When `true` (default), snaps start to the IDR keyframe at or immediately before
    /// `start_secs` and performs an instant zero-reencode lossless remux.
    /// When `false`, [`trim_clip`] uses [`trim_clip_precise`] for frame-accurate boundaries.
    pub align_to_keyframe: bool,
}

impl TrimOptions {
    /// Convenience constructor for a lossless keyframe-aligned trim keeping all audio tracks.
    pub fn lossless(start_secs: f64, end_secs: f64) -> Self {
        Self {
            start_secs,
            end_secs,
            enabled_audio_tracks: None,
            align_to_keyframe: true,
        }
    }

    /// Validate trim range arguments.
    pub fn validate(&self) -> Result<()> {
        if !self.start_secs.is_finite() || self.start_secs < 0.0 {
            return Err(ClipError::InvalidArgument(format!(
                "trim start_secs must be finite and >= 0.0, got {}",
                self.start_secs
            )));
        }
        if !self.end_secs.is_finite() || self.end_secs <= self.start_secs {
            return Err(ClipError::InvalidArgument(format!(
                "trim end_secs ({}) must be finite and greater than start_secs ({})",
                self.end_secs, self.start_secs
            )));
        }
        Ok(())
    }
}

/// Summary report returned after trimming a clip.
#[derive(Debug, Clone)]
pub struct TrimReport {
    pub input_path: PathBuf,
    pub output_path: PathBuf,
    pub requested_start_secs: f64,
    pub requested_end_secs: f64,
    pub actual_start_secs: f64,
    pub actual_end_secs: f64,
    pub output_duration_secs: f64,
    pub output_size_bytes: u64,
    pub video_samples: usize,
    pub video_keyframes: usize,
    pub audio_tracks: usize,
    pub audio_samples: usize,
    pub lossless: bool,
    pub fast_start: bool,
    pub elapsed: Duration,
}

/// Trim a clip according to `options`, dispatching to [`trim_clip_lossless`] when
/// `options.align_to_keyframe` is `true` or [`trim_clip_precise`] when `false`.
pub fn trim_clip(input: &Path, output: &Path, options: &TrimOptions) -> Result<TrimReport> {
    if options.align_to_keyframe {
        trim_clip_lossless(input, output, options)
    } else {
        trim_clip_precise(input, output, options)
    }
}

/// Perform an instant, pure-Rust lossless keyframe-aligned trim from `input` to `output`.
///
/// Locates the exact IDR keyframe at or immediately before `options.start_secs`, copies
/// all video samples in `[actual_start_pts, end_pts)` and all enabled audio track samples
/// in the same presentation window, and atomically writes a fast-start (`ftyp -> moov -> mdat`)
/// multi-track `.mp4` via [`cliprs_buffer::write_mp4_to_file`].
pub fn trim_clip_lossless(
    input: &Path,
    output: &Path,
    options: &TrimOptions,
) -> Result<TrimReport> {
    options.validate()?;
    let started = Instant::now();

    if crate::webm_probe::is_webm_path(input) {
        return trim_webm_ffmpeg(input, output, options, true, started);
    }

    let demuxed = parse_mp4(input)?;
    let video = &demuxed.video;

    if video.samples.is_empty() {
        return Err(ClipError::Editor(format!(
            "cannot trim '{}': video track has zero samples",
            input.display()
        )));
    }

    let requested_start_us = (options.start_secs * 1_000_000.0).round() as i64;
    let requested_end_us = (options.end_secs * 1_000_000.0).round() as i64;

    if options.start_secs >= demuxed.duration_secs {
        return Err(ClipError::InvalidArgument(format!(
            "trim start_secs ({:.3}s) is at or past clip duration ({:.3}s)",
            options.start_secs, demuxed.duration_secs
        )));
    }

    // 1. Locate exact IDR keyframe at or immediately before `requested_start_us`.
    let start_sample_idx = select_start_keyframe_index(&demuxed, requested_start_us);
    let actual_start_pts_us = video.samples[start_sample_idx].pts_us;

    if requested_end_us <= actual_start_pts_us {
        return Err(ClipError::InvalidArgument(format!(
            "trim end ({:.3}s) is at or before aligned keyframe start ({:.3}s)",
            options.end_secs,
            actual_start_pts_us as f64 / 1_000_000.0
        )));
    }

    // 2. Select video sample range in decode order up to the last sample whose PTS < requested_end_us.
    //    Keeping every sample between `start_sample_idx` and `last_included_idx` preserves B-frame
    //    reference dependencies without breaking decode order.
    let mut last_included_idx = start_sample_idx;
    for (idx, sample) in video.samples.iter().enumerate().skip(start_sample_idx) {
        if sample.pts_us < requested_end_us {
            last_included_idx = idx;
        }
    }

    let video_slice = &video.samples[start_sample_idx..=last_included_idx];
    let mut actual_end_pts_us = actual_start_pts_us;
    for sample in video_slice {
        let sample_end = sample.pts_us.saturating_add(sample.duration_us as i64);
        if sample_end > actual_end_pts_us {
            actual_end_pts_us = sample_end;
        }
    }

    // 3. Read sliced video and enabled audio payloads sequentially from `input`, then close `input`
    //    before writing `output` so even in-place trims remain completely atomic and Windows-safe.
    let mut reader = BufReader::with_capacity(
        256 * 1024,
        File::open(input).map_err(|e| {
            ClipError::Editor(format!("failed to reopen MP4 '{}': {e}", input.display()))
        })?,
    );

    let origin_pts_us = actual_start_pts_us;
    let normalized_codec_cfg =
        normalize_video_codec_config(video.codec, &video.codec_config, video.nal_length_size);

    let mut video_packets = Vec::with_capacity(video_slice.len());
    for sample in video_slice {
        let raw_bytes = demuxed.read_sample_bytes(&mut reader, sample)?;
        let annex_b = convert_length_prefixed_to_annex_b(&raw_bytes, video.nal_length_size)?;
        video_packets.push(EncodedVideoPacket {
            pts_us: sample.pts_us.saturating_sub(origin_pts_us),
            dts_us: sample.dts_us.saturating_sub(origin_pts_us),
            duration_us: sample.duration_us.max(1),
            is_keyframe: sample.is_keyframe,
            codec: video.codec,
            width: video.width,
            height: video.height,
            data: Bytes::from(annex_b),
            codec_config: None,
        });
    }

    let enabled_set: Option<HashSet<u8>> = options
        .enabled_audio_tracks
        .as_ref()
        .map(|ids| ids.iter().copied().collect());

    let mut audio_tracks = Vec::new();
    for track in &demuxed.audio_tracks {
        if let Some(ref allowed) = enabled_set {
            if !allowed.contains(&track.track_id) {
                continue;
            }
        }
        if let Some(snap) = slice_audio_track(
            &demuxed,
            track,
            &mut reader,
            actual_start_pts_us,
            actual_end_pts_us,
            origin_pts_us,
        )? {
            audio_tracks.push(snap);
        }
    }

    drop(reader);

    let duration_us =
        u64::try_from(actual_end_pts_us.saturating_sub(actual_start_pts_us).max(1)).unwrap_or(1);

    let snapshot = ClipSnapshot {
        origin_pts_us,
        start_pts_us: actual_start_pts_us,
        duration_us,
        video_codec: video.codec,
        width: video.width,
        height: video.height,
        video_codec_config: Some(Bytes::from(normalized_codec_cfg)),
        video_packets,
        audio_tracks,
        game_tag: None,
    };

    let mux_stats = write_mp4_to_file(&snapshot, output)?;
    let elapsed = started.elapsed();

    tracing::info!(
        input = %input.display(),
        output = %output.display(),
        actual_start_secs = actual_start_pts_us as f64 / 1_000_000.0,
        actual_end_secs = actual_end_pts_us as f64 / 1_000_000.0,
        audio_tracks = mux_stats.audio_tracks,
        elapsed_ms = elapsed.as_millis() as u64,
        "lossless keyframe-aligned trim completed"
    );

    Ok(TrimReport {
        input_path: input.to_path_buf(),
        output_path: output.to_path_buf(),
        requested_start_secs: options.start_secs,
        requested_end_secs: options.end_secs,
        actual_start_secs: actual_start_pts_us as f64 / 1_000_000.0,
        actual_end_secs: actual_end_pts_us as f64 / 1_000_000.0,
        output_duration_secs: mux_stats.duration_us as f64 / 1_000_000.0,
        output_size_bytes: mux_stats.bytes_written,
        video_samples: mux_stats.video_samples,
        video_keyframes: mux_stats.video_keyframes,
        audio_tracks: mux_stats.audio_tracks,
        audio_samples: mux_stats.audio_samples,
        lossless: true,
        fast_start: mux_stats.fast_start,
        elapsed,
    })
}

/// Perform a frame-accurate trim for arbitrary non-keyframe start/end boundaries.
///
/// If the requested `start_secs` already falls on an IDR keyframe boundary (within 1 ms),
/// this automatically takes the instant lossless path with zero quality loss. Otherwise,
/// it performs a high-quality platform-native re-encode (Windows Media Foundation hardware
/// transcode on Windows; `ffmpeg` `libx264` CRF 18 on macOS/Linux) with fast-start atomic output.
pub fn trim_clip_precise(input: &Path, output: &Path, options: &TrimOptions) -> Result<TrimReport> {
    options.validate()?;
    let started = Instant::now();

    if crate::webm_probe::is_webm_path(input) {
        return trim_webm_ffmpeg(input, output, options, false, started);
    }

    let demuxed = parse_mp4(input)?;
    if options.start_secs >= demuxed.duration_secs {
        return Err(ClipError::InvalidArgument(format!(
            "trim start_secs ({:.3}s) is at or past clip duration ({:.3}s)",
            options.start_secs, demuxed.duration_secs
        )));
    }
    let requested_start_us = (options.start_secs * 1_000_000.0).round() as i64;

    // Fast path: if `start_secs` is already right on a keyframe, lossless trim is frame-accurate!
    let start_kf_idx = select_start_keyframe_index(&demuxed, requested_start_us);
    let kf_pts_us = demuxed.video.samples[start_kf_idx].pts_us;
    if (kf_pts_us - requested_start_us).abs() <= KEYFRAME_MATCH_TOLERANCE_US {
        return trim_clip_lossless(input, output, options);
    }

    check_trim_space(output, demuxed.file_size, demuxed.duration_secs, options)?;
    trim_precise_reencode(input, output, &demuxed, options, started)
}

fn select_start_keyframe_index(demuxed: &DemuxedMp4, requested_start_us: i64) -> usize {
    let target = requested_start_us.saturating_add(KEYFRAME_MATCH_TOLERANCE_US);
    let mut best_idx: Option<usize> = None;
    for &kf_idx in &demuxed.video.keyframe_indices {
        if let Some(sample) = demuxed.video.samples.get(kf_idx) {
            if sample.pts_us <= target {
                best_idx = Some(kf_idx);
            } else {
                break;
            }
        }
    }
    best_idx
        .or_else(|| demuxed.video.keyframe_indices.first().copied())
        .unwrap_or(0)
}

fn slice_audio_track<R: std::io::Read + std::io::Seek>(
    demuxed: &DemuxedMp4,
    track: &DemuxedAudioTrack,
    reader: &mut R,
    start_pts_us: i64,
    end_pts_us: i64,
    origin_pts_us: i64,
) -> Result<Option<AudioTrackSnapshot>> {
    let mut packets = Vec::new();
    let asc_bytes = track.codec_config.clone().map(Bytes::from);

    for sample in &track.samples {
        if sample.pts_us < start_pts_us || sample.pts_us >= end_pts_us {
            continue;
        }
        let raw = demuxed.read_sample_bytes(reader, sample)?;
        if raw.is_empty() {
            continue;
        }
        packets.push(EncodedAudioPacket {
            track_id: track.track_id,
            kind: track.kind,
            pts_us: sample.pts_us.saturating_sub(origin_pts_us),
            duration_us: sample.duration_us.max(1),
            sample_rate: track.sample_rate,
            channels: track.channels,
            codec: track.codec,
            data: Bytes::from(raw),
            audio_specific_config: None,
        });
    }

    if packets.is_empty() {
        return Ok(None);
    }

    Ok(Some(AudioTrackSnapshot {
        track_id: track.track_id,
        kind: track.kind,
        codec: track.codec,
        sample_rate: track.sample_rate,
        channels: track.channels,
        audio_specific_config: asc_bytes,
        packets,
    }))
}

/// Convert a length-prefixed AVCC/HVCC video sample into 4-byte Annex-B (`00 00 00 01`) framing.
///
/// Converting explicitly to Annex-B before passing into [`cliprs_buffer::write_mp4_to_file`]
/// prevents any ambiguity when a NAL length prefix happens to begin with `00 00 01` (lengths
/// 256..=511) and transparently upgrades 1/2/3-byte length prefixes to 4-byte ISO BMFF framing.
pub(crate) fn convert_length_prefixed_to_annex_b(
    raw: &[u8],
    nal_length_size: u8,
) -> Result<Vec<u8>> {
    let len_width = usize::from(nal_length_size);
    if !matches!(len_width, 1..=4) {
        return Err(ClipError::Editor(format!(
            "unsupported NAL length prefix size {nal_length_size}"
        )));
    }
    if raw.is_empty() {
        return Err(ClipError::Editor("empty video sample payload".to_string()));
    }

    let mut out = Vec::with_capacity(raw.len() + 16);
    let mut pos = 0usize;
    let mut nal_count = 0usize;

    while pos < raw.len() {
        if pos + len_width > raw.len() {
            if nal_count > 0 && raw[pos..].iter().all(|&b| b == 0) {
                break;
            }
            return Err(ClipError::Editor(format!(
                "truncated NAL length prefix at offset {pos} in {}-byte sample",
                raw.len()
            )));
        }

        let mut nal_len = 0usize;
        for b in &raw[pos..pos + len_width] {
            nal_len = (nal_len << 8) | usize::from(*b);
        }
        pos += len_width;

        if nal_len == 0 {
            continue;
        }
        let end = pos
            .checked_add(nal_len)
            .ok_or_else(|| ClipError::Editor("NAL length arithmetic overflow".to_string()))?;
        if end > raw.len() {
            return Err(ClipError::Editor(format!(
                "NAL length {nal_len} at offset {pos} exceeds sample length {}",
                raw.len()
            )));
        }

        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&raw[pos..end]);
        pos = end;
        nal_count += 1;
    }

    if nal_count == 0 {
        return Err(ClipError::Editor(
            "video sample contained zero NAL units".to_string(),
        ));
    }
    Ok(out)
}

/// Ensure the preserved `avcC`/`hvcC` record declares 4-byte NAL lengths (`lengthSizeMinusOne = 3`)
/// and valid ISO/IEC 14496-15 reserved bits so [`cliprs_buffer::write_mp4_to_file`] preserves it verbatim.
fn normalize_video_codec_config(
    codec: VideoCodec,
    raw_config: &[u8],
    _nal_length_size: u8,
) -> Vec<u8> {
    let mut cfg = raw_config.to_vec();
    match codec {
        VideoCodec::H264 if cfg.len() >= 7 => {
            cfg[4] = 0xFF; // reserved(6)=111111 | lengthSizeMinusOne=3 (4-byte NAL lengths)
            cfg[5] |= 0xE0; // reserved(3)=111
        }
        VideoCodec::Hevc if cfg.len() >= 23 => {
            cfg[13] |= 0xF0; // reserved(4)=1111
            cfg[21] = (cfg[21] & 0xFC) | 0x03; // lengthSizeMinusOne=3 (4-byte NAL lengths)
        }
        _ => {}
    }
    cfg
}

#[cfg(target_os = "windows")]
fn trim_precise_reencode(
    input: &Path,
    output: &Path,
    demuxed: &DemuxedMp4,
    options: &TrimOptions,
    started: Instant,
) -> Result<TrimReport> {
    let trim_duration = (options.end_secs - options.start_secs).max(0.1);
    let source_bitrate_bps = if demuxed.duration_secs > 0.0 {
        (((demuxed.file_size as f64) * 8.0) / demuxed.duration_secs)
            .round()
            .clamp(2_000_000.0, 25_000_000.0) as u64
    } else {
        10_000_000
    };

    let active_audio_indices: Vec<usize> = demuxed
        .audio_tracks
        .iter()
        .enumerate()
        .filter(|(_, track)| match &options.enabled_audio_tracks {
            Some(allowed) => allowed.contains(&track.track_id),
            None => true,
        })
        .map(|(idx, _)| idx)
        .collect();
    let has_audio = !active_audio_indices.is_empty();

    let plan = crate::compress::CompressionPlan {
        target_bytes: u64::MAX,
        container_overhead_bytes: 0,
        video_bitrate_bps: source_bitrate_bps,
        max_video_bitrate_bps: source_bitrate_bps.saturating_mul(5) / 4,
        vbv_bufsize_bits: source_bitrate_bps.saturating_mul(2),
        audio_bitrate_bps: if has_audio { 192_000 } else { 0 },
        output_width: demuxed.video.width & !1,
        output_height: demuxed.video.height & !1,
        output_fps: demuxed.video.fps.clamp(1.0, 240.0) as f32,
        two_pass: false,
        estimated_total_bytes: ((source_bitrate_bps as f64) * trim_duration / 8.0) as u64,
        output_audio_tracks: active_audio_indices.len() as u32,
    };

    crate::compress::transcode_windows_mf(
        input,
        output,
        &plan,
        trim_duration,
        &active_audio_indices,
        false,
        Some((options.start_secs, options.end_secs)),
        &mut |_| {},
    )?;

    let out_demux = parse_mp4(output)?;
    let audio_samples: usize = out_demux.audio_tracks.iter().map(|t| t.samples.len()).sum();

    Ok(TrimReport {
        input_path: input.to_path_buf(),
        output_path: output.to_path_buf(),
        requested_start_secs: options.start_secs,
        requested_end_secs: options.end_secs,
        actual_start_secs: options.start_secs,
        actual_end_secs: options.start_secs + out_demux.duration_secs,
        output_duration_secs: out_demux.duration_secs,
        output_size_bytes: out_demux.file_size,
        video_samples: out_demux.video.samples.len(),
        video_keyframes: out_demux.video.keyframe_indices.len(),
        audio_tracks: out_demux.audio_tracks.len(),
        audio_samples,
        lossless: false,
        fast_start: out_demux.fast_start,
        elapsed: started.elapsed(),
    })
}

#[cfg(not(target_os = "windows"))]
fn trim_precise_reencode(
    input: &Path,
    output: &Path,
    demuxed: &DemuxedMp4,
    options: &TrimOptions,
    started: Instant,
) -> Result<TrimReport> {
    use std::fs;
    use std::process::Command;

    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let ffmpeg = cliprs_common::find_ffmpeg().ok_or_else(|| {
        ClipError::Editor(
            "ffmpeg not found for precise trim (install ffmpeg or use align_to_keyframe=true)"
                .to_string(),
        )
    })?;

    let part_path = temp_part_mp4_path(output);
    let duration_secs = options.end_secs - options.start_secs;

    let mut cmd = Command::new(&ffmpeg);
    cliprs_common::force_english_locale(&mut cmd);
    cmd.args(["-y", "-v", "error"])
        .arg("-ss")
        .arg(format!("{:.6}", options.start_secs))
        .arg("-i")
        .arg(input)
        .arg("-t")
        .arg(format!("{:.6}", duration_secs))
        .args(["-map", "0:v:0"]);

    let enabled_set: Option<HashSet<u8>> = options
        .enabled_audio_tracks
        .as_ref()
        .map(|ids| ids.iter().copied().collect());

    let mut mapped_audio = 0usize;
    for (idx, track) in demuxed.audio_tracks.iter().enumerate() {
        let keep = match &enabled_set {
            Some(allowed) => allowed.contains(&track.track_id),
            None => true,
        };
        if keep {
            cmd.arg("-map").arg(format!("0:a:{idx}"));
            cmd.arg(format!("-metadata:s:a:{mapped_audio}"))
                .arg(format!("handler_name={}", track.label));
            mapped_audio += 1;
        }
    }

    cmd.args([
        "-c:v", "libx264", "-preset", "veryfast", "-crf", "18", "-pix_fmt", "yuv420p",
    ]);

    if mapped_audio > 0 {
        cmd.args(["-c:a", "aac", "-b:a", "192k"]);
    } else {
        cmd.arg("-an");
    }

    cmd.args(["-movflags", "+faststart"]).arg(&part_path);

    let out = cmd.output().map_err(|e| {
        let _ = fs::remove_file(&part_path);
        ClipError::Editor(format!(
            "failed to spawn ffmpeg for precise trim (install ffmpeg or use align_to_keyframe=true): {e}"
        ))
    })?;

    if !out.status.success() {
        let _ = fs::remove_file(&part_path);
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(ClipError::Editor(format!(
            "ffmpeg precise trim failed ({}): {}",
            out.status,
            stderr.trim()
        )));
    }

    if let Err(err) = fs::rename(&part_path, output) {
        let _ = fs::remove_file(&part_path);
        return Err(err.into());
    }

    let out_demux = parse_mp4(output)?;
    let audio_samples: usize = out_demux.audio_tracks.iter().map(|t| t.samples.len()).sum();

    Ok(TrimReport {
        input_path: input.to_path_buf(),
        output_path: output.to_path_buf(),
        requested_start_secs: options.start_secs,
        requested_end_secs: options.end_secs,
        actual_start_secs: options.start_secs,
        actual_end_secs: options.start_secs + out_demux.duration_secs,
        output_duration_secs: out_demux.duration_secs,
        output_size_bytes: out_demux.file_size,
        video_samples: out_demux.video.samples.len(),
        video_keyframes: out_demux.video.keyframe_indices.len(),
        audio_tracks: out_demux.audio_tracks.len(),
        audio_samples,
        lossless: false,
        fast_start: out_demux.fast_start,
        elapsed: started.elapsed(),
    })
}

fn check_trim_space(output: &Path, size: u64, duration: f64, options: &TrimOptions) -> Result<()> {
    let fraction =
        ((options.end_secs.min(duration) - options.start_secs) / duration).clamp(0.0, 1.0);
    cliprs_common::storage::check_export(output, (size as f64 * fraction) as u64)
}

fn trim_webm_ffmpeg(
    input: &Path,
    output: &Path,
    options: &TrimOptions,
    prefer_lossless: bool,
    started: Instant,
) -> Result<TrimReport> {
    use std::fs;
    use std::process::Command;

    let probe = crate::webm_probe::probe_webm(input)?;
    if options.start_secs >= probe.duration_secs {
        return Err(ClipError::InvalidArgument(format!(
            "trim start_secs ({:.3}s) is at or past clip duration ({:.3}s)",
            options.start_secs, probe.duration_secs
        )));
    }
    check_trim_space(output, probe.size_bytes, probe.duration_secs, options)?;
    let clipped_end = options.end_secs.min(probe.duration_secs);
    let duration = (clipped_end - options.start_secs).max(0.05);

    let ffmpeg = cliprs_common::find_ffmpeg().ok_or_else(|| {
        ClipError::Editor(
            "ffmpeg not found (required for trimming WebM clips on this system)".to_string(),
        )
    })?;

    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let output_is_webm = crate::webm_probe::is_webm_path(output);
    let part_path = if output_is_webm {
        let stem = output
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "clip".to_string());
        output.with_file_name(format!(".{stem}.{}.part.webm", std::process::id()))
    } else {
        temp_part_mp4_path(output)
    };

    let selected_audio_indices: Vec<usize> = probe
        .audio_tracks
        .iter()
        .enumerate()
        .filter(|(_, t)| match &options.enabled_audio_tracks {
            Some(allowed) => allowed.contains(&t.track_id),
            None => true,
        })
        .map(|(idx, _)| idx)
        .collect();

    let can_stream_copy = prefer_lossless && output_is_webm;

    let mut cmd = Command::new(&ffmpeg);
    cliprs_common::force_english_locale(&mut cmd);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.args(["-y", "-hide_banner", "-loglevel", "error"]);
    cmd.arg("-ss")
        .arg(format!("{:.6}", options.start_secs))
        .arg("-i")
        .arg(input)
        .arg("-t")
        .arg(format!("{duration:.6}"))
        .args(["-map", "0:v:0"]);
    for &idx in &selected_audio_indices {
        cmd.arg("-map").arg(format!("0:a:{idx}"));
    }

    if can_stream_copy {
        cmd.args(["-c", "copy"]);
    } else if output_is_webm {
        cmd.args([
            "-c:v",
            "libvpx-vp9",
            "-crf",
            "28",
            "-b:v",
            "0",
            "-row-mt",
            "1",
            "-c:a",
            "libopus",
            "-b:a",
            "128k",
        ]);
    } else {
        cmd.args([
            "-c:v",
            "libx264",
            "-crf",
            "18",
            "-preset",
            "veryfast",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            "192k",
            "-movflags",
            "+faststart",
        ]);
    }
    cmd.arg(&part_path);

    let out = cmd.output().map_err(|e| {
        let _ = fs::remove_file(&part_path);
        ClipError::Editor(format!("failed to spawn ffmpeg for WebM trim: {e}"))
    })?;
    if !out.status.success() {
        let _ = fs::remove_file(&part_path);
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(ClipError::Editor(format!(
            "ffmpeg WebM trim failed ({}): {}",
            out.status,
            stderr.trim()
        )));
    }

    if let Err(err) = fs::rename(&part_path, output) {
        let _ = fs::remove_file(&part_path);
        return Err(err.into());
    }

    let out_size = fs::metadata(output).map(|m| m.len()).unwrap_or(0);
    let (
        output_duration_secs,
        video_samples,
        video_keyframes,
        audio_tracks,
        audio_samples,
        fast_start,
    ) = if output_is_webm {
        let out_probe = crate::demux::probe_clip(output)?;
        (
            out_probe.duration_secs,
            out_probe.video_sample_count,
            out_probe.keyframe_timestamps_secs.len(),
            out_probe.audio_tracks.len(),
            0,
            out_probe.fast_start,
        )
    } else {
        let out_demux = parse_mp4(output)?;
        let total_audio_samples: usize =
            out_demux.audio_tracks.iter().map(|t| t.samples.len()).sum();
        (
            out_demux.duration_secs,
            out_demux.video.samples.len(),
            out_demux.video.keyframe_indices.len(),
            out_demux.audio_tracks.len(),
            total_audio_samples,
            out_demux.fast_start,
        )
    };
    Ok(TrimReport {
        input_path: input.to_path_buf(),
        output_path: output.to_path_buf(),
        requested_start_secs: options.start_secs,
        requested_end_secs: options.end_secs,
        actual_start_secs: options.start_secs,
        actual_end_secs: clipped_end,
        output_duration_secs,
        output_size_bytes: out_size,
        video_samples,
        video_keyframes,
        audio_tracks,
        audio_samples,
        lossless: can_stream_copy,
        fast_start,
        elapsed: started.elapsed(),
    })
}

fn temp_part_mp4_path(output: &Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let stem = output
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "clip".to_string());
    let name = format!(".{stem}.{}.{seq}.part.mp4", std::process::id());
    output.with_file_name(name)
}
