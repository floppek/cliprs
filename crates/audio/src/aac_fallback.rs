//! Cross-platform AAC-LC (`ffmpeg` pipe) and raw PCM audio encoders, plus factory selection.
//!
//! - [`FfmpegAacEncoder`]: Streams raw interleaved `f32le` PCM into `ffmpeg` stdin and
//!   parses `-f adts` stdout via [`AdtsFrameParser`] to emit raw ADTS-stripped AAC-LC
//!   access units (`EncodedAudioPacket`) with canonical ISO 14496-3 `AudioSpecificConfig`.
//! - [`PcmAudioEncoder`]: Pure-Rust zero-dependency fallback emitting 1024-sample signed
//!   16-bit little-endian PCM packets (`AudioCodec::Pcm`) when `ffmpeg` is absent or when
//!   PCM output is requested.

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

use crate::clock::samples_to_us;
use crate::dsp::{
    aac_lc_audio_specific_config, adapt_channels, f32_to_i16_le_bytes, AdtsFrameParser,
    LinearResampler, AAC_FRAME_SAMPLES,
};

/// Locate an executable `ffmpeg` binary via [`cliprs_common::find_ffmpeg`].
pub use cliprs_common::find_ffmpeg;

/// Forward timestamp gap threshold (80 ms) above which missing audio intervals are bridged
/// with digital silence so encoded AAC/PCM timelines never drift ahead of video after capture
/// dropouts or system pauses.
const AUDIO_GAP_PAD_THRESHOLD_US: i64 = 80_000;

/// Maximum silence bridge duration inserted for a single timestamp jump (5 seconds), bounding
/// memory/pipe writes even if a caller passes synthetic non-contiguous timestamps.
const MAX_GAP_PAD_US: i64 = 5_000_000;

struct ActiveFfmpegPipe {
    child: Child,
    stdin: Option<ChildStdin>,
    packet_rx: Receiver<Bytes>,
    reader_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<()>>,
    stderr_buf: Arc<Mutex<String>>,
    resampler: Option<LinearResampler>,
    stdin_buf: Vec<u8>,
    first_pts_us: Option<i64>,
    emitted_frames: u64,
    total_input_frames: u64,
}

/// Real-time streaming AAC-LC audio encoder backed by an `ffmpeg` subprocess.
///
/// Feeds raw interleaved `f32le` PCM on stdin and reads `-f adts` on stdout, stripping
/// ADTS headers so every emitted [`EncodedAudioPacket`] contains a raw AAC-LC access unit
/// paired with its 2-byte ISO 14496-3 `AudioSpecificConfig`.
pub struct FfmpegAacEncoder {
    ffmpeg_path: Option<PathBuf>,
    track_id: u8,
    kind: AudioTrackKind,
    sample_rate: u32,
    channels: u16,
    bitrate_kbps: u32,
    asc: Option<Bytes>,
    active: Option<ActiveFfmpegPipe>,
}

impl Default for FfmpegAacEncoder {
    fn default() -> Self {
        Self::new()
    }
}

impl FfmpegAacEncoder {
    /// Construct an uninitialized `FfmpegAacEncoder` using the auto-discovered `ffmpeg` binary.
    pub fn new() -> Self {
        Self {
            ffmpeg_path: find_ffmpeg(),
            track_id: AudioTrackKind::GameSystem.default_track_id(),
            kind: AudioTrackKind::GameSystem,
            sample_rate: 48_000,
            channels: 2,
            bitrate_kbps: 192,
            asc: None,
            active: None,
        }
    }

    /// Construct an uninitialized `FfmpegAacEncoder` using an explicit `ffmpeg` executable path.
    pub fn with_ffmpeg_path(path: PathBuf) -> Self {
        let mut encoder = Self::new();
        encoder.ffmpeg_path = Some(path);
        encoder
    }

    fn build_packet(
        &self,
        raw_aac: Bytes,
        first_pts_us: i64,
        frame_index: u64,
    ) -> EncodedAudioPacket {
        let pts_us = first_pts_us.saturating_add(samples_to_us(
            frame_index.saturating_mul(AAC_FRAME_SAMPLES as u64),
            self.sample_rate,
        ) as i64);
        let next_pts_us = first_pts_us.saturating_add(samples_to_us(
            frame_index
                .saturating_add(1)
                .saturating_mul(AAC_FRAME_SAMPLES as u64),
            self.sample_rate,
        ) as i64);
        let frame_duration_us = u64::try_from(next_pts_us.saturating_sub(pts_us))
            .unwrap_or_else(|_| samples_to_us(AAC_FRAME_SAMPLES as u64, self.sample_rate))
            .max(1);

        EncodedAudioPacket {
            track_id: self.track_id,
            kind: self.kind,
            pts_us,
            duration_us: frame_duration_us,
            sample_rate: self.sample_rate,
            channels: self.channels,
            codec: AudioCodec::Aac,
            data: raw_aac,
            audio_specific_config: self.asc.clone(),
        }
    }

    fn drain_ready_packets(&mut self) -> Vec<EncodedAudioPacket> {
        let mut ready_raw = Vec::new();
        let (base_pts, start_idx) = {
            let Some(active) = self.active.as_mut() else {
                return Vec::new();
            };
            let base = active.first_pts_us.unwrap_or(0);
            let start = active.emitted_frames;
            while let Ok(raw_aac) = active.packet_rx.try_recv() {
                active.emitted_frames = active.emitted_frames.saturating_add(1);
                ready_raw.push(raw_aac);
            }
            (base, start)
        };

        ready_raw
            .into_iter()
            .enumerate()
            .map(|(offset, raw_aac)| {
                self.build_packet(raw_aac, base_pts, start_idx.saturating_add(offset as u64))
            })
            .collect()
    }

    fn shutdown_active(&mut self, wait_gracefully: bool) -> Vec<EncodedAudioPacket> {
        let mut remaining = Vec::new();
        let Some(mut active) = self.active.take() else {
            return remaining;
        };

        // Close stdin so ffmpeg flushes its internal AAC encoder buffers and exits.
        drop(active.stdin.take());

        if wait_gracefully {
            let base_pts = active.first_pts_us.unwrap_or(0);
            while let Ok(raw_aac) = active.packet_rx.recv() {
                let idx = active.emitted_frames;
                active.emitted_frames = active.emitted_frames.saturating_add(1);
                remaining.push(self.build_packet(raw_aac, base_pts, idx));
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
                        "ffmpeg AAC encoder exited with non-zero status"
                    );
                }
                Ok(_) => {}
                Err(e) => {
                    warn!(track_id = self.track_id, error = %e, "failed waiting on ffmpeg AAC child");
                }
            }
        } else {
            let _ = active.child.kill();
            let _ = active.child.wait();
            drop(active.packet_rx);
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

impl AudioEncoder for FfmpegAacEncoder {
    fn name(&self) -> &str {
        "ffmpeg-aac"
    }

    fn codec(&self) -> AudioCodec {
        AudioCodec::Aac
    }

    fn init(
        &mut self,
        track_id: u8,
        kind: AudioTrackKind,
        sample_rate: u32,
        channels: u16,
        bitrate_kbps: u32,
    ) -> Result<()> {
        // Shut down any prior active pipe cleanly.
        let _ = self.shutdown_active(false);

        if sample_rate == 0 {
            return Err(ClipError::InvalidArgument(
                "AAC encoder sample_rate must be > 0".to_string(),
            ));
        }
        if !matches!(channels, 1 | 2) {
            return Err(ClipError::InvalidArgument(format!(
                "AAC encoder supports 1 or 2 channels, got {channels}"
            )));
        }

        let ffmpeg = self
            .ffmpeg_path
            .clone()
            .or_else(find_ffmpeg)
            .ok_or_else(|| {
                ClipError::Encoder("ffmpeg executable not found for AAC encoding".to_string())
            })?;

        let clamped_bitrate = bitrate_kbps.clamp(32, 512);
        let asc = aac_lc_audio_specific_config(sample_rate, channels)?;

        let mut child = Command::new(&ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "f32le",
                "-ar",
                &sample_rate.to_string(),
                "-ac",
                &channels.to_string(),
                "-i",
                "pipe:0",
                "-c:a",
                "aac",
                "-profile:a",
                "aac_low",
                "-b:a",
                &format!("{clamped_bitrate}k"),
                "-flush_packets",
                "1",
                "-f",
                "adts",
                "pipe:1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| ClipError::Encoder(format!("failed to spawn ffmpeg AAC encoder: {e}")))?;

        let stdin = child.stdin.take().ok_or_else(|| {
            let _ = child.kill();
            let _ = child.wait();
            ClipError::Encoder("failed to capture ffmpeg AAC stdin".to_string())
        })?;
        let mut stdout = child.stdout.take().ok_or_else(|| {
            let _ = child.kill();
            let _ = child.wait();
            ClipError::Encoder("failed to capture ffmpeg AAC stdout".to_string())
        })?;
        let stderr = child.stderr.take();

        let (packet_tx, packet_rx) = mpsc::channel::<Bytes>();
        let reader_thread = thread::Builder::new()
            .name(format!("cliprs-aac-out-{track_id}"))
            .spawn(move || {
                let mut parser = AdtsFrameParser::new();
                let mut buf = [0u8; 8192];
                loop {
                    match stdout.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            for raw_aac in parser.push(&buf[..n]) {
                                if packet_tx.send(raw_aac).is_err() {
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
                ClipError::Encoder(format!("failed to spawn ffmpeg AAC stdout reader: {e}"))
            })?;

        let stderr_buf = Arc::new(Mutex::new(String::new()));
        let stderr_thread = stderr.and_then(|mut err_pipe| {
            let sink = Arc::clone(&stderr_buf);
            thread::Builder::new()
                .name(format!("cliprs-aac-err-{track_id}"))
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
            sample_rate,
            channels,
            bitrate_kbps = clamped_bitrate,
            ffmpeg = %ffmpeg.display(),
            "initialized streaming ffmpeg AAC-LC encoder"
        );

        self.track_id = track_id;
        self.kind = kind;
        self.sample_rate = sample_rate;
        self.channels = channels;
        self.bitrate_kbps = clamped_bitrate;
        self.asc = Some(asc);
        self.active = Some(ActiveFfmpegPipe {
            child,
            stdin: Some(stdin),
            packet_rx,
            reader_thread: Some(reader_thread),
            stderr_thread,
            stderr_buf,
            resampler: None,
            stdin_buf: Vec::with_capacity(AAC_FRAME_SAMPLES * usize::from(channels) * 4),
            first_pts_us: None,
            emitted_frames: 0,
            total_input_frames: 0,
        });
        Ok(())
    }

    fn encode(&mut self, frame: &AudioPcmFrame) -> Result<Vec<EncodedAudioPacket>> {
        if frame.samples.is_empty() {
            return Ok(self.drain_ready_packets());
        }

        let target_rate = self.sample_rate;
        let target_channels = self.channels;

        let active = self.active.as_mut().ok_or_else(|| {
            ClipError::Encoder("FfmpegAacEncoder::encode called before init()".to_string())
        })?;

        let base_pts_us = *active.first_pts_us.get_or_insert(frame.pts_us);

        // If capture stalled or paused and `frame.pts_us` jumped forward past the expected
        // sample timeline, bridge the missing interval with exact digital silence so AAC-LC
        // packet PTS remains locked to video without audible drift.
        let ch = usize::from(target_channels);
        if active.total_input_frames > 0 {
            let expected_pts_us = base_pts_us
                .saturating_add(samples_to_us(active.total_input_frames, target_rate) as i64);
            let gap_us = frame.pts_us.saturating_sub(expected_pts_us);
            if gap_us > AUDIO_GAP_PAD_THRESHOLD_US {
                let capped_us = gap_us.min(MAX_GAP_PAD_US) as u128;
                let mut gap_frames = ((capped_us * u128::from(target_rate)) / 1_000_000u128) as u64;
                if gap_frames > 0 {
                    let stdin = active.stdin.as_mut().ok_or_else(|| {
                        ClipError::Encoder("ffmpeg AAC encoder stdin already closed".to_string())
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
                                    "failed writing silence bridge to ffmpeg AAC encoder: {e} ({})",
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

        // Adapt channel count if incoming frame differs from initialized channel layout.
        let adapted_owned: Vec<f32>;
        let channel_matched: &[f32] = if frame.channels != target_channels {
            adapted_owned = adapt_channels(&frame.samples, frame.channels, target_channels)?;
            &adapted_owned
        } else {
            &frame.samples
        };

        // Resample if incoming frame sample rate differs from initialized sample rate.
        let resampled_owned: Vec<f32>;
        let ready_samples: &[f32] = if frame.sample_rate != target_rate {
            let needs_new = active.resampler.as_ref().is_none_or(|r| {
                r.in_rate() != frame.sample_rate
                    || r.out_rate() != target_rate
                    || r.channels() != target_channels
            });
            if needs_new {
                active.resampler = Some(LinearResampler::new(
                    frame.sample_rate,
                    target_rate,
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
                ClipError::Encoder("ffmpeg AAC encoder stdin already closed".to_string())
            })?;
            stdin.write_all(&active.stdin_buf).map_err(|e| {
                let err_text = active.stderr_buf.lock().clone();
                ClipError::Encoder(format!(
                    "failed writing PCM to ffmpeg AAC encoder: {e} ({})",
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

    fn audio_specific_config(&self) -> Option<Bytes> {
        self.asc.clone()
    }
}

impl Drop for FfmpegAacEncoder {
    fn drop(&mut self) {
        let _ = self.shutdown_active(false);
    }
}

/// Pure-Rust zero-dependency PCM (`s16le`) fallback encoder emitting 1024-sample packets.
///
/// Used when `AudioCodec::Pcm` is explicitly requested or when no native AAC encoder or
/// `ffmpeg` binary is available on a non-Windows host.
pub struct PcmAudioEncoder {
    initialized: bool,
    track_id: u8,
    kind: AudioTrackKind,
    sample_rate: u32,
    channels: u16,
    pending_f32: Vec<f32>,
    resampler: Option<LinearResampler>,
    first_pts_us: Option<i64>,
    emitted_samples: u64,
}

impl Default for PcmAudioEncoder {
    fn default() -> Self {
        Self::new()
    }
}

impl PcmAudioEncoder {
    pub fn new() -> Self {
        Self {
            initialized: false,
            track_id: AudioTrackKind::GameSystem.default_track_id(),
            kind: AudioTrackKind::GameSystem,
            sample_rate: 48_000,
            channels: 2,
            pending_f32: Vec::with_capacity(AAC_FRAME_SAMPLES * 4),
            resampler: None,
            first_pts_us: None,
            emitted_samples: 0,
        }
    }

    fn emit_chunk(&mut self, samples: &[f32]) -> EncodedAudioPacket {
        let ch = usize::from(self.channels);
        let frame_count = (samples.len() / ch) as u64;
        let base_pts = self.first_pts_us.unwrap_or(0);
        let pts_us =
            base_pts.saturating_add(samples_to_us(self.emitted_samples, self.sample_rate) as i64);
        let duration_us = samples_to_us(frame_count, self.sample_rate);
        self.emitted_samples = self.emitted_samples.saturating_add(frame_count);

        let mut bytes = Vec::with_capacity(samples.len() * 2);
        f32_to_i16_le_bytes(samples, &mut bytes);

        EncodedAudioPacket {
            track_id: self.track_id,
            kind: self.kind,
            pts_us,
            duration_us,
            sample_rate: self.sample_rate,
            channels: self.channels,
            codec: AudioCodec::Pcm,
            data: Bytes::from(bytes),
            audio_specific_config: None,
        }
    }
}

impl AudioEncoder for PcmAudioEncoder {
    fn name(&self) -> &str {
        "pcm-s16le"
    }

    fn codec(&self) -> AudioCodec {
        AudioCodec::Pcm
    }

    fn init(
        &mut self,
        track_id: u8,
        kind: AudioTrackKind,
        sample_rate: u32,
        channels: u16,
        _bitrate_kbps: u32,
    ) -> Result<()> {
        if sample_rate == 0 {
            return Err(ClipError::InvalidArgument(
                "PCM encoder sample_rate must be > 0".to_string(),
            ));
        }
        if !matches!(channels, 1 | 2) {
            return Err(ClipError::InvalidArgument(format!(
                "PCM encoder supports 1 or 2 channels, got {channels}"
            )));
        }

        self.initialized = true;
        self.track_id = track_id;
        self.kind = kind;
        self.sample_rate = sample_rate;
        self.channels = channels;
        self.pending_f32.clear();
        self.resampler = None;
        self.first_pts_us = None;
        self.emitted_samples = 0;
        Ok(())
    }

    fn encode(&mut self, frame: &AudioPcmFrame) -> Result<Vec<EncodedAudioPacket>> {
        if !self.initialized {
            return Err(ClipError::Encoder(
                "PcmAudioEncoder::encode called before init()".to_string(),
            ));
        }
        if frame.samples.is_empty() {
            return Ok(Vec::new());
        }

        let base_pts = *self.first_pts_us.get_or_insert(frame.pts_us);
        let ch = usize::from(self.channels);
        let queued_frames = self
            .emitted_samples
            .saturating_add((self.pending_f32.len() / ch) as u64);
        if queued_frames > 0 {
            let expected_pts_us =
                base_pts.saturating_add(samples_to_us(queued_frames, self.sample_rate) as i64);
            let gap_us = frame.pts_us.saturating_sub(expected_pts_us);
            if gap_us > AUDIO_GAP_PAD_THRESHOLD_US {
                let capped_us = gap_us.min(MAX_GAP_PAD_US) as u128;
                let gap_frames =
                    ((capped_us * u128::from(self.sample_rate)) / 1_000_000u128) as usize;
                if gap_frames > 0 {
                    self.pending_f32
                        .resize(self.pending_f32.len() + gap_frames * ch, 0.0);
                }
            }
        }

        let adapted = if frame.channels != self.channels {
            adapt_channels(&frame.samples, frame.channels, self.channels)?
        } else {
            frame.samples.clone()
        };

        if frame.sample_rate != self.sample_rate {
            let needs_new = self.resampler.as_ref().is_none_or(|r| {
                r.in_rate() != frame.sample_rate
                    || r.out_rate() != self.sample_rate
                    || r.channels() != self.channels
            });
            if needs_new {
                self.resampler = Some(LinearResampler::new(
                    frame.sample_rate,
                    self.sample_rate,
                    self.channels,
                )?);
            }
            if let Some(resampler) = self.resampler.as_mut() {
                resampler.process(&adapted, &mut self.pending_f32);
            }
        } else {
            self.pending_f32.extend_from_slice(&adapted);
        }

        let packet_samples = AAC_FRAME_SAMPLES * usize::from(self.channels);
        let mut out = Vec::new();
        while self.pending_f32.len() >= packet_samples {
            let chunk: Vec<f32> = self.pending_f32.drain(..packet_samples).collect();
            out.push(self.emit_chunk(&chunk));
        }

        Ok(out)
    }

    fn flush(&mut self) -> Result<Vec<EncodedAudioPacket>> {
        if !self.initialized || self.pending_f32.is_empty() {
            return Ok(Vec::new());
        }
        let leftover = std::mem::take(&mut self.pending_f32);
        let ch = usize::from(self.channels);
        let aligned_len = (leftover.len() / ch) * ch;
        if aligned_len == 0 {
            return Ok(Vec::new());
        }
        Ok(vec![self.emit_chunk(&leftover[..aligned_len])])
    }
}

/// Create the best available uninitialized [`AudioEncoder`] for `codec` on the current platform.
///
/// - On Windows + `AudioCodec::Aac`: returns native Media Foundation [`crate::windows::mf_aac::MfAacEncoder`].
/// - On non-Windows + `AudioCodec::Aac`: returns [`FfmpegAacEncoder`] when `ffmpeg` is available,
///   otherwise falls back cleanly to [`PcmAudioEncoder`].
/// - For `AudioCodec::Pcm`: returns [`PcmAudioEncoder`].
pub fn create_audio_encoder(codec: AudioCodec) -> Result<Box<dyn AudioEncoder>> {
    match codec {
        AudioCodec::Aac => {
            #[cfg(target_os = "windows")]
            {
                Ok(Box::new(crate::windows::mf_aac::MfAacEncoder::new()))
            }

            #[cfg(not(target_os = "windows"))]
            {
                if find_ffmpeg().is_some() {
                    Ok(Box::new(FfmpegAacEncoder::new()))
                } else {
                    warn!("ffmpeg not found on PATH; falling back to PcmAudioEncoder");
                    Ok(Box::new(PcmAudioEncoder::new()))
                }
            }
        }
        AudioCodec::Pcm => Ok(Box::new(PcmAudioEncoder::new())),
        AudioCodec::Opus => Err(ClipError::PlatformUnsupported(
            "Opus audio encoding is not yet supported; select AudioCodec::Aac or AudioCodec::Pcm"
                .to_string(),
        )),
    }
}

/// Create and initialize the best available [`AudioEncoder`] for a specific track,
/// automatically falling back to `FfmpegAacEncoder` / `PcmAudioEncoder` if primary AAC
/// initialization fails at runtime.
pub fn create_initialized_audio_encoder(
    codec: AudioCodec,
    track_id: u8,
    kind: AudioTrackKind,
    sample_rate: u32,
    channels: u16,
    bitrate_kbps: u32,
) -> Result<Box<dyn AudioEncoder>> {
    let mut primary = create_audio_encoder(codec)?;
    match primary.init(track_id, kind, sample_rate, channels, bitrate_kbps) {
        Ok(()) => Ok(primary),
        Err(primary_err) if codec == AudioCodec::Aac => {
            warn!(
                track_id,
                ?kind,
                encoder = primary.name(),
                error = %primary_err,
                "primary AAC encoder failed to initialize; attempting fallback"
            );

            #[cfg(target_os = "windows")]
            if find_ffmpeg().is_some() {
                let mut ff = FfmpegAacEncoder::new();
                if ff
                    .init(track_id, kind, sample_rate, channels, bitrate_kbps)
                    .is_ok()
                {
                    return Ok(Box::new(ff));
                }
            }

            let mut pcm = PcmAudioEncoder::new();
            pcm.init(track_id, kind, sample_rate, channels, bitrate_kbps)?;
            Ok(Box::new(pcm))
        }
        Err(err) => Err(err),
    }
}
