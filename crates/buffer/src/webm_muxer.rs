//! Pure-Rust zero-dependency WebM (EBML / Matroska) muxer for AV1 (+ optional Opus) clips.
//!
//! Produces spec-compliant `.webm` files playable in Chromium, Firefox, Discord, VLC, and mpv:
//! - `EBML` header (`DocType = "webm"`, `DocTypeVersion = 4`, `DocTypeReadVersion = 2`)
//! - `Segment` containing:
//!   - `Info` (`TimecodeScale = 1 ms`, `Duration`, `MuxingApp`, `WritingApp`)
//!   - `Tracks` (`V_AV1` video + optional `A_OPUS` audio tracks)
//!   - `Cluster`s split on every video keyframe (or whenever relative timestamp exceeds `i16::MAX`)
//!   - `Cues` seek table indexing every keyframe cluster for instant seeking
//! - Atomic write via sibling `.part.webm` + rename.

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use cliprs_common::{AudioCodec, ClipError, Result, VideoCodec};
use tracing::warn;

use crate::mp4_muxer::MuxStats;
use crate::ring::{AudioTrackSnapshot, ClipSnapshot};

static NEXT_WEBM_SEQ: AtomicU64 = AtomicU64::new(1);

// EBML / Matroska Element IDs (already encoded with VINT marker bits).
const ID_EBML: u32 = 0x1A45_DFA3;
const ID_EBML_VERSION: u32 = 0x4286;
const ID_EBML_READ_VERSION: u32 = 0x42F7;
const ID_EBML_MAX_ID_LEN: u32 = 0x42F2;
const ID_EBML_MAX_SIZE_LEN: u32 = 0x42F3;
const ID_DOC_TYPE: u32 = 0x4282;
const ID_DOC_TYPE_VERSION: u32 = 0x4287;
const ID_DOC_TYPE_READ_VERSION: u32 = 0x4285;

const ID_SEGMENT: u32 = 0x1853_8067;
const ID_INFO: u32 = 0x1549_A966;
const ID_TIMECODE_SCALE: u32 = 0x002A_D7B1;
const ID_MUXING_APP: u32 = 0x4D80;
const ID_WRITING_APP: u32 = 0x5741;
const ID_DURATION: u32 = 0x4489;

const ID_TRACKS: u32 = 0x1654_AE6B;
const ID_TRACK_ENTRY: u32 = 0xAE;
const ID_TRACK_NUMBER: u32 = 0xD7;
const ID_TRACK_UID: u32 = 0x73C5;
const ID_TRACK_TYPE: u32 = 0x83;
const ID_TRACK_NAME: u32 = 0x536E;
const ID_CODEC_ID: u32 = 0x86;
const ID_CODEC_PRIVATE: u32 = 0x63A2;
const ID_CODEC_DELAY: u32 = 0x56AA;
const ID_SEEK_PRE_ROLL: u32 = 0x56BB;
const ID_VIDEO: u32 = 0xE0;
const ID_PIXEL_WIDTH: u32 = 0xB0;
const ID_PIXEL_HEIGHT: u32 = 0xBA;
const ID_AUDIO: u32 = 0xE1;
const ID_SAMPLING_FREQ: u32 = 0xB5;
const ID_CHANNELS: u32 = 0x9F;

const ID_CLUSTER: u32 = 0x1F43_B675;
const ID_CLUSTER_TIMECODE: u32 = 0xE7;
const ID_SIMPLE_BLOCK: u32 = 0xA3;

const ID_CUES: u32 = 0x1C53_BB6B;
const ID_CUE_POINT: u32 = 0xBB;
const ID_CUE_TIME: u32 = 0xB3;
const ID_CUE_TRACK_POSITIONS: u32 = 0xB7;
const ID_CUE_TRACK: u32 = 0xF7;
const ID_CUE_CLUSTER_POSITION: u32 = 0xF1;

/// Atomically mux a [`ClipSnapshot`] containing AV1 video (and optional Opus audio tracks)
/// to a spec-compliant `.webm` file at `output_path`.
pub fn write_webm_to_file(snapshot: &ClipSnapshot, output_path: &Path) -> Result<MuxStats> {
    if snapshot.video_codec != VideoCodec::Av1 {
        return Err(ClipError::Muxer(format!(
            "WebM muxer requires AV1 video codec, got {}",
            snapshot.video_codec
        )));
    }
    if snapshot.video_packets.is_empty() {
        return Err(ClipError::Muxer(
            "cannot mux WebM clip with zero video packets".to_string(),
        ));
    }
    cliprs_common::storage::check_export(output_path, snapshot.total_payload_bytes() as u64)?;
    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let opus_tracks: Vec<&AudioTrackSnapshot> = snapshot
        .audio_tracks
        .iter()
        .filter(|t| {
            if t.codec == AudioCodec::Opus && !t.packets.is_empty() {
                true
            } else {
                if !t.packets.is_empty() {
                    warn!(
                        track_id = t.track_id,
                        codec = %t.codec,
                        "skipping non-Opus audio track in WebM export (WebM only supports Opus/Vorbis audio)"
                    );
                }
                false
            }
        })
        .collect();

    let part_path = temp_part_webm_path(output_path);
    let write_res = (|| -> Result<Vec<u8>> {
        let mut out = BufWriter::with_capacity(256 * 1024, File::create(&part_path)?);
        let bytes = build_webm_bytes(snapshot, &opus_tracks)?;
        out.write_all(&bytes)?;
        out.flush()?;
        Ok(bytes)
    })();

    let stats = match write_res {
        Ok(encoded) => {
            let total_bytes = encoded.len() as u64;
            if let Err(err) = fs::rename(&part_path, output_path) {
                let _ = fs::remove_file(&part_path);
                return Err(err.into());
            }
            let video_keyframes = snapshot
                .video_packets
                .iter()
                .filter(|p| p.is_keyframe)
                .count();
            let audio_samples = opus_tracks.iter().map(|t| t.packets.len()).sum();
            MuxStats {
                bytes_written: total_bytes,
                video_samples: snapshot.video_packets.len(),
                video_keyframes,
                audio_tracks: opus_tracks.len(),
                audio_samples,
                duration_us: snapshot_duration_ms(snapshot) * 1000,
                fast_start: false,
                used_co64: false,
                ftyp_size: 0,
                moov_size: 0,
                mdat_offset: 0,
                mdat_size: 0,
            }
        }
        Err(err) => {
            let _ = fs::remove_file(&part_path);
            return Err(err);
        }
    };

    Ok(stats)
}

fn temp_part_webm_path(output: &Path) -> PathBuf {
    let seq = NEXT_WEBM_SEQ.fetch_add(1, Ordering::Relaxed);
    let stem = output
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "clip".to_string());
    output.with_file_name(format!(".{stem}.{}.{seq}.part.webm", std::process::id()))
}

fn snapshot_duration_ms(snapshot: &ClipSnapshot) -> u64 {
    let Some(first) = snapshot.video_packets.first() else {
        return 0;
    };
    let last = snapshot.video_packets.last().expect("non-empty");
    let end_us = last.pts_us.saturating_add(last.duration_us as i64);
    let span_us = end_us.saturating_sub(first.pts_us).max(0) as u64;
    span_us / 1000
}

fn build_webm_bytes(
    snapshot: &ClipSnapshot,
    opus_tracks: &[&AudioTrackSnapshot],
) -> Result<Vec<u8>> {
    // 1. EBML header.
    let mut ebml_body = Vec::with_capacity(64);
    push_uint(&mut ebml_body, ID_EBML_VERSION, 1);
    push_uint(&mut ebml_body, ID_EBML_READ_VERSION, 1);
    push_uint(&mut ebml_body, ID_EBML_MAX_ID_LEN, 4);
    push_uint(&mut ebml_body, ID_EBML_MAX_SIZE_LEN, 8);
    push_str(&mut ebml_body, ID_DOC_TYPE, "webm");
    push_uint(&mut ebml_body, ID_DOC_TYPE_VERSION, 4);
    push_uint(&mut ebml_body, ID_DOC_TYPE_READ_VERSION, 2);

    let mut file = Vec::with_capacity(
        snapshot
            .video_packets
            .iter()
            .map(|p| p.data.len() + 16)
            .sum::<usize>()
            + 4096,
    );
    push_master(&mut file, ID_EBML, &ebml_body);

    // 2. Segment body (Info, Tracks, Clusters, Cues).
    let mut segment = Vec::new();
    let origin_us = snapshot.video_packets[0].pts_us;
    let duration_ms = snapshot_duration_ms(snapshot) as f64;

    // 2a. Info
    let mut info = Vec::with_capacity(96);
    push_uint(&mut info, ID_TIMECODE_SCALE, 1_000_000); // 1 ms ticks
    push_str(&mut info, ID_MUXING_APP, "cliprs");
    push_str(&mut info, ID_WRITING_APP, "cliprs");
    push_float64(&mut info, ID_DURATION, duration_ms.max(1.0));
    push_master(&mut segment, ID_INFO, &info);

    // 2b. Tracks
    let mut tracks = Vec::new();
    {
        let mut video_meta = Vec::new();
        push_uint(&mut video_meta, ID_PIXEL_WIDTH, u64::from(snapshot.width));
        push_uint(&mut video_meta, ID_PIXEL_HEIGHT, u64::from(snapshot.height));

        let mut v_entry = Vec::new();
        push_uint(&mut v_entry, ID_TRACK_NUMBER, 1);
        push_uint(&mut v_entry, ID_TRACK_UID, 1);
        push_uint(&mut v_entry, ID_TRACK_TYPE, 1); // video
        push_str(&mut v_entry, ID_TRACK_NAME, "Video");
        push_str(&mut v_entry, ID_CODEC_ID, "V_AV1");
        if let Some(cfg) = &snapshot.video_codec_config {
            if !cfg.is_empty() {
                push_bytes(&mut v_entry, ID_CODEC_PRIVATE, cfg);
            }
        }
        push_master(&mut v_entry, ID_VIDEO, &video_meta);
        push_master(&mut tracks, ID_TRACK_ENTRY, &v_entry);
    }

    for (idx, track) in opus_tracks.iter().enumerate() {
        let track_num = (idx + 2) as u64;
        let mut a_meta = Vec::new();
        push_float64(&mut a_meta, ID_SAMPLING_FREQ, f64::from(track.sample_rate));
        push_uint(&mut a_meta, ID_CHANNELS, u64::from(track.channels));

        let mut a_entry = Vec::new();
        push_uint(&mut a_entry, ID_TRACK_NUMBER, track_num);
        push_uint(&mut a_entry, ID_TRACK_UID, track_num);
        push_uint(&mut a_entry, ID_TRACK_TYPE, 2); // audio
        push_str(&mut a_entry, ID_TRACK_NAME, track.kind.label());
        push_str(&mut a_entry, ID_CODEC_ID, "A_OPUS");
        push_uint(
            &mut a_entry,
            ID_CODEC_DELAY,
            opus_codec_delay_ns(track.audio_specific_config.as_deref()),
        );
        push_uint(&mut a_entry, ID_SEEK_PRE_ROLL, 80_000_000);
        if let Some(cfg) = &track.audio_specific_config {
            if !cfg.is_empty() {
                push_bytes(&mut a_entry, ID_CODEC_PRIVATE, cfg);
            }
        }
        push_master(&mut a_entry, ID_AUDIO, &a_meta);
        push_master(&mut tracks, ID_TRACK_ENTRY, &a_entry);
    }
    push_master(&mut segment, ID_TRACKS, &tracks);

    // 2c. Gather video + audio blocks sorted by presentation timestamp.
    struct BlockItem<'a> {
        pts_ms: i64,
        track_num: u8,
        is_keyframe: bool,
        data: &'a [u8],
    }

    let mut items: Vec<BlockItem<'_>> = Vec::with_capacity(
        snapshot.video_packets.len() + opus_tracks.iter().map(|t| t.packets.len()).sum::<usize>(),
    );
    for pkt in &snapshot.video_packets {
        let pts_ms = pkt.pts_us.saturating_sub(origin_us).max(0) / 1000;
        items.push(BlockItem {
            pts_ms,
            track_num: 1,
            is_keyframe: pkt.is_keyframe,
            data: &pkt.data,
        });
    }
    for (idx, track) in opus_tracks.iter().enumerate() {
        let track_num = (idx + 2) as u8;
        for pkt in &track.packets {
            let pts_ms = pkt.pts_us.saturating_sub(origin_us).max(0) / 1000;
            items.push(BlockItem {
                pts_ms,
                track_num,
                is_keyframe: true,
                data: &pkt.data,
            });
        }
    }
    items.sort_by_key(|item| (item.pts_ms, item.track_num));

    // 2d. Emit Clusters (new Cluster on each video keyframe or rel_ms > i16::MAX).
    let mut cues: Vec<(u64, u64)> = Vec::new(); // (cue_time_ms, cluster_offset_in_segment)
    let mut cur_cluster_start_ms: Option<i64> = None;
    let mut cur_cluster_body: Vec<u8> = Vec::new();
    let mut cur_cluster_has_keyframe = false;

    let flush_cluster = |segment: &mut Vec<u8>,
                         cues: &mut Vec<(u64, u64)>,
                         start_ms: Option<i64>,
                         body: &mut Vec<u8>,
                         has_kf: bool| {
        let Some(tc) = start_ms else {
            return;
        };
        if body.is_empty() {
            return;
        }
        let cluster_pos = segment.len() as u64;
        if has_kf {
            cues.push((tc.max(0) as u64, cluster_pos));
        }
        push_master(segment, ID_CLUSTER, body);
        body.clear();
    };

    for item in items {
        let start_new = match cur_cluster_start_ms {
            None => true,
            Some(tc) => {
                (item.track_num == 1 && item.is_keyframe)
                    || item.pts_ms.saturating_sub(tc) > i64::from(i16::MAX)
            }
        };
        if start_new {
            flush_cluster(
                &mut segment,
                &mut cues,
                cur_cluster_start_ms,
                &mut cur_cluster_body,
                cur_cluster_has_keyframe,
            );
            cur_cluster_start_ms = Some(item.pts_ms);
            cur_cluster_has_keyframe = false;
            push_uint(
                &mut cur_cluster_body,
                ID_CLUSTER_TIMECODE,
                item.pts_ms.max(0) as u64,
            );
        }
        if item.track_num == 1 && item.is_keyframe {
            cur_cluster_has_keyframe = true;
        }
        let tc = cur_cluster_start_ms.unwrap_or(0);
        let rel = (item.pts_ms - tc).clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16;
        push_simple_block(
            &mut cur_cluster_body,
            item.track_num,
            rel,
            item.is_keyframe,
            item.data,
        );
    }
    flush_cluster(
        &mut segment,
        &mut cues,
        cur_cluster_start_ms,
        &mut cur_cluster_body,
        cur_cluster_has_keyframe,
    );

    // 2e. Cues
    if !cues.is_empty() {
        let mut cues_body = Vec::new();
        for (cue_time, cluster_pos) in cues {
            let mut pos_body = Vec::with_capacity(24);
            push_uint(&mut pos_body, ID_CUE_TRACK, 1);
            push_uint(&mut pos_body, ID_CUE_CLUSTER_POSITION, cluster_pos);

            let mut pt_body = Vec::with_capacity(40);
            push_uint(&mut pt_body, ID_CUE_TIME, cue_time);
            push_master(&mut pt_body, ID_CUE_TRACK_POSITIONS, &pos_body);
            push_master(&mut cues_body, ID_CUE_POINT, &pt_body);
        }
        push_master(&mut segment, ID_CUES, &cues_body);
    }

    push_master(&mut file, ID_SEGMENT, &segment);
    Ok(file)
}

fn push_id(out: &mut Vec<u8>, id: u32) {
    let bytes = id.to_be_bytes();
    let start = bytes.iter().position(|&b| b != 0).unwrap_or(3);
    out.extend_from_slice(&bytes[start..]);
}

fn push_vint_size(out: &mut Vec<u8>, size: u64) {
    if size < 0x7F {
        out.push(0x80 | size as u8);
    } else if size < 0x3FFF {
        out.push(0x40 | (size >> 8) as u8);
        out.push(size as u8);
    } else if size < 0x1F_FFFF {
        out.push(0x20 | (size >> 16) as u8);
        out.push((size >> 8) as u8);
        out.push(size as u8);
    } else if size < 0x0FFF_FFFF {
        out.push(0x10 | (size >> 24) as u8);
        out.push((size >> 16) as u8);
        out.push((size >> 8) as u8);
        out.push(size as u8);
    } else {
        out.push(0x01);
        let b = size.to_be_bytes();
        out.extend_from_slice(&b[1..]);
    }
}

fn push_master(out: &mut Vec<u8>, id: u32, body: &[u8]) {
    push_id(out, id);
    push_vint_size(out, body.len() as u64);
    out.extend_from_slice(body);
}

fn push_uint(out: &mut Vec<u8>, id: u32, val: u64) {
    let bytes = val.to_be_bytes();
    let start = bytes.iter().position(|&b| b != 0).unwrap_or(7);
    let slice = &bytes[start..];
    push_id(out, id);
    push_vint_size(out, slice.len() as u64);
    out.extend_from_slice(slice);
}

fn push_float64(out: &mut Vec<u8>, id: u32, val: f64) {
    push_id(out, id);
    push_vint_size(out, 8);
    out.extend_from_slice(&val.to_be_bytes());
}

fn push_str(out: &mut Vec<u8>, id: u32, s: &str) {
    push_bytes(out, id, s.as_bytes());
}

fn push_bytes(out: &mut Vec<u8>, id: u32, bytes: &[u8]) {
    push_id(out, id);
    push_vint_size(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

/// Derive Matroska `CodecDelay` (nanoseconds) from an `OpusHead` header's little-endian
/// `pre_skip` field at bytes `10..12` (in 48 kHz samples), defaulting to `6_500_000` ns
/// (RFC 7845 typical 312 samples @ 48 kHz).
fn opus_codec_delay_ns(audio_specific_config: Option<&[u8]>) -> u64 {
    if let Some(cfg) = audio_specific_config {
        if cfg.starts_with(b"OpusHead") && cfg.len() >= 12 {
            let pre_skip = u16::from_le_bytes([cfg[10], cfg[11]]) as u64;
            return pre_skip.saturating_mul(1_000_000_000) / 48_000;
        }
    }
    6_500_000
}

fn push_simple_block(
    out: &mut Vec<u8>,
    track_num: u8,
    rel_ms: i16,
    is_keyframe: bool,
    data: &[u8],
) {
    let flags = if is_keyframe { 0x80u8 } else { 0x00u8 };
    let block_len = (4 + data.len()) as u64;
    push_id(out, ID_SIMPLE_BLOCK);
    push_vint_size(out, block_len);
    out.push(0x80 | (track_num & 0x7F));
    out.extend_from_slice(&rel_ms.to_be_bytes());
    out.push(flags);
    out.extend_from_slice(data);
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use cliprs_common::EncodedVideoPacket;

    use super::*;

    #[test]
    fn writes_valid_ebml_webm_header_tracks_and_clusters() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("av1_test.webm");

        let snapshot = ClipSnapshot {
            origin_pts_us: 0,
            start_pts_us: 0,
            duration_us: 66_666,
            video_codec: VideoCodec::Av1,
            width: 320,
            height: 180,
            video_codec_config: None,
            video_packets: vec![
                EncodedVideoPacket {
                    pts_us: 0,
                    dts_us: 0,
                    duration_us: 33_333,
                    is_keyframe: true,
                    codec: VideoCodec::Av1,
                    width: 320,
                    height: 180,
                    data: Bytes::from_static(&[0x12, 0x00, 0x0A, 0x01]),
                    codec_config: None,
                },
                EncodedVideoPacket {
                    pts_us: 33_333,
                    dts_us: 33_333,
                    duration_us: 33_333,
                    is_keyframe: false,
                    codec: VideoCodec::Av1,
                    width: 320,
                    height: 180,
                    data: Bytes::from_static(&[0x32, 0x02, 0x00]),
                    codec_config: None,
                },
            ],
            audio_tracks: Vec::new(),
            game_tag: None,
        };

        let stats = write_webm_to_file(&snapshot, &path).expect("write webm");
        assert!(path.is_file());
        assert_eq!(stats.video_samples, 2);
        assert_eq!(stats.video_keyframes, 1);
        let raw = fs::read(&path).expect("read webm");
        assert_eq!(&raw[0..4], &[0x1A, 0x45, 0xDF, 0xA3]); // EBML magic
        assert!(raw.windows(4).any(|w| w == b"webm"));
        assert!(raw.windows(5).any(|w| w == b"V_AV1"));
    }

    #[test]
    fn opus_codec_delay_reads_pre_skip_from_opus_head() {
        // Default fallback when absent or malformed.
        assert_eq!(opus_codec_delay_ns(None), 6_500_000);
        assert_eq!(opus_codec_delay_ns(Some(b"Opus")), 6_500_000);

        // RFC 7845 OpusHead: magic (8) + version (1) + channels (1) + pre_skip LE u16 (2).
        let mut head = [0u8; 19];
        head[0..8].copy_from_slice(b"OpusHead");
        head[8] = 1;
        head[9] = 2;
        head[10..12].copy_from_slice(&384u16.to_le_bytes());
        assert_eq!(opus_codec_delay_ns(Some(&head)), 8_000_000);

        head[10..12].copy_from_slice(&312u16.to_le_bytes());
        assert_eq!(opus_codec_delay_ns(Some(&head)), 6_500_000);
    }
}
