//! Pure-Rust zero-dependency WebM / EBML clip prober for Library indexing and Editor playback.
//!
//! Reads the `Segment`'s `Info`, `Tracks`, `Cues`, and lightweight seek-only `Cluster`
//! `SimpleBlock` headers without loading video/audio payloads into memory.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use cliprs_common::{AudioCodec, AudioTrackInfo, AudioTrackKind, ClipError, Result, VideoCodec};

use crate::demux::{
    compute_avg_bitrate_bps, AudioTrackTechnicalInfo, ClipProbe, ClipTechnicalInfo,
};

const ID_EBML: u32 = 0x1A45_DFA3;
const ID_SEGMENT: u32 = 0x1853_8067;
const ID_INFO: u32 = 0x1549_A966;
const ID_TIMECODE_SCALE: u32 = 0x002A_D7B1;
const ID_DURATION: u32 = 0x4489;

const ID_TRACKS: u32 = 0x1654_AE6B;
const ID_TRACK_ENTRY: u32 = 0xAE;
const ID_TRACK_NUMBER: u32 = 0xD7;
const ID_TRACK_TYPE: u32 = 0x83;
const ID_TRACK_NAME: u32 = 0x536E;
const ID_CODEC_ID: u32 = 0x86;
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

const UNKNOWN_SIZE: u64 = u64::MAX;

/// Returns `true` when `path` has a `.webm` extension (case-insensitive).
pub(crate) fn is_webm_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("webm"))
}

/// Probe a `.webm` clip on disk without spawning FFmpeg or loading media payloads into RAM.
pub fn probe_webm(path: &Path) -> Result<ClipProbe> {
    let mut file = File::open(path)
        .map_err(|e| ClipError::Editor(format!("failed to open WebM '{}': {e}", path.display())))?;
    let file_size = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    Ok(parse_webm_reader_internal(&mut file, file_size)?.into_probe)
}

/// Probe detailed technical metadata for a `.webm` clip (including per-track bitrates when
/// determinable from `SimpleBlock` payload sizes) without spawning FFmpeg.
pub fn probe_webm_details(path: &Path) -> Result<ClipTechnicalInfo> {
    // Use unbuffered `File` so seeking past `Cluster` payloads reads 0 payload bytes instead of
    // discarding/refilling a 64 KiB `BufReader` buffer on every `SimpleBlock`.
    let mut file = File::open(path)
        .map_err(|e| ClipError::Editor(format!("failed to open WebM '{}': {e}", path.display())))?;
    let file_size = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    Ok(parse_webm_reader_internal(&mut file, file_size)?.details)
}

struct ParsedWebm {
    into_probe: ClipProbe,
    details: ClipTechnicalInfo,
}

#[cfg(test)]
fn parse_webm_reader<R: Read + Seek>(reader: &mut R, file_size: u64) -> Result<ClipProbe> {
    Ok(parse_webm_reader_internal(reader, file_size)?.into_probe)
}

fn parse_webm_reader_internal<R: Read + Seek>(
    reader: &mut R,
    file_size: u64,
) -> Result<ParsedWebm> {
    // 1. Verify leading EBML header.
    let (ebml_id, ebml_size) = read_element_header(reader)?
        .ok_or_else(|| ClipError::Editor("empty WebM file".to_string()))?;
    if ebml_id != ID_EBML || ebml_size == UNKNOWN_SIZE {
        return Err(ClipError::Editor("missing EBML header in WebM".to_string()));
    }
    reader.seek(SeekFrom::Current(ebml_size as i64))?;

    // 2. Find Segment.
    let (seg_id, seg_size) = read_element_header(reader)?
        .ok_or_else(|| ClipError::Editor("missing WebM Segment element".to_string()))?;
    if seg_id != ID_SEGMENT {
        return Err(ClipError::Editor(format!(
            "unexpected WebM top-level element 0x{seg_id:x}"
        )));
    }
    let seg_start = reader.stream_position()?;
    let seg_end = if seg_size == UNKNOWN_SIZE {
        file_size
    } else {
        seg_start.saturating_add(seg_size).min(file_size)
    };

    let mut timecode_scale_ns: u64 = 1_000_000;
    let mut duration_ticks: Option<f64> = None;
    let mut video_track_num: u64 = 1;
    let mut width: u32 = 0;
    let mut height: u32 = 0;
    let mut video_codec = VideoCodec::Av1;
    let mut audio_tracks: Vec<AudioTrackInfo> = Vec::new();
    let mut audio_track_nums: Vec<u64> = Vec::new();
    let mut audio_track_bytes: Vec<u64> = Vec::new();
    let mut audio_track_samples: Vec<usize> = Vec::new();
    let mut cue_times: Vec<u64> = Vec::new();
    let mut video_sample_count: usize = 0;
    let mut video_payload_bytes: u64 = 0;
    let mut last_cluster_end_ms: u64 = 0;

    while reader.stream_position()? < seg_end {
        let Some((id, size)) = read_element_header(reader)? else {
            break;
        };
        let elem_start = reader.stream_position()?;
        let elem_end = if size == UNKNOWN_SIZE {
            seg_end
        } else {
            elem_start.saturating_add(size).min(seg_end)
        };

        match id {
            ID_INFO => {
                if size != UNKNOWN_SIZE && size <= 4 * 1024 * 1024 {
                    let mut buf = vec![0u8; size as usize];
                    reader.read_exact(&mut buf)?;
                    parse_info(&buf, &mut timecode_scale_ns, &mut duration_ticks);
                }
            }
            ID_TRACKS => {
                if size != UNKNOWN_SIZE && size <= 4 * 1024 * 1024 {
                    let mut buf = vec![0u8; size as usize];
                    reader.read_exact(&mut buf)?;
                    parse_tracks(
                        &buf,
                        &mut video_track_num,
                        &mut width,
                        &mut height,
                        &mut video_codec,
                        &mut audio_tracks,
                        &mut audio_track_nums,
                    );
                    audio_track_bytes.resize(audio_tracks.len(), 0);
                    audio_track_samples.resize(audio_tracks.len(), 0);
                }
            }
            ID_CUES => {
                if size != UNKNOWN_SIZE && size <= 8 * 1024 * 1024 {
                    let mut buf = vec![0u8; size as usize];
                    reader.read_exact(&mut buf)?;
                    parse_cues(&buf, &mut cue_times);
                }
            }
            ID_CLUSTER => {
                let mut cluster_tc: u64 = 0;
                while reader.stream_position()? < elem_end {
                    let Some((cid, csize)) = read_element_header(reader)? else {
                        break;
                    };
                    if csize == UNKNOWN_SIZE {
                        break;
                    }
                    let cstart = reader.stream_position()?;
                    let cend = cstart.saturating_add(csize).min(elem_end);
                    match cid {
                        ID_CLUSTER_TIMECODE if csize <= 8 => {
                            let mut b = [0u8; 8];
                            reader.read_exact(&mut b[..csize as usize])?;
                            cluster_tc = read_uint_be(&b[..csize as usize]);
                            if cluster_tc > last_cluster_end_ms {
                                last_cluster_end_ms = cluster_tc;
                            }
                        }
                        ID_SIMPLE_BLOCK if csize >= 4 => {
                            let mut hdr = [0u8; 16];
                            let read_len = (csize as usize).min(hdr.len());
                            reader.read_exact(&mut hdr[..read_len])?;
                            if let Some((track_num, consumed)) = parse_vint(&hdr[..read_len], true)
                            {
                                let payload_bytes = csize.saturating_sub((consumed + 3) as u64);
                                if track_num == video_track_num {
                                    video_sample_count = video_sample_count.saturating_add(1);
                                    video_payload_bytes =
                                        video_payload_bytes.saturating_add(payload_bytes);
                                } else if let Some(aidx) =
                                    audio_track_nums.iter().position(|&tn| tn == track_num)
                                {
                                    audio_track_samples[aidx] =
                                        audio_track_samples[aidx].saturating_add(1);
                                    audio_track_bytes[aidx] =
                                        audio_track_bytes[aidx].saturating_add(payload_bytes);
                                }
                                if consumed + 2 <= read_len {
                                    let rel = i16::from_be_bytes([hdr[consumed], hdr[consumed + 1]])
                                        as i64;
                                    let abs_tc =
                                        (cluster_tc as i64).saturating_add(rel).max(0) as u64;
                                    if abs_tc > last_cluster_end_ms {
                                        last_cluster_end_ms = abs_tc;
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                    reader.seek(SeekFrom::Start(cend))?;
                }
            }
            _ => {}
        }

        if reader.stream_position()? != elem_end {
            reader.seek(SeekFrom::Start(elem_end))?;
        }
    }

    if width == 0 || height == 0 {
        return Err(ClipError::Editor(
            "WebM clip is missing a valid video track".to_string(),
        ));
    }

    let scale_secs = (timecode_scale_ns as f64) / 1_000_000_000.0;
    let duration_secs = duration_ticks
        .map(|d| (d * scale_secs).max(0.0))
        .filter(|&d| d.is_finite() && d > 0.0)
        .unwrap_or((last_cluster_end_ms as f64) * scale_secs);

    let fps = if duration_secs > 0.0 && video_sample_count > 1 {
        ((video_sample_count as f64) / duration_secs).clamp(1.0, 240.0)
    } else {
        60.0
    };

    let keyframe_timestamps_secs: Vec<f64> = cue_times
        .into_iter()
        .map(|t| (t as f64) * scale_secs)
        .collect();

    let audio_details: Vec<AudioTrackTechnicalInfo> = audio_tracks
        .iter()
        .enumerate()
        .map(|(idx, info)| {
            let bytes = audio_track_bytes.get(idx).copied().unwrap_or(0);
            let samples = audio_track_samples.get(idx).copied().unwrap_or(0);
            AudioTrackTechnicalInfo {
                info: info.clone(),
                avg_bitrate_bps: compute_avg_bitrate_bps(bytes, duration_secs),
                duration_secs,
                sample_count: samples,
            }
        })
        .collect();

    let into_probe = ClipProbe {
        duration_secs,
        width,
        height,
        fps,
        video_codec,
        keyframe_timestamps_secs,
        audio_tracks,
        size_bytes: file_size,
        fast_start: false,
        video_sample_count,
    };
    let details = ClipTechnicalInfo {
        container: "WebM".to_string(),
        major_brand: None,
        video_codec,
        duration_secs,
        fps,
        width,
        height,
        size_bytes: file_size,
        avg_bitrate_bps: compute_avg_bitrate_bps(file_size, duration_secs),
        video_bitrate_bps: compute_avg_bitrate_bps(video_payload_bytes, duration_secs),
        fast_start: false,
        video_sample_count,
        audio_tracks: audio_details,
    };

    Ok(ParsedWebm {
        into_probe,
        details,
    })
}

fn parse_info(data: &[u8], timecode_scale_ns: &mut u64, duration_ticks: &mut Option<f64>) {
    let mut pos = 0;
    while let Some((id, payload, next)) = next_slice_element(data, pos) {
        match id {
            ID_TIMECODE_SCALE => {
                let scale = read_uint_be(payload);
                if scale > 0 {
                    *timecode_scale_ns = scale;
                }
            }
            ID_DURATION => {
                *duration_ticks = read_float_be(payload);
            }
            _ => {}
        }
        pos = next;
    }
}

fn parse_tracks(
    data: &[u8],
    video_track_num: &mut u64,
    width: &mut u32,
    height: &mut u32,
    video_codec: &mut VideoCodec,
    audio_tracks: &mut Vec<AudioTrackInfo>,
    audio_track_nums: &mut Vec<u64>,
) {
    let mut pos = 0;
    let mut next_audio_id: u8 = 1;
    while let Some((id, entry, next)) = next_slice_element(data, pos) {
        pos = next;
        if id != ID_TRACK_ENTRY {
            continue;
        }
        let mut track_num: u64 = 0;
        let mut track_type: u64 = 0;
        let mut name = String::new();
        let mut codec_id = String::new();
        let mut v_w: u32 = 0;
        let mut v_h: u32 = 0;
        let mut a_rate: u32 = 48_000;
        let mut a_ch: u16 = 2;

        let mut epos = 0;
        while let Some((eid, epayload, enext)) = next_slice_element(entry, epos) {
            epos = enext;
            match eid {
                ID_TRACK_NUMBER => track_num = read_uint_be(epayload),
                ID_TRACK_TYPE => track_type = read_uint_be(epayload),
                ID_TRACK_NAME => name = String::from_utf8_lossy(epayload).trim().to_string(),
                ID_CODEC_ID => codec_id = String::from_utf8_lossy(epayload).trim().to_string(),
                ID_VIDEO => {
                    let mut vpos = 0;
                    while let Some((vid, vpayload, vnext)) = next_slice_element(epayload, vpos) {
                        vpos = vnext;
                        match vid {
                            ID_PIXEL_WIDTH => v_w = read_uint_be(vpayload) as u32,
                            ID_PIXEL_HEIGHT => v_h = read_uint_be(vpayload) as u32,
                            _ => {}
                        }
                    }
                }
                ID_AUDIO => {
                    let mut apos = 0;
                    while let Some((aid, apayload, anext)) = next_slice_element(epayload, apos) {
                        apos = anext;
                        match aid {
                            ID_SAMPLING_FREQ => {
                                if let Some(sr) = read_float_be(apayload) {
                                    if sr.is_finite() && sr > 0.0 {
                                        a_rate = sr.round() as u32;
                                    }
                                }
                            }
                            ID_CHANNELS => {
                                let ch = read_uint_be(apayload);
                                if ch > 0 && ch <= 16 {
                                    a_ch = ch as u16;
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }

        if track_type == 1 && *width == 0 {
            *video_track_num = if track_num > 0 { track_num } else { 1 };
            *width = v_w;
            *height = v_h;
            *video_codec = match codec_id.as_str() {
                "V_AV1" => VideoCodec::Av1,
                _ => VideoCodec::Av1,
            };
        } else if track_type == 2 {
            let kind = infer_audio_kind(&name, next_audio_id);
            let label = if name.is_empty() {
                kind.label().to_string()
            } else {
                name
            };
            let codec = if codec_id == "A_OPUS" {
                AudioCodec::Opus
            } else {
                AudioCodec::Aac
            };
            audio_tracks.push(AudioTrackInfo {
                track_id: next_audio_id,
                kind,
                codec,
                sample_rate: a_rate,
                channels: a_ch,
                label,
            });
            audio_track_nums.push(if track_num > 0 {
                track_num
            } else {
                u64::from(next_audio_id) + 1
            });
            next_audio_id = next_audio_id.saturating_add(1);
        }
    }
}

fn parse_cues(data: &[u8], cue_times: &mut Vec<u64>) {
    let mut pos = 0;
    while let Some((id, payload, next)) = next_slice_element(data, pos) {
        pos = next;
        if id != ID_CUE_POINT {
            continue;
        }
        let mut cpos = 0;
        while let Some((cid, cpayload, cnext)) = next_slice_element(payload, cpos) {
            cpos = cnext;
            if cid == ID_CUE_TIME {
                cue_times.push(read_uint_be(cpayload));
            }
        }
    }
}

fn infer_audio_kind(label: &str, track_id: u8) -> AudioTrackKind {
    let lower = label.to_ascii_lowercase();
    if lower.contains("mic") {
        AudioTrackKind::Microphone
    } else if lower.contains("voice") || lower.contains("discord") || lower.contains("chat") {
        AudioTrackKind::VoiceChat
    } else if lower.contains("game") || lower.contains("system") {
        AudioTrackKind::GameSystem
    } else {
        match track_id {
            2 => AudioTrackKind::Microphone,
            3 => AudioTrackKind::VoiceChat,
            _ => AudioTrackKind::GameSystem,
        }
    }
}

fn read_element_header<R: Read>(reader: &mut R) -> Result<Option<(u32, u64)>> {
    let Some(first) = read_opt_u8(reader)? else {
        return Ok(None);
    };
    let id_len = first.leading_zeros() as usize + 1;
    if id_len > 4 {
        return Err(ClipError::Editor(
            "invalid EBML element ID width".to_string(),
        ));
    }
    let mut id_bytes = [0u8; 4];
    id_bytes[0] = first;
    if id_len > 1 {
        reader.read_exact(&mut id_bytes[1..id_len])?;
    }
    let mut id: u32 = 0;
    for &b in &id_bytes[..id_len] {
        id = (id << 8) | u32::from(b);
    }

    let size_first = read_opt_u8(reader)?
        .ok_or_else(|| ClipError::Editor("truncated EBML element size".to_string()))?;
    let size_len = size_first.leading_zeros() as usize + 1;
    if size_len > 8 {
        return Err(ClipError::Editor("invalid EBML size width".to_string()));
    }
    let mut size_bytes = [0u8; 8];
    size_bytes[0] = size_first;
    if size_len > 1 {
        reader.read_exact(&mut size_bytes[1..size_len])?;
    }
    let mask = 0xFFu8.checked_shr(size_len as u32).unwrap_or(0);
    let mut val = u64::from(size_bytes[0] & mask);
    let mut all_ones = (size_bytes[0] & mask) == mask;
    for &b in &size_bytes[1..size_len] {
        val = (val << 8) | u64::from(b);
        all_ones &= b == 0xFF;
    }
    let size = if all_ones { UNKNOWN_SIZE } else { val };
    Ok(Some((id, size)))
}

fn read_opt_u8<R: Read>(reader: &mut R) -> Result<Option<u8>> {
    let mut b = [0u8; 1];
    match reader.read(&mut b) {
        Ok(0) => Ok(None),
        Ok(_) => Ok(Some(b[0])),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn next_slice_element(data: &[u8], pos: usize) -> Option<(u32, &[u8], usize)> {
    if pos >= data.len() {
        return None;
    }
    let (id, id_len) = parse_vint(&data[pos..], false)?;
    let size_pos = pos + id_len;
    let (size, size_len) = parse_vint(&data[size_pos..], true)?;
    let payload_start = size_pos + size_len;
    let payload_end = payload_start.checked_add(usize::try_from(size).ok()?)?;
    if payload_end > data.len() {
        return None;
    }
    Some((id as u32, &data[payload_start..payload_end], payload_end))
}

fn parse_vint(data: &[u8], strip_marker: bool) -> Option<(u64, usize)> {
    let first = *data.first()?;
    let width = first.leading_zeros() as usize + 1;
    if width > 8 || data.len() < width {
        return None;
    }
    let first_byte = if strip_marker {
        first & 0xFFu8.checked_shr(width as u32).unwrap_or(0)
    } else {
        first
    };
    let mut val = u64::from(first_byte);
    for &b in &data[1..width] {
        val = (val << 8) | u64::from(b);
    }
    Some((val, width))
}

fn read_uint_be(bytes: &[u8]) -> u64 {
    let mut val: u64 = 0;
    for &b in bytes {
        val = (val << 8) | u64::from(b);
    }
    val
}

fn read_float_be(bytes: &[u8]) -> Option<f64> {
    match bytes.len() {
        4 => Some(f64::from(f32::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3],
        ]))),
        8 => Some(f64::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ])),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn vint_size(n: usize) -> Vec<u8> {
        let len = n as u64;
        if len < 0x7F {
            vec![0x80 | (len as u8)]
        } else {
            vec![0x40 | ((len >> 8) as u8), (len & 0xFF) as u8]
        }
    }

    fn elem(id: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let bytes = id.to_be_bytes();
        let start = bytes.iter().position(|&b| b != 0).unwrap_or(3);
        out.extend_from_slice(&bytes[start..]);
        out.extend_from_slice(&vint_size(payload.len()));
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn probes_minimal_av1_opus_webm() {
        let mut ebml = Vec::new();
        ebml.extend(elem(0x4282, b"webm"));

        let mut info = Vec::new();
        info.extend(elem(ID_TIMECODE_SCALE, &1_000_000u32.to_be_bytes()));
        info.extend(elem(ID_DURATION, &3000.0f64.to_be_bytes()));

        let mut video = Vec::new();
        video.extend(elem(ID_PIXEL_WIDTH, &1920u16.to_be_bytes()));
        video.extend(elem(ID_PIXEL_HEIGHT, &1080u16.to_be_bytes()));
        let mut v_entry = Vec::new();
        v_entry.extend(elem(ID_TRACK_NUMBER, &[1]));
        v_entry.extend(elem(ID_TRACK_TYPE, &[1]));
        v_entry.extend(elem(ID_CODEC_ID, b"V_AV1"));
        v_entry.extend(elem(ID_VIDEO, &video));

        let mut audio = Vec::new();
        audio.extend(elem(ID_SAMPLING_FREQ, &48_000.0f64.to_be_bytes()));
        audio.extend(elem(ID_CHANNELS, &[2]));
        let mut a_entry = Vec::new();
        a_entry.extend(elem(ID_TRACK_NUMBER, &[2]));
        a_entry.extend(elem(ID_TRACK_TYPE, &[2]));
        a_entry.extend(elem(ID_TRACK_NAME, b"Game / System"));
        a_entry.extend(elem(ID_CODEC_ID, b"A_OPUS"));
        a_entry.extend(elem(ID_AUDIO, &audio));

        let mut tracks = Vec::new();
        tracks.extend(elem(ID_TRACK_ENTRY, &v_entry));
        tracks.extend(elem(ID_TRACK_ENTRY, &a_entry));

        let mut cues = Vec::new();
        cues.extend(elem(ID_CUE_POINT, &elem(ID_CUE_TIME, &0u8.to_be_bytes())));
        cues.extend(elem(
            ID_CUE_POINT,
            &elem(ID_CUE_TIME, &2000u16.to_be_bytes()),
        ));

        let mut seg = Vec::new();
        seg.extend(elem(ID_INFO, &info));
        seg.extend(elem(ID_TRACKS, &tracks));
        seg.extend(elem(ID_CUES, &cues));

        let mut file = Vec::new();
        file.extend(elem(ID_EBML, &ebml));
        file.extend(elem(ID_SEGMENT, &seg));

        let len = file.len() as u64;
        let probe = parse_webm_reader(&mut Cursor::new(file), len).expect("probe webm");
        assert_eq!(probe.width, 1920);
        assert_eq!(probe.height, 1080);
        assert_eq!(probe.video_codec, VideoCodec::Av1);
        assert!((probe.duration_secs - 3.0).abs() < 0.01);
        assert_eq!(probe.keyframe_timestamps_secs, vec![0.0, 2.0]);
        assert_eq!(probe.audio_tracks.len(), 1);
        assert_eq!(probe.audio_tracks[0].codec, AudioCodec::Opus);
        assert_eq!(probe.audio_tracks[0].sample_rate, 48_000);
        assert_eq!(probe.audio_tracks[0].channels, 2);
        assert_eq!(probe.audio_tracks[0].kind, AudioTrackKind::GameSystem);
    }
}
