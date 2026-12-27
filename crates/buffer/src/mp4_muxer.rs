//! Pure-Rust ISO/IEC 14496-12 + 14496-15 fast-start (`ftyp` -> `moov` -> `mdat`)
//! multi-track MP4 muxer.
//!
//! Zero external C or FFmpeg dependencies. Supports:
//! - H.264 (`avc1` + `avcC`) and HEVC (`hvc1` + `hvcC`) video tracks at 90 kHz timescale
//!   with exact `stts`, signed `ctts` v1 (when B-frame composition offsets are present),
//!   and `stss` IDR sync sample tables.
//! - Multiple independent audio tracks (`mp4a` + `esds` for AAC-LC with safe ADTS stripping
//!   and automatic `AudioSpecificConfig` synthesis; `Opus` + `dOps` for Opus), each with
//!   human-readable `hdlr` names and `edts`/`elst` edit lists for exact A/V start alignment.
//! - Automatic `stco` -> `co64` upgrade when chunk offsets exceed 4 GiB (`u32::MAX`).
//! - Atomic on-disk writes (`.mp4.part` -> rename to `.mp4`).

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};

use bytes::Bytes;
use chrono::Utc;
use cliprs_common::{AudioCodec, AudioTrackKind, ClipError, Result, VideoCodec};

use crate::bitstream::{
    build_opus_dops, convert_sample_to_length_prefixed, strip_adts_header, synthesize_aac_lc_asc,
    H264ConfigCollector, HevcConfigCollector,
};
use crate::ring::{AudioTrackSnapshot, ClipSnapshot};

/// Movie-level (`mvhd`, `tkhd`, `elst`) timescale in ticks per second (milliseconds).
pub const MOVIE_TIMESCALE: u32 = 1_000;
/// Video track (`mdhd`, `stts`, `ctts`) timescale in ticks per second (90 kHz MPEG clock).
pub const VIDEO_TIMESCALE: u32 = 90_000;
/// Opus audio track timescale mandated by Opus-in-ISO-BMFF.
const OPUS_TIMESCALE: u32 = 48_000;
/// Seconds between 1904-01-01 (MP4 epoch) and 1970-01-01 (Unix epoch).
const MP4_EPOCH_OFFSET_SECS: i64 = 2_082_844_800;
/// Target chunk duration (~1 second) for time-interleaved `mdat` layout.
const CHUNK_TARGET_DURATION_US: i64 = 1_000_000;
/// Standard ISO BMFF identity transformation matrix (36 bytes).
const UNITY_MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];
/// ISO 639-2/T packed language code for `"und"` (undetermined).
const LANG_UND: u16 = 0x55C4;

/// Summary metrics produced by a completed MP4 mux operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MuxStats {
    pub bytes_written: u64,
    pub video_samples: usize,
    pub video_keyframes: usize,
    pub audio_tracks: usize,
    pub audio_samples: usize,
    pub duration_us: u64,
    pub fast_start: bool,
    pub used_co64: bool,
    pub ftyp_size: u64,
    pub moov_size: u64,
    pub mdat_offset: u64,
    pub mdat_size: u64,
}

/// Human-readable MP4 `hdlr` track name for each logical [`AudioTrackKind`].
pub fn audio_handler_name(kind: AudioTrackKind) -> &'static str {
    match kind {
        AudioTrackKind::GameSystem => "Game Audio",
        AudioTrackKind::Microphone => "Microphone",
        AudioTrackKind::VoiceChat => "Voice Chat",
    }
}

/// Mux `snapshot` into a fast-start `.mp4` file at `path` using an atomic `.mp4.part`
/// temporary sibling file and rename.
pub fn write_mp4_to_file(snapshot: &ClipSnapshot, path: &Path) -> Result<MuxStats> {
    cliprs_common::storage::check_export(path, snapshot.total_payload_bytes() as u64)?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let part_path = temp_part_path(path);
    let write_result = (|| -> Result<MuxStats> {
        let file = File::create(&part_path)?;
        let mut writer = BufWriter::with_capacity(256 * 1024, file);
        let stats = write_mp4_to_writer(snapshot, &mut writer)?;
        writer.flush()?;
        let file = writer.into_inner().map_err(|e| e.into_error())?;
        file.sync_data()?;
        Ok(stats)
    })();

    match write_result {
        Ok(stats) => {
            if let Err(err) = fs::rename(&part_path, path) {
                let _ = fs::remove_file(&part_path);
                return Err(err.into());
            }
            Ok(stats)
        }
        Err(err) => {
            let _ = fs::remove_file(&part_path);
            Err(err)
        }
    }
}

/// Mux `snapshot` into a fast-start (`ftyp` -> `moov` -> `mdat`) ISO BMFF MP4 stream
/// written sequentially to `writer`.
pub fn write_mp4_to_writer<W: Write>(snapshot: &ClipSnapshot, writer: W) -> Result<MuxStats> {
    write_mp4_internal(snapshot, writer, false)
}

pub(crate) fn write_mp4_internal<W: Write>(
    snapshot: &ClipSnapshot,
    mut writer: W,
    force_co64: bool,
) -> Result<MuxStats> {
    if snapshot.video_packets.is_empty() {
        return Err(ClipError::Muxer(
            "cannot mux clip snapshot with zero video packets".to_string(),
        ));
    }
    if snapshot.width == 0
        || snapshot.height == 0
        || snapshot.width > u32::from(u16::MAX)
        || snapshot.height > u32::from(u16::MAX)
    {
        return Err(ClipError::Muxer(format!(
            "invalid video dimensions {}x{} (must be in 1..=65535)",
            snapshot.width, snapshot.height
        )));
    }

    let prepared = prepare_mux_plan(snapshot)?;
    let creation_time = current_mp4_timestamp();
    let ftyp = build_ftyp_box(snapshot.video_codec);

    let mdat_payload_len = prepared.total_mdat_payload_bytes;
    let use_large_mdat = mdat_payload_len.saturating_add(8) > u64::from(u32::MAX);
    let mdat_header_len: u64 = if use_large_mdat { 16 } else { 8 };

    // Pass 1: compute exact `moov` byte length under 32-bit `stco` (unless `co64` forced).
    let probe_moov = build_moov_box(&prepared, creation_time, 0, force_co64);
    let candidate_mdat_data_start =
        (ftyp.len() as u64) + (probe_moov.len() as u64) + mdat_header_len;
    let max_chunk_offset = candidate_mdat_data_start.saturating_add(prepared.max_relative_offset);
    let use_co64 = force_co64 || max_chunk_offset > u64::from(u32::MAX);

    // Pass 2: finalize `moov` with exact `mdat` data offsets (re-measuring if promoted to `co64`).
    let moov = if use_co64 && !force_co64 {
        let probe_moov_64 = build_moov_box(&prepared, creation_time, 0, true);
        let mdat_data_start_64 =
            (ftyp.len() as u64) + (probe_moov_64.len() as u64) + mdat_header_len;
        let final_moov = build_moov_box(&prepared, creation_time, mdat_data_start_64, true);
        debug_assert_eq!(
            final_moov.len(),
            probe_moov_64.len(),
            "moov size must remain invariant when populating co64 offsets"
        );
        final_moov
    } else {
        let final_moov = build_moov_box(
            &prepared,
            creation_time,
            candidate_mdat_data_start,
            use_co64,
        );
        debug_assert_eq!(
            final_moov.len(),
            probe_moov.len(),
            "moov size must remain invariant when populating stco/co64 offsets"
        );
        final_moov
    };

    let ftyp_size = ftyp.len() as u64;
    let moov_size = moov.len() as u64;
    let mdat_offset = ftyp_size + moov_size;
    let mdat_size = mdat_header_len + mdat_payload_len;

    // Write `ftyp`, `moov`, `mdat` header, and interleaved sample payloads.
    writer.write_all(&ftyp)?;
    writer.write_all(&moov)?;

    if use_large_mdat {
        writer.write_all(&1u32.to_be_bytes())?;
        writer.write_all(b"mdat")?;
        writer.write_all(&mdat_size.to_be_bytes())?;
    } else {
        writer.write_all(&(mdat_size as u32).to_be_bytes())?;
        writer.write_all(b"mdat")?;
    }

    for chunk in &prepared.interleaved_chunks {
        match chunk.track_index {
            0 => {
                for sample in &prepared.video.samples[chunk.sample_range.clone()] {
                    writer.write_all(sample)?;
                }
            }
            audio_idx => {
                let track = &prepared.audio_tracks[audio_idx - 1];
                for sample in &track.samples[chunk.sample_range.clone()] {
                    writer.write_all(sample)?;
                }
            }
        }
    }

    let audio_samples: usize = prepared.audio_tracks.iter().map(|t| t.samples.len()).sum();

    Ok(MuxStats {
        bytes_written: ftyp_size + moov_size + mdat_size,
        video_samples: prepared.video.samples.len(),
        video_keyframes: prepared.video.sync_samples_1based.len(),
        audio_tracks: prepared.audio_tracks.len(),
        audio_samples,
        duration_us: prepared.movie_duration_us,
        fast_start: true,
        used_co64: use_co64,
        ftyp_size,
        moov_size,
        mdat_offset,
        mdat_size,
    })
}

fn temp_part_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".part");
    PathBuf::from(os)
}

fn current_mp4_timestamp() -> u64 {
    let secs = Utc::now().timestamp().saturating_add(MP4_EPOCH_OFFSET_SECS);
    if secs < 0 {
        0
    } else {
        secs as u64
    }
}

/// Prepared mux plan containing transformed samples, timing tables, codec configs,
/// and interleaved chunk layout inside `mdat`.
struct PreparedMux {
    video: PreparedVideoTrack,
    audio_tracks: Vec<PreparedAudioTrack>,
    interleaved_chunks: Vec<InterleavedChunk>,
    total_mdat_payload_bytes: u64,
    max_relative_offset: u64,
    movie_duration_ticks: u64,
    movie_duration_us: u64,
}

enum VideoSampleConfig {
    AvcC(Vec<u8>),
    HvcC(Vec<u8>),
}

struct PreparedVideoTrack {
    width: u32,
    height: u32,
    config: VideoSampleConfig,
    samples: Vec<Vec<u8>>,
    sample_sizes: Vec<u32>,
    stts_runs: Vec<(u32, u32)>,
    ctts_runs: Option<Vec<(u32, i32)>>,
    sync_samples_1based: Vec<u32>,
    media_duration_ticks: u64,
    tkhd_duration_ticks: u64,
    /// Optional non-zero media start time for `elst` (e.g. initial B-frame composition offset).
    initial_media_time_ticks: Option<i64>,
    chunk_sample_counts: Vec<u32>,
    chunk_relative_offsets: Vec<u64>,
}

enum AudioSampleConfig {
    AacEsds {
        asc: Vec<u8>,
        max_bitrate: u32,
        avg_bitrate: u32,
        buffer_size_db: u32,
    },
    OpusDOps {
        dops: Vec<u8>,
    },
}

struct PreparedAudioTrack {
    mp4_track_id: u32,
    handler_name: &'static str,
    timescale: u32,
    channels: u16,
    entry_sample_rate: u32,
    config: AudioSampleConfig,
    samples: Vec<Bytes>,
    sample_sizes: Vec<u32>,
    stts_runs: Vec<(u32, u32)>,
    media_duration_ticks: u64,
    /// Empty-edit delay in movie timescale ticks when audio starts after the video IDR.
    start_delay_movie_ticks: u64,
    media_duration_movie_ticks: u64,
    tkhd_duration_ticks: u64,
    chunk_sample_counts: Vec<u32>,
    chunk_relative_offsets: Vec<u64>,
}

struct InterleavedChunk {
    /// `0` for video, `1..=N` for audio track index `track_index - 1`.
    track_index: usize,
    track_chunk_index: usize,
    sort_timestamp_us: i64,
    sample_range: Range<usize>,
    byte_len: u64,
}

fn prepare_mux_plan(snapshot: &ClipSnapshot) -> Result<PreparedMux> {
    let video_packets = &snapshot.video_packets;
    let codec = snapshot.video_codec;

    // 1. Extract codec parameter sets (SPS/PPS or VPS/SPS/PPS) and convert samples to AVCC/HVCC.
    let video_config = match codec {
        VideoCodec::H264 => {
            let mut collector = H264ConfigCollector::default();
            if let Some(ref cfg) = snapshot.video_codec_config {
                collector.collect_codec_config(cfg);
            }
            for pkt in video_packets {
                if let Some(ref cfg) = pkt.codec_config {
                    collector.collect_codec_config(cfg);
                }
                if pkt.is_keyframe || collector.sps.is_empty() || collector.pps.is_empty() {
                    collector.collect_from_packet(&pkt.data);
                }
            }
            VideoSampleConfig::AvcC(collector.build_avcc()?)
        }
        VideoCodec::Hevc => {
            let mut collector = HevcConfigCollector::default();
            if let Some(ref cfg) = snapshot.video_codec_config {
                collector.collect_codec_config(cfg);
            }
            for pkt in video_packets {
                if let Some(ref cfg) = pkt.codec_config {
                    collector.collect_codec_config(cfg);
                }
                if pkt.is_keyframe
                    || collector.vps.is_empty()
                    || collector.sps.is_empty()
                    || collector.pps.is_empty()
                {
                    collector.collect_from_packet(&pkt.data);
                }
            }
            VideoSampleConfig::HvcC(collector.build_hvcc()?)
        }
        VideoCodec::Av1 => {
            return Err(ClipError::Muxer(
                "AV1 video must be muxed with the WebM exporter (.webm), not the MP4 muxer"
                    .to_string(),
            ));
        }
    };

    let mut video_samples = Vec::with_capacity(video_packets.len());
    let mut video_sample_sizes = Vec::with_capacity(video_packets.len());
    let mut sync_samples_1based = Vec::new();

    for (idx, pkt) in video_packets.iter().enumerate() {
        let converted = convert_sample_to_length_prefixed(codec, &pkt.data)?;
        let size = u32::try_from(converted.len())
            .map_err(|_| ClipError::Muxer("video sample exceeds 4 GiB".to_string()))?;
        video_sample_sizes.push(size);
        video_samples.push(converted);
        if pkt.is_keyframe {
            sync_samples_1based.push((idx + 1) as u32);
        }
    }
    if sync_samples_1based.is_empty() {
        sync_samples_1based.push(1);
    }

    // 2. Compute exact video `stts` deltas and optional `ctts` v1 composition offsets at 90 kHz.
    let first_dts_us = video_packets[0].dts_us;
    let video_first_pts_us = video_packets[0].pts_us;
    let has_b_frame_offsets = video_packets.iter().any(|p| p.pts_us != p.dts_us);

    let mut video_deltas = Vec::with_capacity(video_packets.len());
    let mut video_ctts = Vec::with_capacity(if has_b_frame_offsets {
        video_packets.len()
    } else {
        0
    });

    let mut running_dts_ticks: i128 = 0;
    for (i, pkt) in video_packets.iter().enumerate() {
        let next_dts_ticks = if i + 1 < video_packets.len() {
            us_to_ticks_signed(
                i128::from(video_packets[i + 1].dts_us) - i128::from(first_dts_us),
                VIDEO_TIMESCALE,
            )
        } else {
            let last_dur = if pkt.duration_us > 0 {
                us_to_ticks_signed(i128::from(pkt.duration_us), VIDEO_TIMESCALE)
            } else if let Some(&prev) = video_deltas.last() {
                i128::from(prev)
            } else {
                1_500 // 60 fps fallback
            };
            running_dts_ticks + last_dur.max(1)
        };

        let delta = (next_dts_ticks - running_dts_ticks).clamp(1, i128::from(u32::MAX)) as u32;
        video_deltas.push(delta);

        if has_b_frame_offsets {
            let pts_ticks = us_to_ticks_signed(
                i128::from(pkt.pts_us) - i128::from(first_dts_us),
                VIDEO_TIMESCALE,
            );
            let cto = (pts_ticks - running_dts_ticks)
                .clamp(i128::from(i32::MIN), i128::from(i32::MAX)) as i32;
            video_ctts.push(cto);
        }

        running_dts_ticks += i128::from(delta);
    }

    let video_media_duration_ticks = u64::try_from(running_dts_ticks).unwrap_or(u64::MAX);
    let video_tkhd_duration_ticks =
        ticks_rescale(video_media_duration_ticks, VIDEO_TIMESCALE, MOVIE_TIMESCALE).max(1);
    let video_duration_us = ticks_to_us(video_media_duration_ticks, VIDEO_TIMESCALE);

    let initial_media_time_ticks = if has_b_frame_offsets {
        video_ctts
            .first()
            .copied()
            .filter(|&cto| cto > 0)
            .map(i64::from)
    } else {
        None
    };

    let ctts_runs = if has_b_frame_offsets && video_ctts.iter().any(|&o| o != 0) {
        Some(run_length_encode_i32(&video_ctts))
    } else {
        None
    };

    // Partition video samples into ~1s / GOP-aligned chunks.
    let mut all_chunks = Vec::new();
    let mut video_chunk_sample_counts = Vec::new();
    {
        let mut chunk_start = 0usize;
        let mut chunk_start_dts = video_packets[0].dts_us;
        let mut chunk_bytes = 0u64;

        for (i, pkt) in video_packets.iter().enumerate() {
            let sample_len = u64::from(video_sample_sizes[i]);
            let should_split = i > chunk_start
                && (pkt.is_keyframe
                    || pkt.dts_us.saturating_sub(chunk_start_dts) >= CHUNK_TARGET_DURATION_US);
            if should_split {
                let chunk_idx = video_chunk_sample_counts.len();
                let count = (i - chunk_start) as u32;
                video_chunk_sample_counts.push(count);
                all_chunks.push(InterleavedChunk {
                    track_index: 0,
                    track_chunk_index: chunk_idx,
                    sort_timestamp_us: chunk_start_dts,
                    sample_range: chunk_start..i,
                    byte_len: chunk_bytes,
                });
                chunk_start = i;
                chunk_start_dts = pkt.dts_us;
                chunk_bytes = 0;
            }
            chunk_bytes = chunk_bytes.saturating_add(sample_len);
        }

        if chunk_start < video_packets.len() {
            let chunk_idx = video_chunk_sample_counts.len();
            let count = (video_packets.len() - chunk_start) as u32;
            video_chunk_sample_counts.push(count);
            all_chunks.push(InterleavedChunk {
                track_index: 0,
                track_chunk_index: chunk_idx,
                sort_timestamp_us: chunk_start_dts,
                sample_range: chunk_start..video_packets.len(),
                byte_len: chunk_bytes,
            });
        }
    }

    let video_chunk_offsets = vec![0u64; video_chunk_sample_counts.len()];
    let mut video = PreparedVideoTrack {
        width: snapshot.width,
        height: snapshot.height,
        config: video_config,
        samples: video_samples,
        sample_sizes: video_sample_sizes,
        stts_runs: run_length_encode_u32(&video_deltas),
        ctts_runs,
        sync_samples_1based,
        media_duration_ticks: video_media_duration_ticks,
        tkhd_duration_ticks: video_tkhd_duration_ticks,
        initial_media_time_ticks,
        chunk_sample_counts: video_chunk_sample_counts,
        chunk_relative_offsets: video_chunk_offsets,
    };

    // 3. Prepare each independent audio track.
    let mut audio_tracks = Vec::with_capacity(snapshot.audio_tracks.len());
    let mut movie_duration_ticks = video.tkhd_duration_ticks;
    let mut movie_duration_us = video_duration_us;

    for track_snap in &snapshot.audio_tracks {
        if track_snap.packets.is_empty() {
            continue;
        }
        let audio_track_idx = audio_tracks.len();
        let mp4_track_id = (audio_track_idx + 2) as u32;
        let prepared_audio = prepare_audio_track(
            track_snap,
            mp4_track_id,
            video_first_pts_us,
            audio_track_idx + 1,
            &mut all_chunks,
        )?;

        movie_duration_ticks = movie_duration_ticks.max(prepared_audio.tkhd_duration_ticks);
        let audio_total_us = ticks_to_us(prepared_audio.tkhd_duration_ticks, MOVIE_TIMESCALE);
        movie_duration_us = movie_duration_us.max(audio_total_us);
        audio_tracks.push(prepared_audio);
    }

    // 4. Sort chunks chronologically and assign relative offsets inside `mdat`.
    all_chunks.sort_by_key(|c| (c.sort_timestamp_us, c.track_index, c.track_chunk_index));

    let mut rel_offset = 0u64;
    let mut max_relative_offset = 0u64;
    for chunk in &all_chunks {
        max_relative_offset = max_relative_offset.max(rel_offset);
        if chunk.track_index == 0 {
            video.chunk_relative_offsets[chunk.track_chunk_index] = rel_offset;
        } else {
            audio_tracks[chunk.track_index - 1].chunk_relative_offsets[chunk.track_chunk_index] =
                rel_offset;
        }
        rel_offset = rel_offset.saturating_add(chunk.byte_len);
    }

    Ok(PreparedMux {
        video,
        audio_tracks,
        interleaved_chunks: all_chunks,
        total_mdat_payload_bytes: rel_offset,
        max_relative_offset,
        movie_duration_ticks,
        movie_duration_us,
    })
}

fn prepare_audio_track(
    track: &AudioTrackSnapshot,
    mp4_track_id: u32,
    video_first_pts_us: i64,
    global_track_index: usize,
    all_chunks: &mut Vec<InterleavedChunk>,
) -> Result<PreparedAudioTrack> {
    if track.sample_rate == 0 {
        return Err(ClipError::Muxer(format!(
            "audio track {} has zero sample_rate",
            track.track_id
        )));
    }
    if track.channels == 0 {
        return Err(ClipError::Muxer(format!(
            "audio track {} has zero channels",
            track.track_id
        )));
    }

    let timescale = match track.codec {
        AudioCodec::Aac => track.sample_rate,
        AudioCodec::Opus => OPUS_TIMESCALE,
        AudioCodec::Pcm => {
            return Err(ClipError::Muxer(format!(
                "audio track {} uses raw PCM; encode to AAC or Opus before MP4 muxing",
                track.track_id
            )));
        }
    };

    let mut samples = Vec::with_capacity(track.packets.len());
    let mut sample_sizes = Vec::with_capacity(track.packets.len());
    let mut total_bytes: u64 = 0;
    let mut max_sample_bytes: u32 = 0;

    for pkt in &track.packets {
        let payload = match track.codec {
            AudioCodec::Aac => {
                let stripped = strip_adts_header(&pkt.data);
                if stripped.is_empty() {
                    return Err(ClipError::Muxer(format!(
                        "audio track {} contains empty AAC access unit",
                        track.track_id
                    )));
                }
                pkt.data.slice_ref(stripped)
            }
            AudioCodec::Opus => {
                if pkt.data.is_empty() {
                    return Err(ClipError::Muxer(format!(
                        "audio track {} contains empty Opus frame",
                        track.track_id
                    )));
                }
                pkt.data.clone()
            }
            AudioCodec::Pcm => unreachable!(),
        };

        let size = u32::try_from(payload.len())
            .map_err(|_| ClipError::Muxer("audio sample exceeds 4 GiB".to_string()))?;
        total_bytes = total_bytes.saturating_add(u64::from(size));
        max_sample_bytes = max_sample_bytes.max(size);
        sample_sizes.push(size);
        samples.push(payload);
    }

    // Compute exact per-sample `stts` deltas in track timescale without cumulative drift.
    let first_pts_us = track.packets[0].pts_us;
    let default_frame_ticks: i128 = match track.codec {
        AudioCodec::Aac => 1024,
        AudioCodec::Opus => 960,
        AudioCodec::Pcm => 1024,
    };

    let mut deltas = Vec::with_capacity(track.packets.len());
    let mut running_ticks: i128 = 0;
    for (i, pkt) in track.packets.iter().enumerate() {
        let next_ticks = if i + 1 < track.packets.len() {
            us_to_ticks_signed(
                i128::from(track.packets[i + 1].pts_us) - i128::from(first_pts_us),
                timescale,
            )
        } else {
            let last_dur = if pkt.duration_us > 0 {
                us_to_ticks_signed(i128::from(pkt.duration_us), timescale)
            } else if let Some(&prev) = deltas.last() {
                i128::from(prev)
            } else {
                default_frame_ticks
            };
            running_ticks + last_dur.max(1)
        };

        let delta = (next_ticks - running_ticks).clamp(1, i128::from(u32::MAX)) as u32;
        deltas.push(delta);
        running_ticks += i128::from(delta);
    }

    let media_duration_ticks = u64::try_from(running_ticks).unwrap_or(u64::MAX);
    let media_duration_movie_ticks =
        ticks_rescale(media_duration_ticks, timescale, MOVIE_TIMESCALE).max(1);

    // Edit list empty-edit delay if audio begins after the video IDR start timestamp.
    let start_delay_us = i128::from(first_pts_us) - i128::from(video_first_pts_us);
    let start_delay_movie_ticks = if start_delay_us > 0 {
        u64::try_from(us_to_ticks_signed(start_delay_us, MOVIE_TIMESCALE)).unwrap_or(0)
    } else {
        0
    };
    let tkhd_duration_ticks = start_delay_movie_ticks.saturating_add(media_duration_movie_ticks);

    // Codec configuration box (`esds` or `dOps`).
    let existing_cfg = track.audio_specific_config.as_deref().or_else(|| {
        track
            .packets
            .iter()
            .find_map(|p| p.audio_specific_config.as_deref())
            .filter(|b| !b.is_empty())
    });

    let config = match track.codec {
        AudioCodec::Aac => {
            let asc = match existing_cfg {
                Some(bytes) if !bytes.is_empty() => bytes.to_vec(),
                _ => synthesize_aac_lc_asc(track.sample_rate, track.channels)?,
            };
            let duration_secs_f64 = (media_duration_ticks as f64 / f64::from(timescale)).max(0.001);
            let avg_bitrate = ((total_bytes as f64 * 8.0) / duration_secs_f64)
                .round()
                .clamp(1_000.0, u32::MAX as f64) as u32;
            let max_bitrate = avg_bitrate.max(
                ((f64::from(max_sample_bytes) * 8.0 * f64::from(timescale)) / 1024.0)
                    .round()
                    .clamp(1_000.0, u32::MAX as f64) as u32,
            );
            AudioSampleConfig::AacEsds {
                asc,
                max_bitrate,
                avg_bitrate,
                buffer_size_db: max_sample_bytes.min(0x00FF_FFFF),
            }
        }
        AudioCodec::Opus => {
            let dops = build_opus_dops(track.sample_rate, track.channels, existing_cfg)?;
            AudioSampleConfig::OpusDOps { dops }
        }
        AudioCodec::Pcm => unreachable!(),
    };

    // Partition audio samples into ~1s chunks.
    let mut chunk_sample_counts = Vec::new();
    let mut chunk_start = 0usize;
    let mut chunk_start_pts = track.packets[0].pts_us;
    let mut chunk_bytes = 0u64;

    for (i, pkt) in track.packets.iter().enumerate() {
        let sample_len = u64::from(sample_sizes[i]);
        if i > chunk_start && pkt.pts_us.saturating_sub(chunk_start_pts) >= CHUNK_TARGET_DURATION_US
        {
            let chunk_idx = chunk_sample_counts.len();
            chunk_sample_counts.push((i - chunk_start) as u32);
            all_chunks.push(InterleavedChunk {
                track_index: global_track_index,
                track_chunk_index: chunk_idx,
                sort_timestamp_us: chunk_start_pts,
                sample_range: chunk_start..i,
                byte_len: chunk_bytes,
            });
            chunk_start = i;
            chunk_start_pts = pkt.pts_us;
            chunk_bytes = 0;
        }
        chunk_bytes = chunk_bytes.saturating_add(sample_len);
    }
    if chunk_start < track.packets.len() {
        let chunk_idx = chunk_sample_counts.len();
        chunk_sample_counts.push((track.packets.len() - chunk_start) as u32);
        all_chunks.push(InterleavedChunk {
            track_index: global_track_index,
            track_chunk_index: chunk_idx,
            sort_timestamp_us: chunk_start_pts,
            sample_range: chunk_start..track.packets.len(),
            byte_len: chunk_bytes,
        });
    }

    let chunk_relative_offsets = vec![0u64; chunk_sample_counts.len()];
    let entry_sample_rate = match track.codec {
        AudioCodec::Opus => OPUS_TIMESCALE,
        _ => track.sample_rate.min(u32::from(u16::MAX)),
    };

    Ok(PreparedAudioTrack {
        mp4_track_id,
        handler_name: audio_handler_name(track.kind),
        timescale,
        channels: track.channels,
        entry_sample_rate,
        config,
        samples,
        sample_sizes,
        stts_runs: run_length_encode_u32(&deltas),
        media_duration_ticks,
        start_delay_movie_ticks,
        media_duration_movie_ticks,
        tkhd_duration_ticks,
        chunk_sample_counts,
        chunk_relative_offsets,
    })
}

fn us_to_ticks_signed(us: i128, timescale: u32) -> i128 {
    let ts = i128::from(timescale);
    let num = us * ts;
    if num >= 0 {
        (num + 500_000) / 1_000_000
    } else {
        (num - 500_000) / 1_000_000
    }
}

fn ticks_to_us(ticks: u64, timescale: u32) -> u64 {
    if timescale == 0 {
        return 0;
    }
    let num = u128::from(ticks) * 1_000_000 + u128::from(timescale / 2);
    u64::try_from(num / u128::from(timescale)).unwrap_or(u64::MAX)
}

fn ticks_rescale(ticks: u64, src_scale: u32, dst_scale: u32) -> u64 {
    if src_scale == 0 {
        return 0;
    }
    let num = u128::from(ticks) * u128::from(dst_scale) + u128::from(src_scale / 2);
    u64::try_from(num / u128::from(src_scale)).unwrap_or(u64::MAX)
}

fn run_length_encode_u32(values: &[u32]) -> Vec<(u32, u32)> {
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for &v in values {
        if let Some(last) = runs.last_mut() {
            if last.1 == v {
                last.0 += 1;
                continue;
            }
        }
        runs.push((1, v));
    }
    runs
}

fn run_length_encode_i32(values: &[i32]) -> Vec<(u32, i32)> {
    let mut runs: Vec<(u32, i32)> = Vec::new();
    for &v in values {
        if let Some(last) = runs.last_mut() {
            if last.1 == v {
                last.0 += 1;
                continue;
            }
        }
        runs.push((1, v));
    }
    runs
}

// ============================================================================
// ISO/IEC 14496-12 Box Serialization
// ============================================================================

fn write_box(out: &mut Vec<u8>, box_type: &[u8; 4], write_body: impl FnOnce(&mut Vec<u8>)) {
    let start = out.len();
    out.extend_from_slice(&[0u8; 4]);
    out.extend_from_slice(box_type);
    write_body(out);
    let size = (out.len() - start) as u32;
    out[start..start + 4].copy_from_slice(&size.to_be_bytes());
}

fn write_full_box(
    out: &mut Vec<u8>,
    box_type: &[u8; 4],
    version: u8,
    flags: u32,
    write_body: impl FnOnce(&mut Vec<u8>),
) {
    write_box(out, box_type, |buf| {
        buf.push(version);
        buf.extend_from_slice(&flags.to_be_bytes()[1..4]);
        write_body(buf);
    });
}

fn build_ftyp_box(video_codec: VideoCodec) -> Vec<u8> {
    let mut out = Vec::with_capacity(32);
    let codec_brand: &[u8; 4] = match video_codec {
        VideoCodec::H264 => b"avc1",
        VideoCodec::Hevc => b"hvc1",
        VideoCodec::Av1 => b"av01",
    };
    write_box(&mut out, b"ftyp", |buf| {
        buf.extend_from_slice(b"isom"); // major_brand
        buf.extend_from_slice(&512u32.to_be_bytes()); // minor_version
        buf.extend_from_slice(b"isom");
        buf.extend_from_slice(b"iso2");
        buf.extend_from_slice(codec_brand);
        buf.extend_from_slice(b"mp41");
    });
    out
}

fn build_moov_box(
    prepared: &PreparedMux,
    creation_time: u64,
    mdat_data_start: u64,
    use_co64: bool,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(4096);
    let next_track_id = (2 + prepared.audio_tracks.len()) as u32;

    write_box(&mut out, b"moov", |buf| {
        write_mvhd(
            buf,
            creation_time,
            prepared.movie_duration_ticks,
            next_track_id,
        );
        write_video_trak(
            buf,
            &prepared.video,
            creation_time,
            mdat_data_start,
            use_co64,
        );
        for audio in &prepared.audio_tracks {
            write_audio_trak(buf, audio, creation_time, mdat_data_start, use_co64);
        }
    });

    out
}

fn write_mvhd(out: &mut Vec<u8>, creation_time: u64, duration_ticks: u64, next_track_id: u32) {
    let use_v1 = creation_time > u64::from(u32::MAX) || duration_ticks > u64::from(u32::MAX);
    let version = u8::from(use_v1);
    write_full_box(out, b"mvhd", version, 0, |buf| {
        if use_v1 {
            buf.extend_from_slice(&creation_time.to_be_bytes());
            buf.extend_from_slice(&creation_time.to_be_bytes());
            buf.extend_from_slice(&MOVIE_TIMESCALE.to_be_bytes());
            buf.extend_from_slice(&duration_ticks.to_be_bytes());
        } else {
            buf.extend_from_slice(&(creation_time as u32).to_be_bytes());
            buf.extend_from_slice(&(creation_time as u32).to_be_bytes());
            buf.extend_from_slice(&MOVIE_TIMESCALE.to_be_bytes());
            buf.extend_from_slice(&(duration_ticks as u32).to_be_bytes());
        }
        buf.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate = 1.0
        buf.extend_from_slice(&0x0100u16.to_be_bytes()); // volume = 1.0
        buf.extend_from_slice(&[0u8; 10]); // reserved
        for m in UNITY_MATRIX {
            buf.extend_from_slice(&m.to_be_bytes());
        }
        buf.extend_from_slice(&[0u8; 24]); // pre_defined
        buf.extend_from_slice(&next_track_id.to_be_bytes());
    });
}

fn write_tkhd(
    out: &mut Vec<u8>,
    creation_time: u64,
    track_id: u32,
    duration_ticks: u64,
    is_audio: bool,
    width: u32,
    height: u32,
) {
    let use_v1 = creation_time > u64::from(u32::MAX) || duration_ticks > u64::from(u32::MAX);
    let version = u8::from(use_v1);
    // flags: 0x000003 = track_enabled (1) | track_in_movie (2)
    write_full_box(out, b"tkhd", version, 0x0000_0003, |buf| {
        if use_v1 {
            buf.extend_from_slice(&creation_time.to_be_bytes());
            buf.extend_from_slice(&creation_time.to_be_bytes());
            buf.extend_from_slice(&track_id.to_be_bytes());
            buf.extend_from_slice(&0u32.to_be_bytes()); // reserved
            buf.extend_from_slice(&duration_ticks.to_be_bytes());
        } else {
            buf.extend_from_slice(&(creation_time as u32).to_be_bytes());
            buf.extend_from_slice(&(creation_time as u32).to_be_bytes());
            buf.extend_from_slice(&track_id.to_be_bytes());
            buf.extend_from_slice(&0u32.to_be_bytes()); // reserved
            buf.extend_from_slice(&(duration_ticks as u32).to_be_bytes());
        }
        buf.extend_from_slice(&[0u8; 8]); // reserved
        buf.extend_from_slice(&0i16.to_be_bytes()); // layer
        buf.extend_from_slice(&0i16.to_be_bytes()); // alternate_group = 0 (independent simultaneous tracks)
        let volume: u16 = if is_audio { 0x0100 } else { 0x0000 };
        buf.extend_from_slice(&volume.to_be_bytes());
        buf.extend_from_slice(&0u16.to_be_bytes()); // reserved
        for m in UNITY_MATRIX {
            buf.extend_from_slice(&m.to_be_bytes());
        }
        let width_fp = width.min(u32::from(u16::MAX)) << 16;
        let height_fp = height.min(u32::from(u16::MAX)) << 16;
        buf.extend_from_slice(&width_fp.to_be_bytes());
        buf.extend_from_slice(&height_fp.to_be_bytes());
    });
}

fn write_edts(out: &mut Vec<u8>, entries: &[(u64, i64)]) {
    if entries.is_empty() {
        return;
    }
    let use_v1 = entries.iter().any(|&(dur, media_time)| {
        dur > u64::from(u32::MAX)
            || media_time < i64::from(i32::MIN)
            || media_time > i64::from(i32::MAX)
    });
    let version = u8::from(use_v1);
    write_box(out, b"edts", |buf| {
        write_full_box(buf, b"elst", version, 0, |elst| {
            elst.extend_from_slice(&(entries.len() as u32).to_be_bytes());
            for &(segment_duration, media_time) in entries {
                if use_v1 {
                    elst.extend_from_slice(&segment_duration.to_be_bytes());
                    elst.extend_from_slice(&media_time.to_be_bytes());
                } else {
                    elst.extend_from_slice(&(segment_duration as u32).to_be_bytes());
                    elst.extend_from_slice(&(media_time as i32).to_be_bytes());
                }
                elst.extend_from_slice(&1i16.to_be_bytes()); // media_rate_integer = 1
                elst.extend_from_slice(&0i16.to_be_bytes()); // media_rate_fraction = 0
            }
        });
    });
}

fn write_mdhd(out: &mut Vec<u8>, creation_time: u64, timescale: u32, duration_ticks: u64) {
    let use_v1 = creation_time > u64::from(u32::MAX) || duration_ticks > u64::from(u32::MAX);
    let version = u8::from(use_v1);
    write_full_box(out, b"mdhd", version, 0, |buf| {
        if use_v1 {
            buf.extend_from_slice(&creation_time.to_be_bytes());
            buf.extend_from_slice(&creation_time.to_be_bytes());
            buf.extend_from_slice(&timescale.to_be_bytes());
            buf.extend_from_slice(&duration_ticks.to_be_bytes());
        } else {
            buf.extend_from_slice(&(creation_time as u32).to_be_bytes());
            buf.extend_from_slice(&(creation_time as u32).to_be_bytes());
            buf.extend_from_slice(&timescale.to_be_bytes());
            buf.extend_from_slice(&(duration_ticks as u32).to_be_bytes());
        }
        buf.extend_from_slice(&LANG_UND.to_be_bytes());
        buf.extend_from_slice(&0u16.to_be_bytes()); // pre_defined
    });
}

fn write_hdlr(out: &mut Vec<u8>, handler_type: &[u8; 4], name: &str) {
    write_full_box(out, b"hdlr", 0, 0, |buf| {
        buf.extend_from_slice(&0u32.to_be_bytes()); // pre_defined
        buf.extend_from_slice(handler_type);
        buf.extend_from_slice(&[0u8; 12]); // reserved
        buf.extend_from_slice(name.as_bytes());
        buf.push(0); // UTF-8 null terminator
    });
}

fn write_dinf(out: &mut Vec<u8>) {
    write_box(out, b"dinf", |buf| {
        write_full_box(buf, b"dref", 0, 0, |dref| {
            dref.extend_from_slice(&1u32.to_be_bytes()); // entry_count = 1
                                                         // Self-contained media data reference (`flags = 1`).
            write_full_box(dref, b"url ", 0, 1, |_| {});
        });
    });
}

fn write_stts(out: &mut Vec<u8>, runs: &[(u32, u32)]) {
    write_full_box(out, b"stts", 0, 0, |buf| {
        buf.extend_from_slice(&(runs.len() as u32).to_be_bytes());
        for &(count, delta) in runs {
            buf.extend_from_slice(&count.to_be_bytes());
            buf.extend_from_slice(&delta.to_be_bytes());
        }
    });
}

fn write_ctts_v1(out: &mut Vec<u8>, runs: &[(u32, i32)]) {
    write_full_box(out, b"ctts", 1, 0, |buf| {
        buf.extend_from_slice(&(runs.len() as u32).to_be_bytes());
        for &(count, offset) in runs {
            buf.extend_from_slice(&count.to_be_bytes());
            buf.extend_from_slice(&offset.to_be_bytes());
        }
    });
}

fn write_stss(out: &mut Vec<u8>, sync_samples_1based: &[u32]) {
    write_full_box(out, b"stss", 0, 0, |buf| {
        buf.extend_from_slice(&(sync_samples_1based.len() as u32).to_be_bytes());
        for &idx in sync_samples_1based {
            buf.extend_from_slice(&idx.to_be_bytes());
        }
    });
}

fn write_stsc(out: &mut Vec<u8>, chunk_sample_counts: &[u32]) {
    let mut entries: Vec<(u32, u32)> = Vec::new();
    let mut prev_count: Option<u32> = None;
    for (idx, &count) in chunk_sample_counts.iter().enumerate() {
        if prev_count != Some(count) {
            entries.push(((idx + 1) as u32, count));
            prev_count = Some(count);
        }
    }
    write_full_box(out, b"stsc", 0, 0, |buf| {
        buf.extend_from_slice(&(entries.len() as u32).to_be_bytes());
        for &(first_chunk, samples_per_chunk) in &entries {
            buf.extend_from_slice(&first_chunk.to_be_bytes());
            buf.extend_from_slice(&samples_per_chunk.to_be_bytes());
            buf.extend_from_slice(&1u32.to_be_bytes()); // sample_description_index = 1
        }
    });
}

fn write_stsz(out: &mut Vec<u8>, sample_sizes: &[u32]) {
    write_full_box(out, b"stsz", 0, 0, |buf| {
        buf.extend_from_slice(&0u32.to_be_bytes()); // sample_size = 0 (variable per-sample sizes)
        buf.extend_from_slice(&(sample_sizes.len() as u32).to_be_bytes());
        for &size in sample_sizes {
            buf.extend_from_slice(&size.to_be_bytes());
        }
    });
}

fn write_chunk_offsets(
    out: &mut Vec<u8>,
    relative_offsets: &[u64],
    mdat_data_start: u64,
    use_co64: bool,
) {
    if use_co64 {
        write_full_box(out, b"co64", 0, 0, |buf| {
            buf.extend_from_slice(&(relative_offsets.len() as u32).to_be_bytes());
            for &rel in relative_offsets {
                buf.extend_from_slice(&mdat_data_start.saturating_add(rel).to_be_bytes());
            }
        });
    } else {
        write_full_box(out, b"stco", 0, 0, |buf| {
            buf.extend_from_slice(&(relative_offsets.len() as u32).to_be_bytes());
            for &rel in relative_offsets {
                let abs = mdat_data_start.saturating_add(rel) as u32;
                buf.extend_from_slice(&abs.to_be_bytes());
            }
        });
    }
}

fn write_video_trak(
    out: &mut Vec<u8>,
    video: &PreparedVideoTrack,
    creation_time: u64,
    mdat_data_start: u64,
    use_co64: bool,
) {
    write_box(out, b"trak", |buf| {
        write_tkhd(
            buf,
            creation_time,
            1,
            video.tkhd_duration_ticks,
            false,
            video.width,
            video.height,
        );
        if let Some(media_time) = video.initial_media_time_ticks {
            write_edts(buf, &[(video.tkhd_duration_ticks, media_time)]);
        }
        write_box(buf, b"mdia", |mdia| {
            write_mdhd(
                mdia,
                creation_time,
                VIDEO_TIMESCALE,
                video.media_duration_ticks,
            );
            write_hdlr(mdia, b"vide", "VideoHandler");
            write_box(mdia, b"minf", |minf| {
                // `vmhd`: version 0, flags = 1
                write_full_box(minf, b"vmhd", 0, 1, |vmhd| {
                    vmhd.extend_from_slice(&0u16.to_be_bytes()); // graphicsmode
                    vmhd.extend_from_slice(&[0u8; 6]); // opcolor[3]
                });
                write_dinf(minf);
                write_box(minf, b"stbl", |stbl| {
                    write_video_stsd(stbl, video);
                    write_stts(stbl, &video.stts_runs);
                    if let Some(ref ctts_runs) = video.ctts_runs {
                        write_ctts_v1(stbl, ctts_runs);
                    }
                    write_stss(stbl, &video.sync_samples_1based);
                    write_stsc(stbl, &video.chunk_sample_counts);
                    write_stsz(stbl, &video.sample_sizes);
                    write_chunk_offsets(
                        stbl,
                        &video.chunk_relative_offsets,
                        mdat_data_start,
                        use_co64,
                    );
                });
            });
        });
    });
}

fn write_video_stsd(out: &mut Vec<u8>, video: &PreparedVideoTrack) {
    write_full_box(out, b"stsd", 0, 0, |buf| {
        buf.extend_from_slice(&1u32.to_be_bytes()); // entry_count = 1
        let (entry_type, config_type, config_bytes): (&[u8; 4], &[u8; 4], &[u8]) =
            match &video.config {
                VideoSampleConfig::AvcC(bytes) => (b"avc1", b"avcC", bytes),
                VideoSampleConfig::HvcC(bytes) => (b"hvc1", b"hvcC", bytes),
            };
        write_box(buf, entry_type, |entry| {
            entry.extend_from_slice(&[0u8; 6]); // reserved
            entry.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
            entry.extend_from_slice(&0u16.to_be_bytes()); // pre_defined
            entry.extend_from_slice(&0u16.to_be_bytes()); // reserved
            entry.extend_from_slice(&[0u8; 12]); // pre_defined[3]
            entry.extend_from_slice(&(video.width as u16).to_be_bytes());
            entry.extend_from_slice(&(video.height as u16).to_be_bytes());
            entry.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // horizresolution = 72 dpi
            entry.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // vertresolution = 72 dpi
            entry.extend_from_slice(&0u32.to_be_bytes()); // reserved
            entry.extend_from_slice(&1u16.to_be_bytes()); // frame_count
            entry.extend_from_slice(&[0u8; 32]); // compressorname (empty Pascal string)
            entry.extend_from_slice(&0x0018u16.to_be_bytes()); // depth = 24
            entry.extend_from_slice(&(-1i16).to_be_bytes()); // pre_defined = -1
            write_box(entry, config_type, |cfg| {
                cfg.extend_from_slice(config_bytes);
            });
        });
    });
}

fn write_audio_trak(
    out: &mut Vec<u8>,
    audio: &PreparedAudioTrack,
    creation_time: u64,
    mdat_data_start: u64,
    use_co64: bool,
) {
    write_box(out, b"trak", |buf| {
        write_tkhd(
            buf,
            creation_time,
            audio.mp4_track_id,
            audio.tkhd_duration_ticks,
            true,
            0,
            0,
        );
        if audio.start_delay_movie_ticks > 0 {
            write_edts(
                buf,
                &[
                    (audio.start_delay_movie_ticks, -1),
                    (audio.media_duration_movie_ticks, 0),
                ],
            );
        }
        write_box(buf, b"mdia", |mdia| {
            write_mdhd(
                mdia,
                creation_time,
                audio.timescale,
                audio.media_duration_ticks,
            );
            write_hdlr(mdia, b"soun", audio.handler_name);
            write_box(mdia, b"minf", |minf| {
                // `smhd`: version 0, flags = 0
                write_full_box(minf, b"smhd", 0, 0, |smhd| {
                    smhd.extend_from_slice(&0i16.to_be_bytes()); // balance = center
                    smhd.extend_from_slice(&0u16.to_be_bytes()); // reserved
                });
                write_dinf(minf);
                write_box(minf, b"stbl", |stbl| {
                    write_audio_stsd(stbl, audio);
                    write_stts(stbl, &audio.stts_runs);
                    write_stsc(stbl, &audio.chunk_sample_counts);
                    write_stsz(stbl, &audio.sample_sizes);
                    write_chunk_offsets(
                        stbl,
                        &audio.chunk_relative_offsets,
                        mdat_data_start,
                        use_co64,
                    );
                });
            });
        });
    });
}

fn write_audio_stsd(out: &mut Vec<u8>, audio: &PreparedAudioTrack) {
    write_full_box(out, b"stsd", 0, 0, |buf| {
        buf.extend_from_slice(&1u32.to_be_bytes()); // entry_count = 1
        let entry_type: &[u8; 4] = match audio.config {
            AudioSampleConfig::AacEsds { .. } => b"mp4a",
            AudioSampleConfig::OpusDOps { .. } => b"Opus",
        };
        write_box(buf, entry_type, |entry| {
            entry.extend_from_slice(&[0u8; 6]); // reserved
            entry.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
            entry.extend_from_slice(&[0u8; 8]); // reserved[2]
            entry.extend_from_slice(&audio.channels.to_be_bytes()); // channelcount
            entry.extend_from_slice(&16u16.to_be_bytes()); // samplesize = 16
            entry.extend_from_slice(&0u16.to_be_bytes()); // pre_defined
            entry.extend_from_slice(&0u16.to_be_bytes()); // reserved
            entry.extend_from_slice(&(audio.entry_sample_rate << 16).to_be_bytes()); // 16.16 fixed point

            match &audio.config {
                AudioSampleConfig::AacEsds {
                    asc,
                    max_bitrate,
                    avg_bitrate,
                    buffer_size_db,
                } => {
                    write_esds(
                        entry,
                        audio.mp4_track_id as u16,
                        asc,
                        *buffer_size_db,
                        *max_bitrate,
                        *avg_bitrate,
                    );
                }
                AudioSampleConfig::OpusDOps { dops } => {
                    write_box(entry, b"dOps", |box_buf| {
                        box_buf.extend_from_slice(dops);
                    });
                }
            }
        });
    });
}

fn write_esds(
    out: &mut Vec<u8>,
    es_id: u16,
    asc: &[u8],
    buffer_size_db: u32,
    max_bitrate: u32,
    avg_bitrate: u32,
) {
    // Tag 0x05: DecoderSpecificInfo (AudioSpecificConfig)
    let mut dec_spec_info = Vec::with_capacity(2 + asc.len());
    write_mp4_descriptor(&mut dec_spec_info, 0x05, asc);

    // Tag 0x04: DecoderConfigDescriptor
    let mut dec_cfg_payload = Vec::with_capacity(13 + dec_spec_info.len());
    dec_cfg_payload.push(0x40); // objectTypeIndication = MPEG-4 Audio (ISO/IEC 14496-3)
    dec_cfg_payload.push(0x15); // streamType = 5 (AudioStream) << 2 | upStream(0) | reserved(1)
    let buf_db = buffer_size_db.to_be_bytes();
    dec_cfg_payload.extend_from_slice(&buf_db[1..4]); // 24-bit bufferSizeDB
    dec_cfg_payload.extend_from_slice(&max_bitrate.to_be_bytes());
    dec_cfg_payload.extend_from_slice(&avg_bitrate.to_be_bytes());
    dec_cfg_payload.extend_from_slice(&dec_spec_info);

    let mut dec_cfg = Vec::with_capacity(2 + dec_cfg_payload.len());
    write_mp4_descriptor(&mut dec_cfg, 0x04, &dec_cfg_payload);

    // Tag 0x06: SLConfigDescriptor (predefined = 2 for MP4)
    let mut sl_cfg = Vec::with_capacity(4);
    write_mp4_descriptor(&mut sl_cfg, 0x06, &[0x02]);

    // Tag 0x03: ES_Descriptor
    let mut es_payload = Vec::with_capacity(3 + dec_cfg.len() + sl_cfg.len());
    es_payload.extend_from_slice(&es_id.to_be_bytes()); // ES_ID
    es_payload.push(0x00); // flags
    es_payload.extend_from_slice(&dec_cfg);
    es_payload.extend_from_slice(&sl_cfg);

    write_full_box(out, b"esds", 0, 0, |buf| {
        write_mp4_descriptor(buf, 0x03, &es_payload);
    });
}

fn write_mp4_descriptor(out: &mut Vec<u8>, tag: u8, payload: &[u8]) {
    out.push(tag);
    // Base-128 variable-length descriptor size per ISO/IEC 14496-1 Section 8.3.3.
    let mut len = payload.len();
    let mut size_bytes = [0u8; 4];
    let mut count = 0usize;
    loop {
        size_bytes[count] = (len & 0x7F) as u8;
        len >>= 7;
        count += 1;
        if len == 0 || count == 4 {
            break;
        }
    }
    for i in (0..count).rev() {
        let b = if i > 0 {
            size_bytes[i] | 0x80
        } else {
            size_bytes[i]
        };
        out.push(b);
    }
    out.extend_from_slice(payload);
}
