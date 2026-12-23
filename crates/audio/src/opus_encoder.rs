//! Cross-platform streaming Opus audio encoder backed by `ffmpeg` (`libopus` over Ogg pipe).
//!
//! Feeds raw interleaved `f32le` PCM at 48 kHz into `ffmpeg` stdin, parses `-f ogg` pages on
//! stdout via [`OggPacketParser`], captures the `OpusHead` header packet as
//! `audio_specific_config` (`CodecPrivate` for WebM `A_OPUS` tracks), skips `OpusTags`, and
//! emits raw Opus packets (`EncodedAudioPacket`) ready for zero-copy WebM muxing.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use bytes::Bytes;
use cliprs_common::{
    AudioCodec, AudioEncoder, AudioPcmFrame, AudioTrackKind, ClipError, EncodedAudioPacket, Result,
};
use parking_lot::Mutex;
use tracing::{debug, warn};

use crate::aac_fallback::find_ffmpeg;
use crate::clock::samples_to_us;
use crate::dsp::{adapt_channels, LinearResampler};

/// Opus always operates on a 48 kHz internal clock (RFC 6716 / RFC 7845).
pub const OPUS_SAMPLE_RATE: u32 = 48_000;

/// Forward timestamp gap threshold (80 ms) above which missing audio intervals are bridged
/// with digital silence so encoded Opus timelines stay locked to video after dropouts.
const AUDIO_GAP_PAD_THRESHOLD_US: i64 = 80_000;

/// Maximum silence bridge duration inserted for a single timestamp jump (5 seconds).
const MAX_GAP_PAD_US: i64 = 5_000_000;

/// Streaming Ogg page parser that reconstructs complete logical packets across pages.
#[derive(Debug, Default)]
pub struct OggPacketParser {
    buf: Vec<u8>,
    current_packet: Vec<u8>,
}

impl OggPacketParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed raw bytes from an Ogg stream and return every completed packet.
    pub fn push(&mut self, data: &[u8]) -> Vec<Bytes> {
        self.buf.extend_from_slice(data);
        let mut out = Vec::new();

        loop {
            let Some(sync_pos) = find_ogg_sync(&self.buf) else {
                // Keep at most 3 trailing bytes in case `OggS` spans reads.
                if self.buf.len() > 3 {
                    let drop_len = self.buf.len() - 3;
                    self.buf.drain(..drop_len);
                }
                break;
            };
            if sync_pos > 0 {
                self.buf.drain(..sync_pos);
            }
            if self.buf.len() < 27 {
                break;
            }
            let page_segments = usize::from(self.buf[26]);
            let header_len = 27 + page_segments;
            if self.buf.len() < header_len {
                break;
            }
            let body_len: usize = self.buf[27..header_len]
                .iter()
                .map(|&l| usize::from(l))
                .sum();
            let page_len = header_len + body_len;
            if self.buf.len() < page_len {
                break;
            }

            let mut body_offset = header_len;
            for seg_idx in 0..page_segments {
                let seg_len = usize::from(self.buf[27 + seg_idx]);
                self.current_packet
                    .extend_from_slice(&self.buf[body_offset..body_offset + seg_len]);
                body_offset += seg_len;
                if seg_len < 255 {
                    out.push(Bytes::from(std::mem::take(&mut self.current_packet)));
                }
            }

            self.buf.drain(..page_len);
        }

        out
    }
}

fn find_ogg_sync(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"OggS")
}

/// Return the decoded sample count (at 48 kHz) contained in a raw Opus packet per RFC 6716 §3.1.
pub fn opus_packet_samples(packet: &[u8]) -> u64 {
    let Some(&toc) = packet.first() else {
        return 960;
    };
    let config = toc >> 3;
    let frame_samples: u64 = if config < 12 {
        // SILK-only NB/MB/WB: 10, 20, 40, 60 ms
        match config % 4 {
            0 => 480,
            1 => 960,
            2 => 1920,
            _ => 2880,
        }
    } else if config < 16 {
        // Hybrid SWB/FB: 10, 20 ms
        if config % 2 == 0 {
            480
        } else {
            960
        }
    } else {
        // CELT-only NB/WB/SWB/FB: 2.5, 5, 10, 20 ms
        match config % 4 {
            0 => 120,
            1 => 240,
            2 => 480,
            _ => 960,
        }
    };

    let frame_count: u64 = match toc & 0x03 {
        0 => 1,
        1 | 2 => 2,
        _ => packet
            .get(1)
            .map(|&b| u64::from(b & 0x3F))
            .unwrap_or(1)
            .max(1),
    };

    frame_samples.saturating_mul(frame_count)
}

enum OpusPipeItem {
    Head(Bytes),
    Packet(Bytes),
}

struct ActiveOpusPipe {
    child: Child,
    stdin: Option<ChildStdin>,
    item_rx: Receiver<OpusPipeItem>,
    reader_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<()>>,
    stderr_buf: Arc<Mutex<String>>,
    resampler: Option<LinearResampler>,
    stdin_buf: Vec<u8>,
    first_pts_us: Option<i64>,
    emitted_samples: u64,
    total_input_frames: u64,
}

/// Real-time streaming Opus audio encoder backed by an `ffmpeg` subprocess (`libopus`).
pub struct FfmpegOpusEncoder {
    ffmpeg_path: Option<PathBuf>,
    track_id: u8,
    kind: AudioTrackKind,
    channels: u16,
    bitrate_kbps: u32,
    opus_head: Option<Bytes>,
    active: Option<ActiveOpusPipe>,
}

impl Default for FfmpegOpusEncoder {
    fn default() -> Self {
        Self::new()
    }
}

impl FfmpegOpusEncoder {
    pub fn new() -> Self {
        Self {
            ffmpeg_path: find_ffmpeg(),
            track_id: AudioTrackKind::GameSystem.default_track_id(),
            kind: AudioTrackKind::GameSystem,
            channels: 2,
            bitrate_kbps: 128,
            opus_head: None,
            active: None,
        }
    }

    pub fn with_ffmpeg_path(path: PathBuf) -> Self {
        let mut encoder = Self::new();
        encoder.ffmpeg_path = Some(path);
        encoder
    }

    fn build_packet(
        &self,
        raw_opus: Bytes,
        first_pts_us: i64,
        start_sample: u64,
        packet_samples: u64,
    ) -> EncodedAudioPacket {
        let pts_us =
            first_pts_us.saturating_add(samples_to_us(start_sample, OPUS_SAMPLE_RATE) as i64);
        let next_pts_us = first_pts_us.saturating_add(samples_to_us(
            start_sample.saturating_add(packet_samples),
            OPUS_SAMPLE_RATE,
        ) as i64);
        let duration_us = u64::try_from(next_pts_us.saturating_sub(pts_us))
            .unwrap_or_else(|_| samples_to_us(packet_samples, OPUS_SAMPLE_RATE))
            .max(1);

        EncodedAudioPacket {
            track_id: self.track_id,
            kind: self.kind,
            pts_us,
            duration_us,
            sample_rate: OPUS_SAMPLE_RATE,
            channels: self.channels,
            codec: AudioCodec::Opus,
            data: raw_opus,
            audio_specific_config: self.opus_head.clone(),
        }
    }

    fn drain_ready_packets(&mut self) -> Vec<EncodedAudioPacket> {
        let mut ready = Vec::new();
        let mut head_update = None;
        let base_pts = {
            let Some(active) = self.active.as_mut() else {
                return Vec::new();
            };
            let base = active.first_pts_us.unwrap_or(0);
            while let Ok(item) = active.item_rx.try_recv() {
                match item {
                    OpusPipeItem::Head(head) => head_update = Some(head),
                    OpusPipeItem::Packet(raw) => {
                        let samples = opus_packet_samples(&raw);
                        let start = active.emitted_samples;
                        active.emitted_samples = active.emitted_samples.saturating_add(samples);
                        ready.push((raw, start, samples));
                    }
                }
            }
            base
        };
        if let Some(head) = head_update {
            self.opus_head = Some(head);
        }

        ready
            .into_iter()
            .map(|(raw, start, samples)| self.build_packet(raw, base_pts, start, samples))
            .collect()
    }

    fn shutdown_active(&mut self, wait_gracefully: bool) -> Vec<EncodedAudioPacket> {
        let mut remaining = Vec::new();
        let Some(mut active) = self.active.take() else {
            return remaining;
        };

        drop(active.stdin.take());

        if wait_gracefully {
            let base_pts = active.first_pts_us.unwrap_or(0);
            let mut raw_packets = Vec::new();
            while let Ok(item) = active.item_rx.recv() {
                match item {
                    OpusPipeItem::Head(head) => self.opus_head = Some(head),
                    OpusPipeItem::Packet(raw) => {
                        let samples = opus_packet_samples(&raw);
                        let start = active.emitted_samples;
                        active.emitted_samples = active.emitted_samples.saturating_add(samples);
                        raw_packets.push((raw, start, samples));
                    }
                }
            }
            for (raw, start, samples) in raw_packets {
                remaining.push(self.build_packet(raw, base_pts, start, samples));
            }
            if let Some(t) = active.reader_thread.take() {
                let _ = t.join();
            }
            if let Some(t) = active.stderr_thread.take() {
                let _ = t.join();
            }
            match active.child.wait() {
                Ok(status) if !status.success() && active.total_input_frames > 0 => {
                    let err_text = active.stderr_buf.lock().clone();
                    warn!(
                        track_id = self.track_id,
                        ?status,
                        stderr = %err_text.trim(),
                        "ffmpeg Opus encoder exited with non-zero status"
                    );
                }
                Ok(_) => {}
                Err(e) => {
                    warn!(track_id = self.track_id, error = %e, "failed waiting on ffmpeg Opus child");
                }
            }
        } else {
            let _ = active.child.kill();
            let _ = active.child.wait();
            drop(active.item_rx);
            if let Some(t) = active.reader_thread.take() {
                let _ = t.join();
            }
            if let Some(t) = active.stderr_thread.take() {
                let _ = t.join();
            }
        }

        remaining
    }
}

impl AudioEncoder for FfmpegOpusEncoder {
    fn name(&self) -> &str {
        "ffmpeg-opus"
    }

    fn codec(&self) -> AudioCodec {
        AudioCodec::Opus
    }

    fn init(
        &mut self,
        track_id: u8,
        kind: AudioTrackKind,
        sample_rate: u32,
        channels: u16,
        bitrate_kbps: u32,
    ) -> Result<()> {
        let _ = self.shutdown_active(false);

        if sample_rate == 0 {
            return Err(ClipError::InvalidArgument(
                "Opus encoder sample_rate must be > 0".to_string(),
            ));
        }
        if !matches!(channels, 1 | 2) {
            return Err(ClipError::InvalidArgument(format!(
                "Opus encoder supports 1 or 2 channels, got {channels}"
            )));
        }

        let ffmpeg = self
            .ffmpeg_path
            .clone()
            .or_else(find_ffmpeg)
            .ok_or_else(|| {
                ClipError::Encoder("ffmpeg executable not found for Opus encoding".to_string())
            })?;

        let clamped_bitrate = bitrate_kbps.clamp(16, 510);

        let mut cmd = Command::new(&ffmpeg);
        cliprs_common::force_english_locale(&mut cmd);
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "f32le",
                "-ar",
                &OPUS_SAMPLE_RATE.to_string(),
                "-ac",
                &channels.to_string(),
                "-i",
                "pipe:0",
                "-c:a",
                "libopus",
                "-b:a",
                &format!("{clamped_bitrate}k"),
                "-vbr",
                "on",
                "-application",
                "audio",
                "-frame_duration",
                "20",
                "-page_duration",
                "20000",
                "-flush_packets",
                "1",
                "-f",
                "ogg",
                "pipe:1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| ClipError::Encoder(format!("failed to spawn ffmpeg Opus encoder: {e}")))?;

        let stdin = child.stdin.take().ok_or_else(|| {
            let _ = child.kill();
            let _ = child.wait();
            ClipError::Encoder("failed to capture ffmpeg Opus stdin".to_string())
        })?;
        let mut stdout = child.stdout.take().ok_or_else(|| {
            let _ = child.kill();
            let _ = child.wait();
            ClipError::Encoder("failed to capture ffmpeg Opus stdout".to_string())
        })?;
        let stderr = child.stderr.take();

        let (item_tx, item_rx) = mpsc::channel::<OpusPipeItem>();
        let reader_thread = thread::Builder::new()
            .name(format!("cliprs-opus-out-{track_id}"))
            .spawn(move || {
                let mut parser = OggPacketParser::new();
                let mut buf = [0u8; 8192];
                let mut seen_head = false;
                let mut seen_tags = false;
                loop {
                    match stdout.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            for pkt in parser.push(&buf[..n]) {
                                if !seen_head && pkt.starts_with(b"OpusHead") {
                                    seen_head = true;
                                    if item_tx.send(OpusPipeItem::Head(pkt)).is_err() {
                                        return;
                                    }
                                } else if !seen_tags && pkt.starts_with(b"OpusTags") {
                                    seen_tags = true;
                                } else if item_tx.send(OpusPipeItem::Packet(pkt)).is_err() {
                                    return;
                                }
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            })
            .map_err(|e| {
                let _ = child.kill();
                let _ = child.wait();
                ClipError::Encoder(format!("failed to spawn ffmpeg Opus stdout reader: {e}"))
            })?;

        let stderr_buf = Arc::new(Mutex::new(String::new()));
        let stderr_thread = stderr.and_then(|mut err_pipe| {
            let sink = Arc::clone(&stderr_buf);
            thread::Builder::new()
                .name(format!("cliprs-opus-err-{track_id}"))
                .spawn(move || {
                    let mut text = String::new();
                    let _ = err_pipe.read_to_string(&mut text);
                    if !text.is_empty() {
                        *sink.lock() = text;
                    }
                })
                .ok()
        });

        debug!(
            track_id,
            ?kind,
            input_sample_rate = sample_rate,
            opus_sample_rate = OPUS_SAMPLE_RATE,
            channels,
            bitrate_kbps = clamped_bitrate,
            ffmpeg = %ffmpeg.display(),
            "initialized streaming ffmpeg libopus encoder"
        );

        self.track_id = track_id;
        self.kind = kind;
        self.channels = channels;
        self.bitrate_kbps = clamped_bitrate;
        self.opus_head = None;
        self.active = Some(ActiveOpusPipe {
            child,
            stdin: Some(stdin),
            item_rx,
            reader_thread: Some(reader_thread),
            stderr_thread,
            stderr_buf,
            resampler: None,
            stdin_buf: Vec::with_capacity(960 * usize::from(channels) * 4),
            first_pts_us: None,
            emitted_samples: 0,
            total_input_frames: 0,
        });
        Ok(())
    }

    fn encode(&mut self, frame: &AudioPcmFrame) -> Result<Vec<EncodedAudioPacket>> {
        if frame.samples.is_empty() {
            return Ok(self.drain_ready_packets());
        }

        let target_channels = self.channels;
        let active = self.active.as_mut().ok_or_else(|| {
            ClipError::Encoder("FfmpegOpusEncoder::encode called before init()".to_string())
        })?;

        let base_pts_us = *active.first_pts_us.get_or_insert(frame.pts_us);
        let ch = usize::from(target_channels);
        if active.total_input_frames > 0 {
            let expected_pts_us = base_pts_us
                .saturating_add(samples_to_us(active.total_input_frames, OPUS_SAMPLE_RATE) as i64);
            let gap_us = frame.pts_us.saturating_sub(expected_pts_us);
            if gap_us > AUDIO_GAP_PAD_THRESHOLD_US {
                let capped_us = gap_us.min(MAX_GAP_PAD_US) as u128;
                let mut gap_frames =
                    ((capped_us * u128::from(OPUS_SAMPLE_RATE)) / 1_000_000u128) as u64;
                if gap_frames > 0 {
                    let stdin = active.stdin.as_mut().ok_or_else(|| {
                        ClipError::Encoder("ffmpeg Opus encoder stdin already closed".to_string())
                    })?;
                    let zero_chunk_bytes = vec![0u8; 4096 * ch * 4];
                    while gap_frames > 0 {
                        let step_frames = gap_frames.min(4096) as usize;
                        let byte_len = step_frames * ch * 4;
                        stdin
                            .write_all(&zero_chunk_bytes[..byte_len])
                            .map_err(|e| {
                                let err_text = active.stderr_buf.lock().clone();
                                ClipError::Encoder(format!(
                                "failed writing silence bridge to ffmpeg Opus encoder: {e} ({})",
                                err_text.trim()
                            ))
                            })?;
                        active.total_input_frames =
                            active.total_input_frames.saturating_add(step_frames as u64);
                        gap_frames -= step_frames as u64;
                    }
                }
            }
        }

        let adapted_owned: Vec<f32>;
        let channel_matched: &[f32] = if frame.channels != target_channels {
            adapted_owned = adapt_channels(&frame.samples, frame.channels, target_channels)?;
            &adapted_owned
        } else {
            &frame.samples
        };

        let resampled_owned: Vec<f32>;
        let ready_samples: &[f32] = if frame.sample_rate != OPUS_SAMPLE_RATE {
            let needs_new = active.resampler.as_ref().is_none_or(|r| {
                r.in_rate() != frame.sample_rate
                    || r.out_rate() != OPUS_SAMPLE_RATE
                    || r.channels() != target_channels
            });
            if needs_new {
                active.resampler = Some(LinearResampler::new(
                    frame.sample_rate,
                    OPUS_SAMPLE_RATE,
                    target_channels,
                )?);
            }
            let mut tmp = Vec::new();
            if let Some(resampler) = active.resampler.as_mut() {
                resampler.process(channel_matched, &mut tmp);
            }
            resampled_owned = tmp;
            &resampled_owned
        } else {
            channel_matched
        };

        let frames_written = (ready_samples.len() / ch) as u64;
        if frames_written > 0 {
            let sample_count = (frames_written as usize) * ch;
            active.stdin_buf.clear();
            active.stdin_buf.reserve(sample_count * 4);
            for &s in &ready_samples[..sample_count] {
                let clamped = if s.is_finite() {
                    s.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                active.stdin_buf.extend_from_slice(&clamped.to_le_bytes());
            }

            let stdin = active.stdin.as_mut().ok_or_else(|| {
                ClipError::Encoder("ffmpeg Opus encoder stdin already closed".to_string())
            })?;
            stdin.write_all(&active.stdin_buf).map_err(|e| {
                let err_text = active.stderr_buf.lock().clone();
                ClipError::Encoder(format!(
                    "failed writing PCM to ffmpeg Opus encoder: {e} ({})",
                    err_text.trim()
                ))
            })?;
            let _ = stdin.flush();
            active.total_input_frames = active.total_input_frames.saturating_add(frames_written);
        }

        Ok(self.drain_ready_packets())
    }

    fn flush(&mut self) -> Result<Vec<EncodedAudioPacket>> {
        Ok(self.shutdown_active(true))
    }
}

impl Drop for FfmpegOpusEncoder {
    fn drop(&mut self) {
        let _ = self.shutdown_active(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_ogg_page(segments: &[&[u8]]) -> Vec<u8> {
        let mut page = Vec::new();
        page.extend_from_slice(b"OggS");
        page.push(0); // version
        page.push(0); // header_type
        page.extend_from_slice(&0u64.to_le_bytes()); // granule_position
        page.extend_from_slice(&1u32.to_le_bytes()); // serial
        page.extend_from_slice(&0u32.to_le_bytes()); // seq
        page.extend_from_slice(&0u32.to_le_bytes()); // crc (unchecked in parser)
        page.push(segments.len() as u8);
        for seg in segments {
            page.push(seg.len() as u8);
        }
        for seg in segments {
            page.extend_from_slice(seg);
        }
        page
    }

    #[test]
    fn ogg_parser_reconstructs_split_and_multi_packet_pages() {
        let part1 = vec![0xAAu8; 255];
        let part2 = vec![0xBBu8; 10];
        let second = b"second".as_slice();
        let mut stream = b"noise".to_vec();
        stream.extend(build_ogg_page(&[&part1]));
        stream.extend(build_ogg_page(&[&part2, second]));

        let mut parser = OggPacketParser::new();
        let mut packets = Vec::new();
        for chunk in stream.chunks(7) {
            packets.extend(parser.push(chunk));
        }

        assert_eq!(packets.len(), 2);
        assert_eq!(packets[0].len(), 265);
        assert!(packets[0][..255].iter().all(|&b| b == 0xAA));
        assert!(packets[0][255..].iter().all(|&b| b == 0xBB));
        assert_eq!(&packets[1][..], b"second");
    }

    #[test]
    fn opus_toc_reports_expected_20ms_frame_samples() {
        // config 31 (CELT FB 20 ms), stereo, code 0 (1 frame) -> 0xFC
        assert_eq!(opus_packet_samples(&[0xFC, 0x00]), 960);
        // config 13 (Hybrid SWB 20 ms), 1 frame -> 960
        assert_eq!(opus_packet_samples(&[(13 << 3), 0x00]), 960);
        // config 31, code 1 (2 equal frames) -> 1920
        assert_eq!(opus_packet_samples(&[0xFD, 0x00]), 1920);
    }

    #[test]
    fn ffmpeg_opus_encoder_emits_opus_head_and_raw_packets() {
        if find_ffmpeg().is_none() {
            return;
        }
        let mut enc = FfmpegOpusEncoder::new();
        enc.init(1, AudioTrackKind::GameSystem, 48_000, 2, 128)
            .expect("init opus encoder");

        let mut samples = Vec::with_capacity(48_000 * 2);
        for i in 0..48_000 {
            let s = ((i as f32) * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.2;
            samples.push(s);
            samples.push(s);
        }

        let mut packets = Vec::new();
        for (idx, chunk) in samples.chunks(960 * 2).enumerate() {
            let frame = AudioPcmFrame {
                track_id: 1,
                kind: AudioTrackKind::GameSystem,
                pts_us: (idx as i64) * 20_000,
                sample_rate: 48_000,
                channels: 2,
                samples: chunk.to_vec(),
            };
            packets.extend(enc.encode(&frame).expect("encode opus chunk"));
        }
        packets.extend(enc.flush().expect("flush opus encoder"));

        assert!(!packets.is_empty(), "expected Opus packets from ffmpeg");
        assert!(packets.iter().all(|p| p.codec == AudioCodec::Opus));
        let head = packets
            .iter()
            .find_map(|p| p.audio_specific_config.as_ref())
            .expect("OpusHead CodecPrivate should be attached");
        assert!(head.starts_with(b"OpusHead"));
        assert_eq!(packets[0].sample_rate, 48_000);
        assert_eq!(packets[0].channels, 2);
    }
}
