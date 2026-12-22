//! Deterministic cross-platform synthetic multi-track audio capture backend.
//!
//! Produces real-time paced interleaved `f32` PCM sine waves with distinct frequencies per
//! [`AudioTrackKind`] (`220 Hz` GameSystem, `440 Hz` Microphone with optional RNNoise pass,
//! `660 Hz` VoiceChat), synchronized to a shared [`SharedMediaClock`].

use std::f32::consts::TAU;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cliprs_common::{
    AudioCaptureBackend, AudioPcmFrame, AudioTrackKind, AudioTrackSettings, ClipError, Result,
};
use crossbeam_channel::{bounded, Receiver, RecvTimeoutError, Sender, TrySendError};
use tracing::debug;

use crate::clock::{samples_to_us, SharedMediaClock};
use crate::dsp::{apply_track_gain, RnnoiseProcessor, RNNOISE_SAMPLE_RATE};

/// Default bounded PCM channel capacity (~640 ms at 10 ms chunks).
const DEFAULT_QUEUE_CAPACITY: usize = 64;

/// Default subtle sine amplitude (~-15 dBFS) so multi-track test clips sound pleasant.
const DEFAULT_AMPLITUDE: f32 = 0.18;

/// Default tone frequency (Hz) for a given [`AudioTrackKind`].
pub const fn default_frequency_for_track(kind: AudioTrackKind) -> f32 {
    match kind {
        AudioTrackKind::GameSystem => 220.0,
        AudioTrackKind::Microphone => 440.0,
        AudioTrackKind::VoiceChat => 660.0,
    }
}

/// Push `item` onto a bounded `crossbeam_channel`, evicting the oldest queued item on
/// backpressure so audio capture threads never block.
pub(crate) fn send_drop_oldest<T>(tx: &Sender<T>, rx: &Receiver<T>, item: T) -> bool {
    match tx.try_send(item) {
        Ok(()) => true,
        Err(TrySendError::Full(item)) => {
            let _ = rx.try_recv();
            tx.try_send(item).is_ok()
        }
        Err(TrySendError::Disconnected(_)) => false,
    }
}

struct ActiveSynthetic {
    stop_flag: Arc<AtomicBool>,
    rx: Receiver<AudioPcmFrame>,
    worker: Option<JoinHandle<()>>,
}

/// Paced cross-platform [`AudioCaptureBackend`] generating clean distinct sine waves per track.
pub struct SyntheticAudioCaptureBackend {
    name: &'static str,
    track_id: u8,
    kind: AudioTrackKind,
    clock: SharedMediaClock,
    frequency_hz: f32,
    amplitude: f32,
    queue_capacity: usize,
    paced: bool,
    active: Option<ActiveSynthetic>,
}

impl SyntheticAudioCaptureBackend {
    /// Create a synthetic audio capture backend using the track kind's default ID (`1`/`2`/`3`)
    /// and distinct sine frequency (`220 Hz` / `440 Hz` / `660 Hz`).
    pub fn new(kind: AudioTrackKind, clock: SharedMediaClock) -> Self {
        Self::with_track_id(kind.default_track_id(), kind, clock)
    }

    /// Create a synthetic audio capture backend with an explicit 1-based `track_id`.
    pub fn with_track_id(track_id: u8, kind: AudioTrackKind, clock: SharedMediaClock) -> Self {
        let name = match kind {
            AudioTrackKind::GameSystem => "synthetic-game-system",
            AudioTrackKind::Microphone => "synthetic-microphone",
            AudioTrackKind::VoiceChat => "synthetic-voice-chat",
        };
        Self {
            name,
            track_id,
            kind,
            clock,
            frequency_hz: default_frequency_for_track(kind),
            amplitude: DEFAULT_AMPLITUDE,
            queue_capacity: DEFAULT_QUEUE_CAPACITY,
            paced: true,
            active: None,
        }
    }

    /// Override the generated sine wave frequency in Hz.
    pub fn with_frequency_hz(mut self, frequency_hz: f32) -> Self {
        if frequency_hz.is_finite() && frequency_hz > 0.0 {
            self.frequency_hz = frequency_hz;
        }
        self
    }

    /// Override the peak sine wave amplitude (`0.0..=1.0`).
    pub fn with_amplitude(mut self, amplitude: f32) -> Self {
        if amplitude.is_finite() {
            self.amplitude = amplitude.clamp(0.0, 1.0);
        }
        self
    }

    /// Enable or disable real-time wall-clock pacing (enabled by default).
    pub fn with_paced(mut self, paced: bool) -> Self {
        self.paced = paced;
        self
    }

    /// Shared media clock used to timestamp generated PCM frames.
    pub fn clock(&self) -> SharedMediaClock {
        self.clock.clone()
    }
}

impl AudioCaptureBackend for SyntheticAudioCaptureBackend {
    fn name(&self) -> &str {
        self.name
    }

    fn track_kind(&self) -> AudioTrackKind {
        self.kind
    }

    fn track_id(&self) -> u8 {
        self.track_id
    }

    fn start(
        &mut self,
        sample_rate: u32,
        channels: u16,
        settings: &AudioTrackSettings,
    ) -> Result<()> {
        if self.active.is_some() {
            self.stop()?;
        }

        if sample_rate == 0 {
            return Err(ClipError::InvalidArgument(
                "synthetic audio sample_rate must be > 0".to_string(),
            ));
        }
        if !matches!(channels, 1 | 2) {
            return Err(ClipError::InvalidArgument(format!(
                "synthetic audio supports 1 or 2 channels, got {channels}"
            )));
        }

        let mut rnnoise = if settings.noise_suppression {
            Some(RnnoiseProcessor::with_output_rate(
                sample_rate,
                sample_rate,
                channels,
            )?)
        } else {
            None
        };

        let (tx, rx) = bounded::<AudioPcmFrame>(self.queue_capacity.max(4));
        let drop_rx = rx.clone();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop_flag);

        let track_id = self.track_id;
        let kind = self.kind;
        let clock = self.clock.clone();
        let frequency_hz = self.frequency_hz;
        let amplitude = self.amplitude;
        let paced = self.paced;
        let track_settings = settings.clone();

        // 10 ms chunks (480 samples @ 48 kHz, 441 samples @ 44.1 kHz).
        let frames_per_chunk = ((sample_rate as usize) / 100).max(1);
        let chunk_duration =
            Duration::from_micros(samples_to_us(frames_per_chunk as u64, sample_rate));

        let thread_name = format!("cliprs-synth-a{track_id}");
        let worker = thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                debug!(
                    track_id,
                    ?kind,
                    sample_rate,
                    channels,
                    frequency_hz,
                    rnnoise = rnnoise.is_some(),
                    "starting synthetic audio capture worker"
                );

                let ch = usize::from(channels);
                let start_instant = Instant::now();
                let base_pts_us = clock.elapsed_us_at(start_instant).max(0);
                let mut total_generated_frames: u64 = 0;
                let mut emitted_frames: u64 = 0;
                let mut phase: f32 = 0.0;
                let phase_inc = TAU * frequency_hz / (sample_rate as f32);
                let mut chunk_idx: u64 = 0;

                while !worker_stop.load(Ordering::Acquire) {
                    let mut samples = Vec::with_capacity(frames_per_chunk * ch);

                    if track_settings.muted {
                        samples.resize(frames_per_chunk * ch, 0.0);
                        phase = (phase + phase_inc * frames_per_chunk as f32) % TAU;
                    } else {
                        for _ in 0..frames_per_chunk {
                            let val = phase.sin() * amplitude;
                            phase += phase_inc;
                            if phase >= TAU {
                                phase -= TAU;
                            }
                            for c in 0..ch {
                                // Subtle L/R phase offset for stereo separation while keeping
                                // identical amplitude envelope.
                                let s = if c == 0 { val } else { val * 0.96 };
                                samples.push(s);
                            }
                        }
                    }

                    let processed = if let Some(denoiser) = rnnoise.as_mut() {
                        if track_settings.muted {
                            samples
                        } else {
                            let mut out = denoiser.process(&samples);
                            apply_track_gain(&mut out, &track_settings);
                            out
                        }
                    } else {
                        apply_track_gain(&mut samples, &track_settings);
                        samples
                    };

                    total_generated_frames =
                        total_generated_frames.saturating_add(frames_per_chunk as u64);

                    if !processed.is_empty() {
                        let out_frames = (processed.len() / ch) as u64;
                        let out_rate = if rnnoise.is_some() {
                            // `RnnoiseProcessor::with_output_rate` outputs `sample_rate`.
                            sample_rate
                        } else {
                            sample_rate
                        };
                        let _ = RNNOISE_SAMPLE_RATE; // documents 48kHz internal RNNoise domain
                        let pts_us = base_pts_us
                            .saturating_add(samples_to_us(emitted_frames, out_rate) as i64);
                        emitted_frames = emitted_frames.saturating_add(out_frames);

                        let frame = AudioPcmFrame {
                            track_id,
                            kind,
                            pts_us,
                            sample_rate: out_rate,
                            channels,
                            samples: processed,
                        };
                        if !send_drop_oldest(&tx, &drop_rx, frame) {
                            break;
                        }
                    }

                    chunk_idx = chunk_idx.saturating_add(1);
                    if paced {
                        let next_deadline = start_instant
                            + chunk_duration
                                .saturating_mul(chunk_idx.min(u64::from(u32::MAX)) as u32);
                        sleep_until_or_stop(next_deadline, &worker_stop);
                    }
                }

                debug!(
                    track_id,
                    ?kind,
                    total_generated_frames,
                    emitted_frames,
                    "synthetic audio capture worker stopped"
                );
            })
            .map_err(|e| {
                ClipError::Audio(format!("failed to spawn synthetic audio worker: {e}"))
            })?;

        self.active = Some(ActiveSynthetic {
            stop_flag,
            rx,
            worker: Some(worker),
        });
        Ok(())
    }

    fn next_frame(&mut self, timeout: Duration) -> Result<Option<AudioPcmFrame>> {
        let Some(active) = self.active.as_ref() else {
            return Ok(None);
        };

        match active.rx.recv_timeout(timeout) {
            Ok(frame) => Ok(Some(frame)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Ok(None),
        }
    }

    fn stop(&mut self) -> Result<()> {
        if let Some(mut active) = self.active.take() {
            active.stop_flag.store(true, Ordering::Release);
            drop(active.rx);
            if let Some(worker) = active.worker.take() {
                let _ = worker.join();
            }
        }
        Ok(())
    }

    fn is_running(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| !a.stop_flag.load(Ordering::Acquire))
    }
}

impl Drop for SyntheticAudioCaptureBackend {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// Paced cross-platform [`AudioCaptureBackend`] emitting exact digital silence (`0.0_f32`)
/// synchronized to a shared [`SharedMediaClock`].
///
/// Used as a clean, glitch-free fallback whenever real OS audio capture is unavailable or
/// denied permission (e.g. macOS Screen Recording / Microphone permission denied, or Track 3
/// voice-chat process loopback on non-Windows platforms) so user recordings NEVER contain
/// buzzing synthetic sine waves.
pub struct SilenceAudioCaptureBackend {
    name: &'static str,
    track_id: u8,
    kind: AudioTrackKind,
    clock: SharedMediaClock,
    queue_capacity: usize,
    paced: bool,
    active: Option<ActiveSynthetic>,
}

impl SilenceAudioCaptureBackend {
    /// Create a silent capture backend using `kind`'s default 1-based track ID (`1`/`2`/`3`).
    pub fn new(kind: AudioTrackKind, clock: SharedMediaClock) -> Self {
        Self::with_track_id(kind.default_track_id(), kind, clock)
    }

    /// Create a silent capture backend with an explicit 1-based `track_id`.
    pub fn with_track_id(track_id: u8, kind: AudioTrackKind, clock: SharedMediaClock) -> Self {
        let name = match kind {
            AudioTrackKind::GameSystem => "silence-game-system",
            AudioTrackKind::Microphone => "silence-microphone",
            AudioTrackKind::VoiceChat => "silence-voice-chat",
        };
        Self {
            name,
            track_id,
            kind,
            clock,
            queue_capacity: DEFAULT_QUEUE_CAPACITY,
            paced: true,
            active: None,
        }
    }

    /// Enable or disable real-time wall-clock pacing (enabled by default).
    pub fn with_paced(mut self, paced: bool) -> Self {
        self.paced = paced;
        self
    }

    /// Shared media clock used to timestamp generated silent PCM frames.
    pub fn clock(&self) -> SharedMediaClock {
        self.clock.clone()
    }
}

impl AudioCaptureBackend for SilenceAudioCaptureBackend {
    fn name(&self) -> &str {
        self.name
    }

    fn track_kind(&self) -> AudioTrackKind {
        self.kind
    }

    fn track_id(&self) -> u8 {
        self.track_id
    }

    fn start(
        &mut self,
        sample_rate: u32,
        channels: u16,
        _settings: &AudioTrackSettings,
    ) -> Result<()> {
        if self.active.is_some() {
            self.stop()?;
        }

        if sample_rate == 0 {
            return Err(ClipError::InvalidArgument(
                "silence audio sample_rate must be > 0".to_string(),
            ));
        }
        if !matches!(channels, 1 | 2) {
            return Err(ClipError::InvalidArgument(format!(
                "silence audio supports 1 or 2 channels, got {channels}"
            )));
        }

        let (tx, rx) = bounded::<AudioPcmFrame>(self.queue_capacity.max(4));
        let drop_rx = rx.clone();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop_flag);

        let track_id = self.track_id;
        let kind = self.kind;
        let clock = self.clock.clone();
        let paced = self.paced;

        // 10 ms chunks (480 samples @ 48 kHz, 441 samples @ 44.1 kHz).
        let frames_per_chunk = ((sample_rate as usize) / 100).max(1);
        let chunk_duration =
            Duration::from_micros(samples_to_us(frames_per_chunk as u64, sample_rate));

        let thread_name = format!("cliprs-silence-a{track_id}");
        let worker = thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                debug!(
                    track_id,
                    ?kind,
                    sample_rate,
                    channels,
                    "starting silent audio capture worker"
                );

                let ch = usize::from(channels);
                let sample_count = frames_per_chunk * ch;
                let start_instant = Instant::now();
                let base_pts_us = clock.elapsed_us_at(start_instant).max(0);
                let mut emitted_frames: u64 = 0;
                let mut chunk_idx: u64 = 0;

                while !worker_stop.load(Ordering::Acquire) {
                    let pts_us = base_pts_us
                        .saturating_add(samples_to_us(emitted_frames, sample_rate) as i64);
                    emitted_frames = emitted_frames.saturating_add(frames_per_chunk as u64);

                    let frame = AudioPcmFrame {
                        track_id,
                        kind,
                        pts_us,
                        sample_rate,
                        channels,
                        samples: vec![0.0_f32; sample_count],
                    };
                    if !send_drop_oldest(&tx, &drop_rx, frame) {
                        break;
                    }

                    chunk_idx = chunk_idx.saturating_add(1);
                    if paced {
                        let next_deadline = start_instant
                            + chunk_duration
                                .saturating_mul(chunk_idx.min(u64::from(u32::MAX)) as u32);
                        sleep_until_or_stop(next_deadline, &worker_stop);
                    }
                }

                debug!(
                    track_id,
                    ?kind,
                    emitted_frames,
                    "silent audio capture worker stopped"
                );
            })
            .map_err(|e| ClipError::Audio(format!("failed to spawn silence audio worker: {e}")))?;

        self.active = Some(ActiveSynthetic {
            stop_flag,
            rx,
            worker: Some(worker),
        });
        Ok(())
    }

    fn next_frame(&mut self, timeout: Duration) -> Result<Option<AudioPcmFrame>> {
        let Some(active) = self.active.as_ref() else {
            return Ok(None);
        };

        match active.rx.recv_timeout(timeout) {
            Ok(frame) => Ok(Some(frame)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Ok(None),
        }
    }

    fn stop(&mut self) -> Result<()> {
        if let Some(mut active) = self.active.take() {
            active.stop_flag.store(true, Ordering::Release);
            drop(active.rx);
            if let Some(worker) = active.worker.take() {
                let _ = worker.join();
            }
        }
        Ok(())
    }

    fn is_running(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| !a.stop_flag.load(Ordering::Acquire))
    }
}

impl Drop for SilenceAudioCaptureBackend {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn sleep_until_or_stop(deadline: Instant, stop_flag: &AtomicBool) {
    const MAX_SLICE: Duration = Duration::from_millis(5);
    while !stop_flag.load(Ordering::Acquire) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let remaining = deadline.saturating_duration_since(now);
        thread::sleep(remaining.min(MAX_SLICE));
    }
}
