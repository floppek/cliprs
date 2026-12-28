//! Pure-Rust ISO/IEC 14496-12 + 14496-15 ISO BMFF MP4 demuxer and clip prober.
//!
//! Zero external C or FFmpeg dependencies. Streams top-level boxes via seeking so only
//! the `moov` metadata table is read into memory — probing even multi-hundred-megabyte
//! clips completes in under a millisecond without loading `mdat` into RAM.
//!
//! Supported boxes:
//! `ftyp`, `moov`, `mvhd`, `trak`, `tkhd`, `edts`/`elst`, `mdia`, `mdhd`, `hdlr`, `minf`,
//! `stbl`, `stsd` (`avc1`/`avc3` + `avcC`, `hvc1`/`hev1` + `hvcC`, `mp4a` + `esds`,
//! `Opus` + `dOps`), `stts`, `ctts` (v0 & v1), `stss`, `stsc`, `stsz`, `stco`, `co64`,
//! and `mdat`.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use cliprs_common::{
    AudioCodec, AudioTrackInfo, AudioTrackKind, ClipError, ClipMetadata, Result, VideoCodec,
};
use serde::{Deserialize, Serialize};

/// Maximum `moov` box payload permitted in memory (128 MiB) to guard against malformed files.
const MAX_MOOV_BYTES: u64 = 128 * 1024 * 1024;
/// Maximum sample count per track accepted during table expansion (10 million samples ≈ 46 hours @ 60fps).
const MAX_SAMPLES_PER_TRACK: usize = 10_000_000;

/// Single parsed `elst` edit-list entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditListEntry {
    /// Duration of this edit segment in movie timescale ticks (`mvhd.timescale`).
    pub segment_duration: u64,
    /// Media start time in track timescale ticks (`-1` denotes an empty edit / start delay).
    pub media_time: i64,
    pub media_rate_integer: i16,
    pub media_rate_fraction: i16,
}

/// Exact location, timing, and sync metadata for a single demuxed media sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DemuxedSample {
    /// 0-based sample index within its track.
    pub index: usize,
    /// Absolute byte offset of the sample payload in the `.mp4` file.
    pub file_offset: u64,
    /// Sample payload size in bytes.
    pub size: u32,
    /// Movie-timeline presentation timestamp in microseconds (edit-list adjusted).
    pub pts_us: i64,
    /// Movie-timeline decode timestamp in microseconds (edit-list adjusted).
    pub dts_us: i64,
    /// Sample duration in microseconds.
    pub duration_us: u64,
    /// Raw track-timeline presentation timestamp in track timescale ticks (before edit list).
    pub pts_ticks: i64,
    /// Raw track-timeline decode timestamp in track timescale ticks (before edit list).
    pub dts_ticks: i64,
    /// Sample duration in track timescale ticks.
    pub duration_ticks: u32,
    /// `true` for sync / IDR keyframes (always `true` for audio samples).
    pub is_keyframe: bool,
}

/// Parsed video track metadata and complete sample table.
#[derive(Debug, Clone)]
pub struct DemuxedVideoTrack {
    pub mp4_track_id: u32,
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub timescale: u32,
    pub duration_ticks: u64,
    pub duration_secs: f64,
    pub fps: f64,
    /// Raw `avcC` (`AVCDecoderConfigurationRecord`) or `hvcC` (`HEVCDecoderConfigurationRecord`) payload.
    pub codec_config: Vec<u8>,
    /// NAL length prefix width in bytes specified by `avcC`/`hvcC` (typically `4`).
    pub nal_length_size: u8,
    pub samples: Vec<DemuxedSample>,
    /// 0-based indices into `samples` that are sync / IDR keyframes.
    pub keyframe_indices: Vec<usize>,
    pub edit_list: Vec<EditListEntry>,
}

/// Parsed audio track metadata and complete sample table.
#[derive(Debug, Clone)]
pub struct DemuxedAudioTrack {
    /// 1-based logical audio track ID (`1..=N`), matching [`AudioTrackInfo::track_id`].
    pub track_id: u8,
    /// Raw MP4 `tkhd.track_id` inside the container.
    pub mp4_track_id: u32,
    pub kind: AudioTrackKind,
    pub label: String,
    pub codec: AudioCodec,
    pub sample_rate: u32,
    pub channels: u16,
    pub timescale: u32,
    pub duration_ticks: u64,
    pub duration_secs: f64,
    /// Raw `AudioSpecificConfig` (AAC) or `dOps` payload (Opus).
    pub codec_config: Option<Vec<u8>>,
    pub samples: Vec<DemuxedSample>,
    pub edit_list: Vec<EditListEntry>,
}

impl DemuxedAudioTrack {
    /// Build a UI/library-friendly [`AudioTrackInfo`] descriptor for this track.
    pub fn to_track_info(&self) -> AudioTrackInfo {
        AudioTrackInfo {
            track_id: self.track_id,
            kind: self.kind,
            codec: self.codec,
            sample_rate: self.sample_rate,
            channels: self.channels,
            label: self.label.clone(),
        }
    }
}

/// Complete parsed ISO BMFF index of an `.mp4` clip (without holding `mdat` bytes in RAM).
#[derive(Debug, Clone)]
pub struct DemuxedMp4 {
    pub path: PathBuf,
    pub file_size: u64,
    pub major_brand: [u8; 4],
    pub movie_timescale: u32,
    pub movie_duration_ticks: u64,
    pub duration_secs: f64,
    /// `true` when `moov` appears before `mdat` (web/instant-playback fast-start layout).
    pub fast_start: bool,
    pub moov_offset: u64,
    pub mdat_offset: u64,
    pub video: DemuxedVideoTrack,
    pub audio_tracks: Vec<DemuxedAudioTrack>,
}

impl DemuxedMp4 {
    /// Build a lightweight [`ClipProbe`] summary suitable for the `egui` gallery and timeline.
    pub fn to_probe(&self) -> ClipProbe {
        let keyframe_timestamps_secs = self
            .video
            .keyframe_indices
            .iter()
            .filter_map(|&idx| self.video.samples.get(idx))
            .map(|s| s.pts_us as f64 / 1_000_000.0)
            .collect();

        let audio_tracks = self
            .audio_tracks
            .iter()
            .map(DemuxedAudioTrack::to_track_info)
            .collect();

        ClipProbe {
            duration_secs: self.duration_secs,
            width: self.video.width,
            height: self.video.height,
            fps: self.video.fps,
            video_codec: self.video.codec,
            keyframe_timestamps_secs,
            audio_tracks,
            size_bytes: self.file_size,
            fast_start: self.fast_start,
            video_sample_count: self.video.samples.len(),
        }
    }

    /// Read the exact raw payload bytes of `sample` from an already-opened reader positioned on this MP4.
    pub fn read_sample_bytes<R: Read + Seek>(
        &self,
        reader: &mut R,
        sample: &DemuxedSample,
    ) -> Result<Vec<u8>> {
        let end = sample
            .file_offset
            .checked_add(u64::from(sample.size))
            .ok_or_else(|| ClipError::Editor("sample byte offset overflow".to_string()))?;
        if end > self.file_size {
            return Err(ClipError::Editor(format!(
                "sample {} range {}..{} exceeds file size {}",
                sample.index, sample.file_offset, end, self.file_size
            )));
        }

        reader.seek(SeekFrom::Start(sample.file_offset))?;
        let mut buf = vec![0u8; sample.size as usize];
        reader.read_exact(&mut buf)?;
        Ok(buf)
    }
}

/// High-level clip probe summary returned by [`probe_clip`] for the clip library & timeline UI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClipProbe {
    pub duration_secs: f64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub video_codec: VideoCodec,
    pub keyframe_timestamps_secs: Vec<f64>,
    pub audio_tracks: Vec<AudioTrackInfo>,
    pub size_bytes: u64,
    pub fast_start: bool,
    pub video_sample_count: usize,
}

impl ClipProbe {
    /// Convert this probe result into a [`ClipMetadata`] entry for clip gallery indexing.
    pub fn to_clip_metadata(&self, path: &Path, game_tag: Option<String>) -> ClipMetadata {
        let filename = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "clip.mp4".to_string());

        let created_at_utc = fs::metadata(path)
            .ok()
            .and_then(|meta| meta.created().or_else(|_| meta.modified()).ok())
            .map(DateTime::<Utc>::from)
            .unwrap_or_else(Utc::now);

        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "clip".to_string());
        let id = format!("{stem}-{}", self.size_bytes);

        ClipMetadata {
            id,
            path: path.to_path_buf(),
            filename,
            created_at_utc,
            duration_secs: self.duration_secs,
            width: self.width,
            height: self.height,
            size_bytes: self.size_bytes,
            game_tag,
            audio_tracks: self.audio_tracks.clone(),
            thumbnail_path: None,
        }
    }
}

/// Detailed technical metadata for a single audio track (used by the Clip Information panel).
#[derive(Debug, Clone, PartialEq)]
pub struct AudioTrackTechnicalInfo {
    pub info: AudioTrackInfo,
    /// Average audio stream bitrate in bits per second when determinable from the container.
    pub avg_bitrate_bps: Option<u64>,
    pub duration_secs: f64,
    pub sample_count: usize,
}

/// Complete technical clip metadata returned by [`probe_clip_details`] for the Clip Information panel.
#[derive(Debug, Clone, PartialEq)]
pub struct ClipTechnicalInfo {
    /// Human-readable container name (e.g. `"MP4"` or `"WebM"`).
    pub container: String,
    /// Optional ISO BMFF `ftyp` major brand (e.g. `"isom"`), `None` for WebM.
    pub major_brand: Option<String>,
    pub video_codec: VideoCodec,
    pub duration_secs: f64,
    pub fps: f64,
    pub width: u32,
    pub height: u32,
    pub size_bytes: u64,
    /// Overall average container bitrate in bits per second (`size_bytes * 8 / duration_secs`).
    pub avg_bitrate_bps: Option<u64>,
    /// Average video elementary stream bitrate in bits per second when sample sizes are available.
    pub video_bitrate_bps: Option<u64>,
    pub fast_start: bool,
    pub video_sample_count: usize,
    pub audio_tracks: Vec<AudioTrackTechnicalInfo>,
}

/// Compute average bitrate in bits per second from byte count and duration.
pub(crate) fn compute_avg_bitrate_bps(bytes: u64, duration_secs: f64) -> Option<u64> {
    if bytes == 0 || !duration_secs.is_finite() || duration_secs <= 0.001 {
        return None;
    }
    let bps = (bytes as f64 * 8.0) / duration_secs;
    if bps.is_finite() && bps >= 1.0 {
        Some(bps.round() as u64)
    } else {
        None
    }
}

/// Return the video track's positive `elst` `media_time` offset in 100-ns (HNS) units, if any.
///
/// Windows Media Foundation's MPEG-4 Source Reader reports raw composition PTS values without
/// subtracting a leading `elst` `media_time` skip (common on B-frame H.264/HEVC clips where
/// `media_time` equals the initial reorder delay, e.g. `+66.7 ms` for 2 B-frames at 30 fps).
/// Accounting for this offset aligns MF timestamps and `SetCurrentPosition` seeks with
/// `demux.rs`, audio tracks, and `ffprobe`.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn video_elst_media_start_hns(path: &Path) -> i64 {
    if crate::webm_probe::is_webm_path(path) {
        return 0;
    }
    let Ok(mp4) = parse_mp4(path) else {
        return 0;
    };
    let (_, media_start_us) = compute_edit_list_shift_us(
        &mp4.video.edit_list,
        mp4.movie_timescale,
        mp4.video.timescale,
    );
    if media_start_us > 0 {
        media_start_us.saturating_mul(10)
    } else {
        0
    }
}

/// Probe an `.mp4` or `.webm` clip on disk using the pure-Rust demuxer (zero FFmpeg).
pub fn probe_clip(path: &Path) -> Result<ClipProbe> {
    if crate::webm_probe::is_webm_path(path) {
        return crate::webm_probe::probe_webm(path);
    }
    let demuxed = parse_mp4(path)?;
    Ok(demuxed.to_probe())
}

/// Probe detailed technical metadata (container, codec, bitrates, audio tracks) for an `.mp4`
/// or `.webm` clip without invoking FFmpeg.
pub fn probe_clip_details(path: &Path) -> Result<ClipTechnicalInfo> {
    if crate::webm_probe::is_webm_path(path) {
        return crate::webm_probe::probe_webm_details(path);
    }
    let demuxed = parse_mp4(path)?;
    let video_bytes: u64 = demuxed
        .video
        .samples
        .iter()
        .map(|s| u64::from(s.size))
        .sum();
    let audio_tracks = demuxed
        .audio_tracks
        .iter()
        .map(|t| {
            let track_bytes: u64 = t.samples.iter().map(|s| u64::from(s.size)).sum();
            let dur = if t.duration_secs > 0.0 {
                t.duration_secs
            } else {
                demuxed.duration_secs
            };
            AudioTrackTechnicalInfo {
                info: t.to_track_info(),
                avg_bitrate_bps: compute_avg_bitrate_bps(track_bytes, dur),
                duration_secs: dur,
                sample_count: t.samples.len(),
            }
        })
        .collect();
    let major_brand = {
        let s = String::from_utf8_lossy(&demuxed.major_brand)
            .trim()
            .to_string();
        if s.is_empty() {
            None
        } else {
            Some(s)
        }
    };

    Ok(ClipTechnicalInfo {
        container: "MP4".to_string(),
        major_brand,
        video_codec: demuxed.video.codec,
        duration_secs: demuxed.duration_secs,
        fps: demuxed.video.fps,
        width: demuxed.video.width,
        height: demuxed.video.height,
        size_bytes: demuxed.file_size,
        avg_bitrate_bps: compute_avg_bitrate_bps(demuxed.file_size, demuxed.duration_secs),
        video_bitrate_bps: compute_avg_bitrate_bps(video_bytes, demuxed.video.duration_secs),
        fast_start: demuxed.fast_start,
        video_sample_count: demuxed.video.samples.len(),
        audio_tracks,
    })
}

/// Parse an `.mp4` file on disk into a complete [`DemuxedMp4`] sample index.
pub fn parse_mp4(path: &Path) -> Result<DemuxedMp4> {
    let file = File::open(path)
        .map_err(|e| ClipError::Editor(format!("failed to open MP4 '{}': {e}", path.display())))?;
    let file_size = file.metadata()?.len();
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    parse_mp4_reader(&mut reader, file_size, path.to_path_buf())
}

/// Parse an `.mp4` stream from any `Read + Seek` source of known `file_size`.
pub fn parse_mp4_reader<R: Read + Seek>(
    reader: &mut R,
    file_size: u64,
    path: PathBuf,
) -> Result<DemuxedMp4> {
    if file_size < 16 {
        return Err(ClipError::Editor(format!(
            "file '{}' is too small ({file_size} bytes) to be a valid MP4",
            path.display()
        )));
    }

    reader.seek(SeekFrom::Start(0))?;

    let mut major_brand: Option<[u8; 4]> = None;
    let mut moov_bytes: Option<Vec<u8>> = None;
    let mut moov_offset: Option<u64> = None;
    let mut mdat_offset: Option<u64> = None;

    let mut pos = 0u64;
    while pos + 8 <= file_size {
        reader.seek(SeekFrom::Start(pos))?;
        let mut hdr = [0u8; 8];
        reader.read_exact(&mut hdr)?;
        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let box_type = [hdr[4], hdr[5], hdr[6], hdr[7]];

        let (box_size, header_len) = match size32 {
            0 => (file_size - pos, 8u64),
            1 => {
                if pos + 16 > file_size {
                    return Err(ClipError::Editor(
                        "truncated 64-bit top-level MP4 box header".to_string(),
                    ));
                }
                let mut ext = [0u8; 8];
                reader.read_exact(&mut ext)?;
                let large_size = u64::from_be_bytes(ext);
                if large_size < 16 {
                    return Err(ClipError::Editor(format!(
                        "invalid 64-bit box size {large_size}"
                    )));
                }
                (large_size, 16u64)
            }
            n => {
                if u64::from(n) < 8 {
                    return Err(ClipError::Editor(format!(
                        "invalid MP4 box size {n} at offset {pos}"
                    )));
                }
                (u64::from(n), 8u64)
            }
        };

        let box_end = pos
            .checked_add(box_size)
            .ok_or_else(|| ClipError::Editor("MP4 box size arithmetic overflow".to_string()))?;
        if box_end > file_size {
            return Err(ClipError::Editor(format!(
                "MP4 box {:?} at offset {pos} extends past EOF ({box_end} > {file_size})",
                String::from_utf8_lossy(&box_type)
            )));
        }

        let payload_len = box_size - header_len;
        match &box_type {
            b"ftyp" => {
                if payload_len >= 4 {
                    let mut brand = [0u8; 4];
                    reader.read_exact(&mut brand)?;
                    major_brand = Some(brand);
                }
            }
            b"moov" => {
                if payload_len > MAX_MOOV_BYTES {
                    return Err(ClipError::Editor(format!(
                        "MP4 moov box too large ({payload_len} bytes, limit {MAX_MOOV_BYTES})"
                    )));
                }
                let mut buf = vec![0u8; payload_len as usize];
                reader.read_exact(&mut buf)?;
                moov_offset = Some(pos);
                moov_bytes = Some(buf);
            }
            b"mdat" if mdat_offset.is_none() => {
                mdat_offset = Some(pos);
            }
            _ => {}
        }

        pos = box_end;
    }

    let major_brand = major_brand.ok_or_else(|| {
        ClipError::Editor(format!(
            "missing 'ftyp' box in '{}'; not a valid ISO BMFF MP4 file",
            path.display()
        ))
    })?;

    let moov_payload = moov_bytes
        .ok_or_else(|| ClipError::Editor(format!("missing 'moov' box in '{}'", path.display())))?;
    let moov_offset = moov_offset.unwrap_or(0);
    let mdat_offset = mdat_offset
        .ok_or_else(|| ClipError::Editor(format!("missing 'mdat' box in '{}'", path.display())))?;

    parse_moov(
        &moov_payload,
        file_size,
        path,
        major_brand,
        moov_offset,
        mdat_offset,
    )
}

// ============================================================================
// In-Memory Box Slice Parsing (`moov` and children)
// ============================================================================

struct BoxSlice<'a> {
    box_type: [u8; 4],
    payload: &'a [u8],
}

fn iter_child_boxes(data: &[u8]) -> Result<Vec<BoxSlice<'_>>> {
    let mut boxes = Vec::new();
    let mut pos = 0usize;
    while pos + 8 <= data.len() {
        let size32 = read_u32_be(data, pos)?;
        let box_type = [data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]];

        let (box_size, header_len) = match size32 {
            0 => (data.len() - pos, 8usize),
            1 => {
                if pos + 16 > data.len() {
                    return Err(ClipError::Editor(
                        "truncated 64-bit child MP4 box header".to_string(),
                    ));
                }
                let large = read_u64_be(data, pos + 8)?;
                let sz = usize::try_from(large).map_err(|_| {
                    ClipError::Editor(
                        "64-bit child box size exceeds addressable memory".to_string(),
                    )
                })?;
                if sz < 16 {
                    return Err(ClipError::Editor(format!(
                        "invalid 64-bit child box size {sz}"
                    )));
                }
                (sz, 16usize)
            }
            n => {
                let sz = n as usize;
                if sz < 8 {
                    return Err(ClipError::Editor(format!(
                        "invalid child MP4 box size {sz}"
                    )));
                }
                (sz, 8usize)
            }
        };

        let box_end = pos
            .checked_add(box_size)
            .ok_or_else(|| ClipError::Editor("child MP4 box size overflow".to_string()))?;
        if box_end > data.len() {
            return Err(ClipError::Editor(format!(
                "child box {:?} overflows parent container ({box_end} > {})",
                String::from_utf8_lossy(&box_type),
                data.len()
            )));
        }

        let mut payload_start = pos + header_len;
        if &box_type == b"uuid" {
            payload_start = payload_start.saturating_add(16).min(box_end);
        }

        boxes.push(BoxSlice {
            box_type,
            payload: &data[payload_start..box_end],
        });
        pos = box_end;
    }
    Ok(boxes)
}

fn parse_moov(
    moov_payload: &[u8],
    file_size: u64,
    path: PathBuf,
    major_brand: [u8; 4],
    moov_offset: u64,
    mdat_offset: u64,
) -> Result<DemuxedMp4> {
    let children = iter_child_boxes(moov_payload)?;

    let mut movie_timescale = 0u32;
    let mut movie_duration_ticks = 0u64;
    let mut trak_payloads = Vec::new();

    for child in children {
        match &child.box_type {
            b"mvhd" => {
                let (ts, dur) = parse_mvhd(child.payload)?;
                movie_timescale = ts;
                movie_duration_ticks = dur;
            }
            b"trak" => {
                trak_payloads.push(child.payload);
            }
            _ => {}
        }
    }

    if movie_timescale == 0 {
        return Err(ClipError::Editor(
            "missing or invalid 'mvhd' box (timescale == 0)".to_string(),
        ));
    }

    let mut video_track: Option<DemuxedVideoTrack> = None;
    let mut audio_tracks: Vec<DemuxedAudioTrack> = Vec::new();

    for trak_payload in trak_payloads {
        match parse_trak(trak_payload, movie_timescale, file_size, audio_tracks.len())? {
            ParsedTrack::Video(v) => {
                if video_track.is_none() {
                    video_track = Some(v);
                }
            }
            ParsedTrack::Audio(a) => {
                audio_tracks.push(a);
            }
            ParsedTrack::Ignored => {}
        }
    }

    let video = video_track.ok_or_else(|| {
        ClipError::Editor(format!(
            "no supported video track (H.264/HEVC) found in '{}'",
            path.display()
        ))
    })?;

    let mvhd_duration_secs = movie_duration_ticks as f64 / f64::from(movie_timescale);
    let duration_secs = if mvhd_duration_secs > 0.0 {
        mvhd_duration_secs.max(video.duration_secs)
    } else {
        video.duration_secs
    };

    Ok(DemuxedMp4 {
        path,
        file_size,
        major_brand,
        movie_timescale,
        movie_duration_ticks,
        duration_secs,
        fast_start: moov_offset < mdat_offset,
        moov_offset,
        mdat_offset,
        video,
        audio_tracks,
    })
}

fn parse_mvhd(data: &[u8]) -> Result<(u32, u64)> {
    if data.len() < 4 {
        return Err(ClipError::Editor("truncated 'mvhd' box".to_string()));
    }
    let version = data[0];
    match version {
        0 => {
            if data.len() < 20 {
                return Err(ClipError::Editor("truncated 'mvhd' v0 box".to_string()));
            }
            let timescale = read_u32_be(data, 12)?;
            let duration = u64::from(read_u32_be(data, 16)?);
            Ok((timescale, duration))
        }
        1 => {
            if data.len() < 32 {
                return Err(ClipError::Editor("truncated 'mvhd' v1 box".to_string()));
            }
            let timescale = read_u32_be(data, 20)?;
            let duration = read_u64_be(data, 24)?;
            Ok((timescale, duration))
        }
        v => Err(ClipError::Editor(format!("unsupported 'mvhd' version {v}"))),
    }
}

enum ParsedTrack {
    Video(DemuxedVideoTrack),
    Audio(DemuxedAudioTrack),
    Ignored,
}

#[derive(Debug, Default)]
struct ParsedTkhd {
    track_id: u32,
    width: u32,
    height: u32,
}

#[derive(Debug, Default)]
struct ParsedMdhd {
    timescale: u32,
    duration_ticks: u64,
}

#[derive(Debug, Default)]
struct ParsedHdlr {
    handler_type: [u8; 4],
    name: String,
}

#[derive(Debug)]
enum ParsedStsd {
    Video {
        codec: VideoCodec,
        width: u32,
        height: u32,
        codec_config: Vec<u8>,
        nal_length_size: u8,
    },
    Audio {
        codec: AudioCodec,
        sample_rate: u32,
        channels: u16,
        codec_config: Option<Vec<u8>>,
    },
    Unsupported,
}

#[derive(Debug, Clone, Copy)]
struct StscEntry {
    first_chunk: u32,
    samples_per_chunk: u32,
}

#[derive(Debug, Default)]
struct ParsedStbl {
    stsd: Option<ParsedStsd>,
    stts: Vec<(u32, u32)>,
    ctts: Option<Vec<(u32, i64)>>,
    stss: Option<Vec<u32>>,
    stsc: Vec<StscEntry>,
    uniform_sample_size: u32,
    sample_count: usize,
    variable_sample_sizes: Vec<u32>,
    chunk_offsets: Vec<u64>,
}

fn parse_trak(
    trak_payload: &[u8],
    movie_timescale: u32,
    file_size: u64,
    existing_audio_count: usize,
) -> Result<ParsedTrack> {
    let mut tkhd: Option<ParsedTkhd> = None;
    let mut edit_list: Vec<EditListEntry> = Vec::new();
    let mut mdhd: Option<ParsedMdhd> = None;
    let mut hdlr: Option<ParsedHdlr> = None;
    let mut stbl: Option<ParsedStbl> = None;

    for child in iter_child_boxes(trak_payload)? {
        match &child.box_type {
            b"tkhd" => {
                tkhd = Some(parse_tkhd(child.payload)?);
            }
            b"edts" => {
                for edts_child in iter_child_boxes(child.payload)? {
                    if &edts_child.box_type == b"elst" {
                        edit_list = parse_elst(edts_child.payload)?;
                    }
                }
            }
            b"mdia" => {
                for mdia_child in iter_child_boxes(child.payload)? {
                    match &mdia_child.box_type {
                        b"mdhd" => mdhd = Some(parse_mdhd(mdia_child.payload)?),
                        b"hdlr" => hdlr = Some(parse_hdlr(mdia_child.payload)?),
                        b"minf" => {
                            for minf_child in iter_child_boxes(mdia_child.payload)? {
                                if &minf_child.box_type == b"stbl" {
                                    stbl = Some(parse_stbl(minf_child.payload)?);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    let Some(hdlr) = hdlr else {
        return Ok(ParsedTrack::Ignored);
    };
    if &hdlr.handler_type != b"vide" && &hdlr.handler_type != b"soun" {
        return Ok(ParsedTrack::Ignored);
    }

    let tkhd = tkhd.ok_or_else(|| ClipError::Editor("track missing 'tkhd' box".to_string()))?;
    let mdhd = mdhd.ok_or_else(|| ClipError::Editor("track missing 'mdhd' box".to_string()))?;
    let stbl = stbl.ok_or_else(|| ClipError::Editor("track missing 'stbl' box".to_string()))?;

    if mdhd.timescale == 0 {
        return Err(ClipError::Editor(format!(
            "track {} has zero media timescale",
            tkhd.track_id
        )));
    }

    let is_video = &hdlr.handler_type == b"vide";
    let (samples, keyframe_indices, total_ticks) = build_track_samples(
        &stbl,
        mdhd.timescale,
        movie_timescale,
        &edit_list,
        is_video,
        file_size,
    )?;

    if samples.is_empty() {
        return Ok(ParsedTrack::Ignored);
    }

    let duration_ticks = if total_ticks > 0 {
        total_ticks
    } else {
        mdhd.duration_ticks
    };
    let duration_secs = duration_ticks as f64 / f64::from(mdhd.timescale);

    match stbl.stsd {
        Some(ParsedStsd::Video {
            codec,
            width,
            height,
            codec_config,
            nal_length_size,
        }) if is_video => {
            let final_width = if width > 0 { width } else { tkhd.width };
            let final_height = if height > 0 { height } else { tkhd.height };
            let fps = compute_video_fps(&samples, mdhd.timescale, duration_secs);

            Ok(ParsedTrack::Video(DemuxedVideoTrack {
                mp4_track_id: tkhd.track_id,
                codec,
                width: final_width,
                height: final_height,
                timescale: mdhd.timescale,
                duration_ticks,
                duration_secs,
                fps,
                codec_config,
                nal_length_size,
                samples,
                keyframe_indices,
                edit_list,
            }))
        }
        Some(ParsedStsd::Audio {
            codec,
            sample_rate,
            channels,
            codec_config,
        }) if !is_video => {
            let track_id = u8::try_from(existing_audio_count + 1).map_err(|_| {
                ClipError::Editor("MP4 exceeds 255 supported audio tracks".to_string())
            })?;
            let kind = infer_audio_track_kind(&hdlr.name, existing_audio_count);
            let label = normalize_audio_label(&hdlr.name, kind);
            let final_sample_rate = if sample_rate > 0 {
                sample_rate
            } else {
                mdhd.timescale
            };
            let final_channels = if channels > 0 { channels } else { 2 };

            Ok(ParsedTrack::Audio(DemuxedAudioTrack {
                track_id,
                mp4_track_id: tkhd.track_id,
                kind,
                label,
                codec,
                sample_rate: final_sample_rate,
                channels: final_channels,
                timescale: mdhd.timescale,
                duration_ticks,
                duration_secs,
                codec_config,
                samples,
                edit_list,
            }))
        }
        _ => Ok(ParsedTrack::Ignored),
    }
}

fn parse_tkhd(data: &[u8]) -> Result<ParsedTkhd> {
    if data.len() < 4 {
        return Err(ClipError::Editor("truncated 'tkhd' box".to_string()));
    }
    let version = data[0];
    let (track_id, width_off, height_off) = match version {
        0 => {
            if data.len() < 84 {
                return Err(ClipError::Editor("truncated 'tkhd' v0 box".to_string()));
            }
            (read_u32_be(data, 12)?, 76usize, 80usize)
        }
        1 => {
            if data.len() < 96 {
                return Err(ClipError::Editor("truncated 'tkhd' v1 box".to_string()));
            }
            (read_u32_be(data, 20)?, 88usize, 92usize)
        }
        v => return Err(ClipError::Editor(format!("unsupported 'tkhd' version {v}"))),
    };
    let width = read_u32_be(data, width_off)? >> 16;
    let height = read_u32_be(data, height_off)? >> 16;
    Ok(ParsedTkhd {
        track_id,
        width,
        height,
    })
}

fn parse_elst(data: &[u8]) -> Result<Vec<EditListEntry>> {
    if data.len() < 8 {
        return Err(ClipError::Editor("truncated 'elst' box".to_string()));
    }
    let version = data[0];
    let count = read_u32_be(data, 4)? as usize;
    let entry_size = match version {
        0 => 12usize,
        1 => 20usize,
        v => return Err(ClipError::Editor(format!("unsupported 'elst' version {v}"))),
    };
    let required = 8usize
        .checked_add(
            count
                .checked_mul(entry_size)
                .ok_or_else(|| ClipError::Editor("elst entry count overflow".to_string()))?,
        )
        .ok_or_else(|| ClipError::Editor("elst size overflow".to_string()))?;
    if data.len() < required {
        return Err(ClipError::Editor("truncated 'elst' entries".to_string()));
    }

    let mut entries = Vec::with_capacity(count.min(64));
    let mut off = 8usize;
    for _ in 0..count {
        let (segment_duration, media_time, rate_int, rate_frac) = if version == 0 {
            let dur = u64::from(read_u32_be(data, off)?);
            let mt = i64::from(read_i32_be(data, off + 4)?);
            let ri = read_i16_be(data, off + 8)?;
            let rf = read_i16_be(data, off + 10)?;
            off += 12;
            (dur, mt, ri, rf)
        } else {
            let dur = read_u64_be(data, off)?;
            let mt = read_i64_be(data, off + 8)?;
            let ri = read_i16_be(data, off + 16)?;
            let rf = read_i16_be(data, off + 18)?;
            off += 20;
            (dur, mt, ri, rf)
        };
        entries.push(EditListEntry {
            segment_duration,
            media_time,
            media_rate_integer: rate_int,
            media_rate_fraction: rate_frac,
        });
    }
    Ok(entries)
}

fn parse_mdhd(data: &[u8]) -> Result<ParsedMdhd> {
    if data.len() < 4 {
        return Err(ClipError::Editor("truncated 'mdhd' box".to_string()));
    }
    let version = data[0];
    match version {
        0 => {
            if data.len() < 20 {
                return Err(ClipError::Editor("truncated 'mdhd' v0 box".to_string()));
            }
            Ok(ParsedMdhd {
                timescale: read_u32_be(data, 12)?,
                duration_ticks: u64::from(read_u32_be(data, 16)?),
            })
        }
        1 => {
            if data.len() < 32 {
                return Err(ClipError::Editor("truncated 'mdhd' v1 box".to_string()));
            }
            Ok(ParsedMdhd {
                timescale: read_u32_be(data, 20)?,
                duration_ticks: read_u64_be(data, 24)?,
            })
        }
        v => Err(ClipError::Editor(format!("unsupported 'mdhd' version {v}"))),
    }
}

fn parse_hdlr(data: &[u8]) -> Result<ParsedHdlr> {
    if data.len() < 24 {
        return Err(ClipError::Editor("truncated 'hdlr' box".to_string()));
    }
    let handler_type = [data[8], data[9], data[10], data[11]];
    let raw_name = &data[24..];
    let name = decode_hdlr_name(raw_name);
    Ok(ParsedHdlr { handler_type, name })
}

fn decode_hdlr_name(raw: &[u8]) -> String {
    if raw.is_empty() {
        return String::new();
    }
    // QuickTime Pascal-string convention (1-byte length prefix followed by ASCII/UTF-8 bytes).
    if raw[0] < 0x20 && usize::from(raw[0]) == raw.len() - 1 {
        return String::from_utf8_lossy(&raw[1..]).trim().to_string();
    }
    // Standard ISO BMFF null-terminated UTF-8 string.
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    String::from_utf8_lossy(&raw[..end]).trim().to_string()
}

fn parse_stbl(stbl_payload: &[u8]) -> Result<ParsedStbl> {
    let mut out = ParsedStbl::default();
    for child in iter_child_boxes(stbl_payload)? {
        match &child.box_type {
            b"stsd" => out.stsd = Some(parse_stsd(child.payload)?),
            b"stts" => out.stts = parse_stts(child.payload)?,
            b"ctts" => out.ctts = Some(parse_ctts(child.payload)?),
            b"stss" => out.stss = Some(parse_stss(child.payload)?),
            b"stsc" => out.stsc = parse_stsc(child.payload)?,
            b"stsz" => {
                let (uniform, count, sizes) = parse_stsz(child.payload)?;
                out.uniform_sample_size = uniform;
                out.sample_count = count;
                out.variable_sample_sizes = sizes;
            }
            b"stco" => out.chunk_offsets = parse_stco(child.payload)?,
            b"co64" => out.chunk_offsets = parse_co64(child.payload)?,
            _ => {}
        }
    }
    Ok(out)
}

fn parse_stsd(data: &[u8]) -> Result<ParsedStsd> {
    if data.len() < 8 {
        return Err(ClipError::Editor("truncated 'stsd' box".to_string()));
    }
    let entry_count = read_u32_be(data, 4)?;
    if entry_count == 0 {
        return Ok(ParsedStsd::Unsupported);
    }

    for entry in iter_child_boxes(&data[8..])? {
        match &entry.box_type {
            b"avc1" | b"avc3" => {
                return parse_video_sample_entry(entry.payload, VideoCodec::H264);
            }
            b"hvc1" | b"hev1" => {
                return parse_video_sample_entry(entry.payload, VideoCodec::Hevc);
            }
            b"mp4a" => {
                return parse_mp4a_sample_entry(entry.payload);
            }
            b"Opus" => {
                return parse_opus_sample_entry(entry.payload);
            }
            _ => {}
        }
    }

    Ok(ParsedStsd::Unsupported)
}

fn parse_video_sample_entry(data: &[u8], codec: VideoCodec) -> Result<ParsedStsd> {
    if data.len() < 78 {
        return Err(ClipError::Editor(
            "truncated VisualSampleEntry in 'stsd'".to_string(),
        ));
    }
    let width = u32::from(read_u16_be(data, 24)?);
    let height = u32::from(read_u16_be(data, 26)?);

    let mut codec_config = Vec::new();
    let mut nal_length_size = 4u8;

    for child in iter_child_boxes(&data[78..])? {
        match (codec, &child.box_type) {
            (VideoCodec::H264, b"avcC") => {
                if child.payload.len() < 7 {
                    return Err(ClipError::Editor("truncated 'avcC' box".to_string()));
                }
                nal_length_size = (child.payload[4] & 0x03) + 1;
                codec_config = child.payload.to_vec();
            }
            (VideoCodec::Hevc, b"hvcC") => {
                if child.payload.len() < 23 {
                    return Err(ClipError::Editor("truncated 'hvcC' box".to_string()));
                }
                nal_length_size = (child.payload[21] & 0x03) + 1;
                codec_config = child.payload.to_vec();
            }
            _ => {}
        }
    }

    if codec_config.is_empty() {
        return Err(ClipError::Editor(format!(
            "video track ({codec}) missing decoder configuration box (avcC/hvcC)"
        )));
    }

    Ok(ParsedStsd::Video {
        codec,
        width,
        height,
        codec_config,
        nal_length_size,
    })
}

fn parse_mp4a_sample_entry(data: &[u8]) -> Result<ParsedStsd> {
    if data.len() < 28 {
        return Err(ClipError::Editor(
            "truncated 'mp4a' AudioSampleEntry in 'stsd'".to_string(),
        ));
    }
    let version = read_u16_be(data, 8)?;
    let mut channels = read_u16_be(data, 16)?;
    let mut sample_rate = u32::from(read_u16_be(data, 24)?);

    let child_offset = match version {
        0 => 28usize,
        1 => 44usize,
        2 => {
            if data.len() >= 64 {
                let sr_f64 = f64::from_bits(read_u64_be(data, 32)?);
                if sr_f64.is_finite() && sr_f64 > 0.0 {
                    sample_rate = sr_f64.round() as u32;
                }
                channels = read_u32_be(data, 40)? as u16;
            }
            64usize
        }
        _ => 28usize,
    };

    let mut asc: Option<Vec<u8>> = None;
    if child_offset < data.len() {
        asc = find_esds_asc(&data[child_offset..])?;
    }

    if let Some(ref cfg) = asc {
        if let Some((asc_sr, asc_ch)) = parse_aac_audio_specific_config(cfg) {
            if asc_sr > 0 {
                sample_rate = asc_sr;
            }
            if asc_ch > 0 {
                channels = asc_ch;
            }
        }
    }

    Ok(ParsedStsd::Audio {
        codec: AudioCodec::Aac,
        sample_rate,
        channels,
        codec_config: asc,
    })
}

fn find_esds_asc(children_bytes: &[u8]) -> Result<Option<Vec<u8>>> {
    for child in iter_child_boxes(children_bytes)? {
        match &child.box_type {
            b"esds" => {
                if child.payload.len() >= 4 {
                    return Ok(parse_esds_asc(&child.payload[4..]));
                }
            }
            b"wave" => {
                // QuickTime sometimes wraps `esds` inside a `wave` box.
                if let Some(asc) = find_esds_asc(child.payload)? {
                    return Ok(Some(asc));
                }
            }
            _ => {}
        }
    }
    Ok(None)
}

/// Extract ISO 14496-3 `AudioSpecificConfig` (tag `0x05`) from an `esds` descriptor tree.
fn parse_esds_asc(mut data: &[u8]) -> Option<Vec<u8>> {
    while !data.is_empty() {
        let (tag, payload, rest) = read_mp4_descriptor(data)?;
        match tag {
            0x03 => {
                // ES_Descriptor: ES_ID(2) + flags(1) + optional fields + child descriptors
                if payload.len() < 3 {
                    return None;
                }
                let flags = payload[2];
                let mut pos = 3usize;
                if (flags & 0x80) != 0 {
                    // streamDependenceFlag: dependsOn_ES_ID(2)
                    pos = pos.checked_add(2)?;
                }
                if (flags & 0x40) != 0 {
                    // URL_Flag: URLlength(1) + URLstring
                    let url_len = *payload.get(pos)? as usize;
                    pos = pos.checked_add(1 + url_len)?;
                }
                if (flags & 0x20) != 0 {
                    // OCRstreamFlag: OCR_ES_Id(2)
                    pos = pos.checked_add(2)?;
                }
                if pos <= payload.len() {
                    if let Some(found) = parse_esds_asc(&payload[pos..]) {
                        return Some(found);
                    }
                }
            }
            0x04 => {
                // DecoderConfigDescriptor: 13-byte fixed header + child descriptors
                if payload.len() > 13 {
                    if let Some(found) = parse_esds_asc(&payload[13..]) {
                        return Some(found);
                    }
                }
            }
            // DecoderSpecificInfo = AudioSpecificConfig
            0x05 if !payload.is_empty() => {
                return Some(payload.to_vec());
            }
            _ => {}
        }
        data = rest;
    }
    None
}

fn read_mp4_descriptor(data: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let tag = *data.first()?;
    let mut pos = 1usize;
    let mut size = 0usize;
    for _ in 0..4 {
        let b = *data.get(pos)?;
        pos += 1;
        size = (size << 7) | usize::from(b & 0x7F);
        if (b & 0x80) == 0 {
            break;
        }
    }
    let end = pos.checked_add(size)?;
    if end > data.len() {
        return None;
    }
    Some((tag, &data[pos..end], &data[end..]))
}

/// Decode `(sample_rate, channels)` from an ISO/IEC 14496-3 `AudioSpecificConfig`.
fn parse_aac_audio_specific_config(asc: &[u8]) -> Option<(u32, u16)> {
    if asc.len() < 2 {
        return None;
    }
    let mut bit_pos = 0usize;
    let read_bits = |pos: &mut usize, count: usize| -> Option<u32> {
        let mut val = 0u32;
        for _ in 0..count {
            let byte_idx = *pos / 8;
            let bit_idx = 7 - (*pos % 8);
            let byte = *asc.get(byte_idx)?;
            val = (val << 1) | u32::from((byte >> bit_idx) & 1);
            *pos += 1;
        }
        Some(val)
    };

    let mut obj_type = read_bits(&mut bit_pos, 5)?;
    if obj_type == 31 {
        obj_type = 32 + read_bits(&mut bit_pos, 6)?;
    }
    let _ = obj_type;

    let freq_idx = read_bits(&mut bit_pos, 4)?;
    let sample_rate = if freq_idx == 0x0F {
        read_bits(&mut bit_pos, 24)?
    } else {
        match freq_idx {
            0 => 96_000,
            1 => 88_200,
            2 => 64_000,
            3 => 48_000,
            4 => 44_100,
            5 => 32_000,
            6 => 24_000,
            7 => 22_050,
            8 => 16_000,
            9 => 12_000,
            10 => 11_025,
            11 => 8_000,
            12 => 7_350,
            _ => 0,
        }
    };

    let channel_cfg = read_bits(&mut bit_pos, 4)?;
    let channels = match channel_cfg {
        1..=6 => channel_cfg as u16,
        7 => 8,
        _ => 0,
    };
    Some((sample_rate, channels))
}

fn parse_opus_sample_entry(data: &[u8]) -> Result<ParsedStsd> {
    if data.len() < 28 {
        return Err(ClipError::Editor(
            "truncated 'Opus' AudioSampleEntry in 'stsd'".to_string(),
        ));
    }
    let mut channels = read_u16_be(data, 16)?;
    let mut sample_rate = u32::from(read_u16_be(data, 24)?);
    if sample_rate == 0 {
        sample_rate = 48_000;
    }

    let mut dops: Option<Vec<u8>> = None;
    for child in iter_child_boxes(&data[28..])? {
        if &child.box_type == b"dOps" && child.payload.len() >= 11 {
            channels = u16::from(child.payload[1]);
            let input_sr = read_u32_be(child.payload, 4)?;
            if input_sr > 0 {
                sample_rate = input_sr;
            }
            dops = Some(child.payload.to_vec());
        }
    }

    Ok(ParsedStsd::Audio {
        codec: AudioCodec::Opus,
        sample_rate,
        channels,
        codec_config: dops,
    })
}

fn parse_stts(data: &[u8]) -> Result<Vec<(u32, u32)>> {
    if data.len() < 8 {
        return Err(ClipError::Editor("truncated 'stts' box".to_string()));
    }
    let count = read_u32_be(data, 4)? as usize;
    let required = 8usize
        .checked_add(
            count
                .checked_mul(8)
                .ok_or_else(|| ClipError::Editor("stts entry count overflow".to_string()))?,
        )
        .ok_or_else(|| ClipError::Editor("stts size overflow".to_string()))?;
    if data.len() < required {
        return Err(ClipError::Editor("truncated 'stts' entries".to_string()));
    }
    let mut runs = Vec::with_capacity(count.min(4096));
    for i in 0..count {
        let off = 8 + i * 8;
        runs.push((read_u32_be(data, off)?, read_u32_be(data, off + 4)?));
    }
    Ok(runs)
}

fn parse_ctts(data: &[u8]) -> Result<Vec<(u32, i64)>> {
    if data.len() < 8 {
        return Err(ClipError::Editor("truncated 'ctts' box".to_string()));
    }
    let version = data[0];
    let count = read_u32_be(data, 4)? as usize;
    let required = 8usize
        .checked_add(
            count
                .checked_mul(8)
                .ok_or_else(|| ClipError::Editor("ctts entry count overflow".to_string()))?,
        )
        .ok_or_else(|| ClipError::Editor("ctts size overflow".to_string()))?;
    if data.len() < required {
        return Err(ClipError::Editor("truncated 'ctts' entries".to_string()));
    }
    let mut runs = Vec::with_capacity(count.min(4096));
    for i in 0..count {
        let off = 8 + i * 8;
        let sample_count = read_u32_be(data, off)?;
        let offset = if version == 0 {
            i64::from(read_u32_be(data, off + 4)?)
        } else {
            i64::from(read_i32_be(data, off + 4)?)
        };
        runs.push((sample_count, offset));
    }
    Ok(runs)
}

fn parse_stss(data: &[u8]) -> Result<Vec<u32>> {
    if data.len() < 8 {
        return Err(ClipError::Editor("truncated 'stss' box".to_string()));
    }
    let count = read_u32_be(data, 4)? as usize;
    let required = 8usize
        .checked_add(
            count
                .checked_mul(4)
                .ok_or_else(|| ClipError::Editor("stss entry count overflow".to_string()))?,
        )
        .ok_or_else(|| ClipError::Editor("stss size overflow".to_string()))?;
    if data.len() < required {
        return Err(ClipError::Editor("truncated 'stss' entries".to_string()));
    }
    let mut sync = Vec::with_capacity(count.min(4096));
    for i in 0..count {
        sync.push(read_u32_be(data, 8 + i * 4)?);
    }
    Ok(sync)
}

fn parse_stsc(data: &[u8]) -> Result<Vec<StscEntry>> {
    if data.len() < 8 {
        return Err(ClipError::Editor("truncated 'stsc' box".to_string()));
    }
    let count = read_u32_be(data, 4)? as usize;
    let required = 8usize
        .checked_add(
            count
                .checked_mul(12)
                .ok_or_else(|| ClipError::Editor("stsc entry count overflow".to_string()))?,
        )
        .ok_or_else(|| ClipError::Editor("stsc size overflow".to_string()))?;
    if data.len() < required {
        return Err(ClipError::Editor("truncated 'stsc' entries".to_string()));
    }
    let mut entries = Vec::with_capacity(count.min(4096));
    for i in 0..count {
        let off = 8 + i * 12;
        entries.push(StscEntry {
            first_chunk: read_u32_be(data, off)?,
            samples_per_chunk: read_u32_be(data, off + 4)?,
        });
    }
    Ok(entries)
}

fn parse_stsz(data: &[u8]) -> Result<(u32, usize, Vec<u32>)> {
    if data.len() < 12 {
        return Err(ClipError::Editor("truncated 'stsz' box".to_string()));
    }
    let uniform = read_u32_be(data, 4)?;
    let count = read_u32_be(data, 8)? as usize;
    if count > MAX_SAMPLES_PER_TRACK {
        return Err(ClipError::Editor(format!(
            "track sample count {count} exceeds limit {MAX_SAMPLES_PER_TRACK}"
        )));
    }
    if uniform > 0 {
        return Ok((uniform, count, Vec::new()));
    }
    let required = 12usize
        .checked_add(
            count
                .checked_mul(4)
                .ok_or_else(|| ClipError::Editor("stsz sample count overflow".to_string()))?,
        )
        .ok_or_else(|| ClipError::Editor("stsz size overflow".to_string()))?;
    if data.len() < required {
        return Err(ClipError::Editor(
            "truncated 'stsz' sample size table".to_string(),
        ));
    }
    let mut sizes = Vec::with_capacity(count);
    for i in 0..count {
        sizes.push(read_u32_be(data, 12 + i * 4)?);
    }
    Ok((0, count, sizes))
}

fn parse_stco(data: &[u8]) -> Result<Vec<u64>> {
    if data.len() < 8 {
        return Err(ClipError::Editor("truncated 'stco' box".to_string()));
    }
    let count = read_u32_be(data, 4)? as usize;
    let required = 8usize
        .checked_add(
            count
                .checked_mul(4)
                .ok_or_else(|| ClipError::Editor("stco entry count overflow".to_string()))?,
        )
        .ok_or_else(|| ClipError::Editor("stco size overflow".to_string()))?;
    if data.len() < required {
        return Err(ClipError::Editor("truncated 'stco' entries".to_string()));
    }
    let mut offsets = Vec::with_capacity(count);
    for i in 0..count {
        offsets.push(u64::from(read_u32_be(data, 8 + i * 4)?));
    }
    Ok(offsets)
}

fn parse_co64(data: &[u8]) -> Result<Vec<u64>> {
    if data.len() < 8 {
        return Err(ClipError::Editor("truncated 'co64' box".to_string()));
    }
    let count = read_u32_be(data, 4)? as usize;
    let required = 8usize
        .checked_add(
            count
                .checked_mul(8)
                .ok_or_else(|| ClipError::Editor("co64 entry count overflow".to_string()))?,
        )
        .ok_or_else(|| ClipError::Editor("co64 size overflow".to_string()))?;
    if data.len() < required {
        return Err(ClipError::Editor("truncated 'co64' entries".to_string()));
    }
    let mut offsets = Vec::with_capacity(count);
    for i in 0..count {
        offsets.push(read_u64_be(data, 8 + i * 8)?);
    }
    Ok(offsets)
}

// ============================================================================
// Sample Table Reconstruction (`stsc` + `stco`/`co64` + `stsz` + `stts` + `ctts` + `elst`)
// ============================================================================

fn build_track_samples(
    stbl: &ParsedStbl,
    track_timescale: u32,
    movie_timescale: u32,
    edit_list: &[EditListEntry],
    is_video: bool,
    file_size: u64,
) -> Result<(Vec<DemuxedSample>, Vec<usize>, u64)> {
    let sample_count = stbl.sample_count;
    if sample_count == 0 {
        return Ok((Vec::new(), Vec::new(), 0));
    }

    // 1. Expand sample sizes and file offsets from `stsc`, `stco`/`co64`, and `stsz`.
    let mut sample_offsets_sizes: Vec<(u64, u32)> = Vec::with_capacity(sample_count);
    let num_chunks = stbl.chunk_offsets.len();
    if num_chunks == 0 || stbl.stsc.is_empty() {
        return Err(ClipError::Editor(
            "track sample table missing chunk offsets or 'stsc' mapping".to_string(),
        ));
    }

    let mut sample_idx = 0usize;
    for (entry_idx, entry) in stbl.stsc.iter().enumerate() {
        if entry.first_chunk == 0 {
            return Err(ClipError::Editor(
                "invalid 'stsc' entry with first_chunk == 0".to_string(),
            ));
        }
        let start_chunk_0 = (entry.first_chunk - 1) as usize;
        let end_chunk_0 = if entry_idx + 1 < stbl.stsc.len() {
            let next_first = stbl.stsc[entry_idx + 1].first_chunk;
            if next_first < entry.first_chunk {
                return Err(ClipError::Editor(
                    "non-monotonic 'stsc' first_chunk entries".to_string(),
                ));
            }
            ((next_first - 1) as usize).min(num_chunks)
        } else {
            num_chunks
        };

        for chunk_0 in start_chunk_0..end_chunk_0 {
            if sample_idx >= sample_count {
                break;
            }
            let mut offset = stbl.chunk_offsets[chunk_0];
            for _ in 0..entry.samples_per_chunk {
                if sample_idx >= sample_count {
                    break;
                }
                let size = if stbl.uniform_sample_size > 0 {
                    stbl.uniform_sample_size
                } else {
                    stbl.variable_sample_sizes[sample_idx]
                };
                let end = offset.checked_add(u64::from(size)).ok_or_else(|| {
                    ClipError::Editor("sample offset overflow while expanding chunks".to_string())
                })?;
                if end > file_size {
                    return Err(ClipError::Editor(format!(
                        "sample {sample_idx} bytes ({offset}..{end}) exceed file size {file_size}"
                    )));
                }
                sample_offsets_sizes.push((offset, size));
                offset = end;
                sample_idx += 1;
            }
        }
    }

    if sample_offsets_sizes.len() != sample_count {
        return Err(ClipError::Editor(format!(
            "MP4 chunk mapping produced {} samples, expected {sample_count} from 'stsz'",
            sample_offsets_sizes.len()
        )));
    }

    // 2. Expand `stts` into per-sample `(dts_ticks, duration_ticks)`.
    let mut dts_and_dur: Vec<(i64, u32)> = Vec::with_capacity(sample_count);
    let mut current_dts: i64 = 0;
    for &(run_count, delta) in &stbl.stts {
        for _ in 0..run_count {
            if dts_and_dur.len() >= sample_count {
                break;
            }
            dts_and_dur.push((current_dts, delta));
            current_dts = current_dts.saturating_add(i64::from(delta));
        }
        if dts_and_dur.len() >= sample_count {
            break;
        }
    }
    if dts_and_dur.len() < sample_count {
        let fallback_delta = dts_and_dur.last().map_or(1, |&(_, d)| d);
        while dts_and_dur.len() < sample_count {
            dts_and_dur.push((current_dts, fallback_delta));
            current_dts = current_dts.saturating_add(i64::from(fallback_delta));
        }
    }
    let total_ticks = u64::try_from(current_dts.max(0)).unwrap_or(0);

    // 3. Expand optional `ctts` composition offsets.
    let mut ctts_offsets: Vec<i64> = Vec::new();
    if let Some(ref ctts_runs) = stbl.ctts {
        ctts_offsets.reserve(sample_count);
        for &(run_count, offset) in ctts_runs {
            for _ in 0..run_count {
                if ctts_offsets.len() >= sample_count {
                    break;
                }
                ctts_offsets.push(offset);
            }
            if ctts_offsets.len() >= sample_count {
                break;
            }
        }
    }

    // 4. Resolve edit-list (`edts`/`elst`) movie-timeline shift in microseconds.
    let (edit_delay_us, edit_media_start_us) =
        compute_edit_list_shift_us(edit_list, movie_timescale, track_timescale);

    // 5. Build sync sample lookup (`stss` is 1-based; absent `stss` implies every sample is sync).
    let sync_set: Option<HashSet<usize>> = if is_video {
        stbl.stss.as_ref().map(|indices| {
            indices
                .iter()
                .filter_map(|&idx_1based| idx_1based.checked_sub(1).map(|z| z as usize))
                .collect()
        })
    } else {
        None
    };

    let mut samples = Vec::with_capacity(sample_count);
    let mut keyframe_indices = Vec::new();

    for i in 0..sample_count {
        let (file_offset, size) = sample_offsets_sizes[i];
        let (dts_ticks, duration_ticks) = dts_and_dur[i];
        let cto_ticks = ctts_offsets.get(i).copied().unwrap_or(0);
        let pts_ticks = dts_ticks.saturating_add(cto_ticks);

        let raw_dts_us = ticks_to_us_signed(dts_ticks, track_timescale);
        let raw_pts_us = ticks_to_us_signed(pts_ticks, track_timescale);
        let dts_us = raw_dts_us
            .saturating_sub(edit_media_start_us)
            .saturating_add(edit_delay_us);
        let pts_us = raw_pts_us
            .saturating_sub(edit_media_start_us)
            .saturating_add(edit_delay_us);
        let duration_us = ticks_to_us_unsigned(u64::from(duration_ticks), track_timescale);

        let is_keyframe = match &sync_set {
            Some(set) => set.contains(&i),
            None => true,
        };
        if is_video && is_keyframe {
            keyframe_indices.push(i);
        }

        samples.push(DemuxedSample {
            index: i,
            file_offset,
            size,
            pts_us,
            dts_us,
            duration_us,
            pts_ticks,
            dts_ticks,
            duration_ticks,
            is_keyframe,
        });
    }

    // Defensive fallback: if a video track had an empty `stss`, treat sample 0 as keyframe.
    if is_video && keyframe_indices.is_empty() && !samples.is_empty() {
        samples[0].is_keyframe = true;
        keyframe_indices.push(0);
    }

    Ok((samples, keyframe_indices, total_ticks))
}

fn compute_edit_list_shift_us(
    edit_list: &[EditListEntry],
    movie_timescale: u32,
    track_timescale: u32,
) -> (i64, i64) {
    let mut delay_movie_ticks: u64 = 0;
    let mut media_start_track_ticks: i64 = 0;

    for entry in edit_list {
        if entry.media_time < 0 {
            delay_movie_ticks = delay_movie_ticks.saturating_add(entry.segment_duration);
        } else {
            media_start_track_ticks = entry.media_time;
            break;
        }
    }

    let delay_us =
        i64::try_from(ticks_to_us_unsigned(delay_movie_ticks, movie_timescale)).unwrap_or(i64::MAX);
    let media_start_us = ticks_to_us_signed(media_start_track_ticks, track_timescale);
    (delay_us, media_start_us)
}

fn compute_video_fps(samples: &[DemuxedSample], timescale: u32, duration_secs: f64) -> f64 {
    if samples.len() > 1 && duration_secs > 0.0 {
        let fps = samples.len() as f64 / duration_secs;
        if fps.is_finite() && fps > 0.0 {
            return fps;
        }
    }
    if let Some(first) = samples.first() {
        if first.duration_ticks > 0 && timescale > 0 {
            return f64::from(timescale) / f64::from(first.duration_ticks);
        }
    }
    30.0
}

fn infer_audio_track_kind(handler_name: &str, audio_index: usize) -> AudioTrackKind {
    let lower = handler_name.to_ascii_lowercase();
    if lower.contains("mic") {
        AudioTrackKind::Microphone
    } else if lower.contains("voice") || lower.contains("discord") || lower.contains("chat") {
        AudioTrackKind::VoiceChat
    } else if lower.contains("game") || lower.contains("system") || lower.contains("desktop") {
        AudioTrackKind::GameSystem
    } else {
        match audio_index {
            0 => AudioTrackKind::GameSystem,
            1 => AudioTrackKind::Microphone,
            2 => AudioTrackKind::VoiceChat,
            _ => AudioTrackKind::GameSystem,
        }
    }
}

fn normalize_audio_label(handler_name: &str, kind: AudioTrackKind) -> String {
    let trimmed = handler_name.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("soundhandler")
        || trimmed.eq_ignore_ascii_case("core media audio")
    {
        kind.label().to_string()
    } else {
        trimmed.to_string()
    }
}

fn ticks_to_us_signed(ticks: i64, timescale: u32) -> i64 {
    if timescale == 0 {
        return 0;
    }
    let ts = i128::from(timescale);
    let num = i128::from(ticks) * 1_000_000;
    let rounded = if num >= 0 {
        (num + ts / 2) / ts
    } else {
        (num - ts / 2) / ts
    };
    i64::try_from(rounded).unwrap_or(if rounded < 0 { i64::MIN } else { i64::MAX })
}

fn ticks_to_us_unsigned(ticks: u64, timescale: u32) -> u64 {
    if timescale == 0 {
        return 0;
    }
    let ts = u128::from(timescale);
    let num = u128::from(ticks) * 1_000_000 + ts / 2;
    u64::try_from(num / ts).unwrap_or(u64::MAX)
}

#[inline]
fn read_u16_be(data: &[u8], off: usize) -> Result<u16> {
    let slice = data
        .get(off..off + 2)
        .ok_or_else(|| ClipError::Editor("unexpected EOF reading u16 in MP4 box".to_string()))?;
    Ok(u16::from_be_bytes([slice[0], slice[1]]))
}

#[inline]
fn read_i16_be(data: &[u8], off: usize) -> Result<i16> {
    let slice = data
        .get(off..off + 2)
        .ok_or_else(|| ClipError::Editor("unexpected EOF reading i16 in MP4 box".to_string()))?;
    Ok(i16::from_be_bytes([slice[0], slice[1]]))
}

#[inline]
fn read_u32_be(data: &[u8], off: usize) -> Result<u32> {
    let slice = data
        .get(off..off + 4)
        .ok_or_else(|| ClipError::Editor("unexpected EOF reading u32 in MP4 box".to_string()))?;
    Ok(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

#[inline]
fn read_i32_be(data: &[u8], off: usize) -> Result<i32> {
    let slice = data
        .get(off..off + 4)
        .ok_or_else(|| ClipError::Editor("unexpected EOF reading i32 in MP4 box".to_string()))?;
    Ok(i32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

#[inline]
fn read_u64_be(data: &[u8], off: usize) -> Result<u64> {
    let slice = data
        .get(off..off + 8)
        .ok_or_else(|| ClipError::Editor("unexpected EOF reading u64 in MP4 box".to_string()))?;
    Ok(u64::from_be_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

#[inline]
fn read_i64_be(data: &[u8], off: usize) -> Result<i64> {
    let slice = data
        .get(off..off + 8)
        .ok_or_else(|| ClipError::Editor("unexpected EOF reading i64 in MP4 box".to_string()))?;
    Ok(i64::from_be_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}
