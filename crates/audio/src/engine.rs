//! Multi-track audio capture, live RNNoise denoising, and encoding coordinator.
//!
//! [`MultiTrackAudioEngine`] runs each enabled audio track (`GameSystem` = track 1,
//! `Microphone` = track 2, optional `VoiceChat` = track 3) on its own lightweight worker
//! thread, piping captured PCM -> optional live [`RnnoiseProcessor`] -> live gain/mute ->
//! [`AudioEncoder`] -> bounded channel or callback synchronized to a shared [`SharedMediaClock`].

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use cliprs_common::{
    AudioCaptureBackend, AudioConfig, AudioEncoder, AudioPcmFrame, AudioTrackKind,
    AudioTrackSettings, ClipError, EncodedAudioPacket, Result,
};
use crossbeam_channel::{bounded, Receiver, Sender};
use parking_lot::RwLock;
use tracing::{debug, info, warn};

use crate::aac_fallback::create_initialized_audio_encoder;
use crate::clock::SharedMediaClock;
use crate::dsp::{apply_track_gain, RnnoiseProcessor};
#[cfg(not(any(target_os = "windows", target_os = "linux")))]
use crate::synthetic::SilenceAudioCaptureBackend;
use crate::synthetic::{send_drop_oldest, SyntheticAudioCaptureBackend};

/// Default bounded output packet queue capacity shared across active tracks.
const DEFAULT_OUTPUT_QUEUE_CAPACITY: usize = 256;

/// Capture poll timeout inside each track worker thread (`20 ms`).
const CAPTURE_POLL_TIMEOUT: Duration = Duration::from_millis(20);

/// Callback type for receiving encoded audio packets from [`MultiTrackAudioEngine`].
pub type AudioPacketCallback = Arc<dyn Fn(EncodedAudioPacket) + Send + Sync>;

/// Configuration options for starting a [`MultiTrackAudioEngine`].
#[derive(Debug, Clone)]
pub struct AudioEngineOptions {
    pub config: AudioConfig,
    pub clock: SharedMediaClock,
    /// Optional target game PID used on Windows when `config.game_only_loopback == true`.
    pub target_game_pid: Option<u32>,
    /// Force [`SyntheticAudioCaptureBackend`] even on Windows (useful for deterministic tests).
    pub force_synthetic: bool,
    /// Bounded output channel capacity when no custom callback is provided.
    pub queue_capacity: usize,
    /// When `true` (default), individual track init/start failures are logged and skipped so
    /// e.g. a missing microphone does not disable system/game audio capture.
    pub best_effort_tracks: bool,
}

impl AudioEngineOptions {
    pub fn new(config: AudioConfig, clock: SharedMediaClock) -> Self {
        Self {
            config,
            clock,
            target_game_pid: None,
            force_synthetic: false,
            queue_capacity: DEFAULT_OUTPUT_QUEUE_CAPACITY,
            best_effort_tracks: true,
        }
    }
}

/// Custom capture + encoder specification for a single track passed to
/// [`MultiTrackAudioEngine::start_with_tracks`].
pub struct AudioTrackSpec {
    pub capture: Box<dyn AudioCaptureBackend>,
    pub encoder: Box<dyn AudioEncoder>,
    pub settings: AudioTrackSettings,
}

/// Runtime counters reported by [`MultiTrackAudioEngine::stats`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioEngineStats {
    pub packets_emitted_total: u64,
    pub packets_dropped_total: u64,
    pub packets_by_track: HashMap<u8, u64>,
}

enum PacketOutput {
    Channel {
        tx: Sender<EncodedAudioPacket>,
        drop_rx: Receiver<EncodedAudioPacket>,
    },
    Callback(AudioPacketCallback),
}

impl PacketOutput {
    fn emit(&self, packet: EncodedAudioPacket, dropped_counter: &AtomicU64) {
        match self {
            Self::Channel { tx, drop_rx } => {
                if !send_drop_oldest(tx, drop_rx, packet) {
                    dropped_counter.fetch_add(1, Ordering::Relaxed);
                }
            }
            Self::Callback(cb) => cb(packet),
        }
    }
}

struct TrackWorkerHandle {
    track_id: u8,
    kind: AudioTrackKind,
    live_settings: Arc<RwLock<AudioTrackSettings>>,
    packets_emitted: Arc<AtomicU64>,
    worker: Option<JoinHandle<()>>,
}

/// Create the platform-native [`AudioCaptureBackend`] for `kind`.
///
/// - When `force_synthetic == true`: constructs [`SyntheticAudioCaptureBackend`] (used only for
///   `CaptureTarget::TestPattern` and deterministic unit tests).
/// - On Windows (`force_synthetic == false`): constructs [`crate::windows::WasapiCaptureBackend`].
/// - On macOS (`force_synthetic == false`):
///   - `GameSystem`: native ScreenCaptureKit system audio ([`crate::macos::MacOsSckAudioBackend`])
///   - `Microphone`: native CoreAudio `cpal` input ([`crate::macos::MacOsMicAudioBackend`])
///   - `VoiceChat`: [`SilenceAudioCaptureBackend`] (per-process loopback is Windows 10/11 only)
/// - On other non-Windows targets (`force_synthetic == false`): constructs
///   [`SilenceAudioCaptureBackend`] (never buzzing synthetic sine tones).
pub fn create_platform_capture_backend(
    kind: AudioTrackKind,
    config: &AudioConfig,
    target_game_pid: Option<u32>,
    clock: SharedMediaClock,
    force_synthetic: bool,
) -> Box<dyn AudioCaptureBackend> {
    if force_synthetic {
        return Box::new(SyntheticAudioCaptureBackend::new(kind, clock));
    }

    #[cfg(target_os = "windows")]
    {
        use crate::windows::WasapiCaptureBackend;
        let backend = match kind {
            AudioTrackKind::GameSystem => {
                let pid = if config.game_only_loopback {
                    target_game_pid
                } else {
                    None
                };
                WasapiCaptureBackend::game_system(config.game_system.device_id.clone(), pid, clock)
            }
            AudioTrackKind::Microphone => {
                WasapiCaptureBackend::microphone(config.microphone.device_id.clone(), clock)
            }
            AudioTrackKind::VoiceChat => {
                WasapiCaptureBackend::voice_chat(config.voice_chat.process_names.clone(), clock)
            }
        };
        Box::new(backend)
    }

    #[cfg(target_os = "macos")]
    {
        let _ = target_game_pid;
        match kind {
            AudioTrackKind::GameSystem => {
                Box::new(crate::macos::MacOsSckAudioBackend::new(kind, clock))
            }
            AudioTrackKind::Microphone => Box::new(crate::macos::MacOsMicAudioBackend::new(
                config.microphone.device_id.clone(),
                clock,
            )),
            AudioTrackKind::VoiceChat => {
                info!(
                    "Track 3 (VoiceChat) per-process loopback is Windows 10/11 only; \
                     capturing silent zero frames on macOS"
                );
                Box::new(SilenceAudioCaptureBackend::new(kind, clock))
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        let _ = (config, target_game_pid);
        Box::new(crate::linux::PulseSource::new(kind, clock))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        let _ = (config, target_game_pid);
        Box::new(SilenceAudioCaptureBackend::new(kind, clock))
    }
}

/// Coordinates simultaneous multi-track audio capture, live RNNoise denoising, gain/mute,
/// and AAC/PCM encoding synchronized to one [`SharedMediaClock`].
pub struct MultiTrackAudioEngine {
    clock: SharedMediaClock,
    stop_flag: Arc<AtomicBool>,
    running: bool,
    receiver: Option<Receiver<EncodedAudioPacket>>,
    dropped_counter: Arc<AtomicU64>,
    tracks: Vec<TrackWorkerHandle>,
}

impl MultiTrackAudioEngine {
    /// Start multi-track capture and encoding using platform backends and an internal
    /// bounded output channel accessible via [`Self::receiver`].
    pub fn start(config: &AudioConfig, clock: SharedMediaClock) -> Result<Self> {
        Self::start_with_options(AudioEngineOptions::new(config.clone(), clock), None)
    }

    /// Start multi-track capture and encoding using platform backends, delivering every
    /// [`EncodedAudioPacket`] directly to `callback`.
    pub fn start_with_callback(
        config: &AudioConfig,
        clock: SharedMediaClock,
        callback: impl Fn(EncodedAudioPacket) + Send + Sync + 'static,
    ) -> Result<Self> {
        Self::start_with_options(
            AudioEngineOptions::new(config.clone(), clock),
            Some(Arc::new(callback)),
        )
    }

    /// Start multi-track capture and encoding with explicit [`AudioEngineOptions`] and
    /// optional packet delivery callback.
    pub fn start_with_options(
        options: AudioEngineOptions,
        callback: Option<AudioPacketCallback>,
    ) -> Result<Self> {
        options.config.validate()?;

        let mut specs = Vec::new();
        let mut last_init_err: Option<ClipError> = None;
        let track_defs = [
            (AudioTrackKind::GameSystem, &options.config.game_system),
            (AudioTrackKind::Microphone, &options.config.microphone),
            (AudioTrackKind::VoiceChat, &options.config.voice_chat),
        ];

        for (kind, settings) in track_defs {
            if !settings.enabled {
                continue;
            }
            #[cfg(target_os = "linux")]
            if !options.force_synthetic && kind == AudioTrackKind::VoiceChat {
                warn!(
                    "Track 3 (VoiceChat) per-process loopback requires Windows; skipping on Linux"
                );
                continue;
            }
            let track_id = kind.default_track_id();
            let capture = create_platform_capture_backend(
                kind,
                &options.config,
                options.target_game_pid,
                options.clock.clone(),
                options.force_synthetic,
            );
            let encoder = match create_initialized_audio_encoder(
                options.config.codec,
                track_id,
                kind,
                options.config.sample_rate,
                options.config.channels,
                options.config.bitrate_kbps,
            ) {
                Ok(enc) => enc,
                Err(err) if options.best_effort_tracks => {
                    warn!(
                        track_id,
                        ?kind,
                        error = %err,
                        "failed to initialize audio encoder for track; continuing with remaining tracks"
                    );
                    last_init_err = Some(err);
                    continue;
                }
                Err(err) => return Err(err),
            };
            specs.push(AudioTrackSpec {
                capture,
                encoder,
                settings: settings.clone(),
            });
        }

        if specs.is_empty() {
            if let Some(err) = last_init_err {
                return Err(err);
            }
        }

        Self::start_with_tracks_with_policy(
            &options.config,
            options.clock,
            specs,
            options.queue_capacity,
            callback,
            options.best_effort_tracks,
        )
    }

    /// Start the engine with caller-supplied capture backends and encoders (strict mode:
    /// any single track startup failure aborts and returns `Err`).
    pub fn start_with_tracks(
        config: &AudioConfig,
        clock: SharedMediaClock,
        tracks: Vec<AudioTrackSpec>,
        queue_capacity: usize,
        callback: Option<AudioPacketCallback>,
    ) -> Result<Self> {
        Self::start_with_tracks_with_policy(config, clock, tracks, queue_capacity, callback, false)
    }

    /// Start the engine with caller-supplied tracks and an explicit failure-isolation policy.
    ///
    /// When `best_effort` is `true`, a track whose `capture.start()` fails is logged and
    /// skipped so healthy tracks keep recording; `Err` is returned only if every requested
    /// track fails to start.
    pub fn start_with_tracks_with_policy(
        config: &AudioConfig,
        clock: SharedMediaClock,
        tracks: Vec<AudioTrackSpec>,
        queue_capacity: usize,
        callback: Option<AudioPacketCallback>,
        best_effort: bool,
    ) -> Result<Self> {
        config.validate()?;

        let (output, receiver) = match callback {
            Some(cb) => (Arc::new(PacketOutput::Callback(cb)), None),
            None => {
                let (tx, rx) = bounded::<EncodedAudioPacket>(queue_capacity.max(16));
                let drop_rx = rx.clone();
                (Arc::new(PacketOutput::Channel { tx, drop_rx }), Some(rx))
            }
        };

        let stop_flag = Arc::new(AtomicBool::new(false));
        let dropped_counter = Arc::new(AtomicU64::new(0));
        let requested_count = tracks.len();
        let mut last_start_err: Option<ClipError> = None;
        let mut handles: Vec<TrackWorkerHandle> = Vec::with_capacity(requested_count);

        for mut spec in tracks {
            let track_id = spec.capture.track_id();
            let kind = spec.capture.track_kind();

            // Pass raw capture settings into the capture backend (`noise_suppression = false`,
            // `muted = false`, `gain_db = 0.0`) so `MultiTrackAudioEngine` owns live RNNoise
            // and live mute/gain adjustments with zero double-processing.
            let mut raw_capture_settings = spec.settings.clone();
            raw_capture_settings.noise_suppression = false;
            raw_capture_settings.muted = false;
            raw_capture_settings.gain_db = 0.0;

            if let Err(err) =
                spec.capture
                    .start(config.sample_rate, config.channels, &raw_capture_settings)
            {
                if best_effort {
                    warn!(
                        track_id,
                        ?kind,
                        error = %err,
                        "failed to start audio capture for track; continuing with remaining tracks"
                    );
                    last_start_err = Some(err);
                    continue;
                }
                // Cleanly stop any already-started tracks before returning error.
                stop_flag.store(true, Ordering::Release);
                for mut started in handles {
                    if let Some(worker) = started.worker.take() {
                        let _ = worker.join();
                    }
                }
                return Err(err);
            }

            let live_settings = Arc::new(RwLock::new(spec.settings));
            let worker_settings = Arc::clone(&live_settings);
            let packets_emitted = Arc::new(AtomicU64::new(0));
            let worker_emitted = Arc::clone(&packets_emitted);
            let worker_stop = Arc::clone(&stop_flag);
            let worker_output = Arc::clone(&output);
            let worker_dropped = Arc::clone(&dropped_counter);
            let sample_rate = config.sample_rate;

            let worker = thread::Builder::new()
                .name(format!("cliprs-audio-t{track_id}"))
                .spawn(move || {
                    run_track_worker(
                        track_id,
                        kind,
                        sample_rate,
                        spec.capture,
                        spec.encoder,
                        worker_settings,
                        worker_stop,
                        worker_output,
                        worker_emitted,
                        worker_dropped,
                    );
                })
                .map_err(|e| {
                    stop_flag.store(true, Ordering::Release);
                    for mut started in handles.drain(..) {
                        if let Some(w) = started.worker.take() {
                            let _ = w.join();
                        }
                    }
                    ClipError::Audio(format!(
                        "failed to spawn audio track worker {track_id}: {e}"
                    ))
                })?;

            handles.push(TrackWorkerHandle {
                track_id,
                kind,
                live_settings,
                packets_emitted,
                worker: Some(worker),
            });
        }

        if requested_count > 0 && handles.is_empty() {
            if let Some(err) = last_start_err {
                return Err(err);
            }
        }

        info!(
            active_tracks = handles.len(),
            sample_rate = config.sample_rate,
            channels = config.channels,
            codec = %config.codec,
            "MultiTrackAudioEngine started"
        );

        Ok(Self {
            clock,
            stop_flag,
            running: true,
            receiver,
            dropped_counter,
            tracks: handles,
        })
    }

    /// Return the shared monotonic media clock synchronized across all active tracks.
    pub fn clock(&self) -> SharedMediaClock {
        self.clock.clone()
    }

    /// Return the bounded packet receiver when started without a custom callback.
    pub fn receiver(&self) -> Option<&Receiver<EncodedAudioPacket>> {
        self.receiver.as_ref()
    }

    /// Return the list of active track kinds managed by this engine.
    pub fn active_tracks(&self) -> Vec<AudioTrackKind> {
        self.tracks.iter().map(|t| t.kind).collect()
    }

    /// Whether the engine is currently running.
    pub fn is_running(&self) -> bool {
        self.running && !self.stop_flag.load(Ordering::Acquire)
    }

    /// Live-toggle mute on a running track without restarting audio capture.
    pub fn set_track_muted(&self, kind: AudioTrackKind, muted: bool) {
        if let Some(track) = self.tracks.iter().find(|t| t.kind == kind) {
            track.live_settings.write().muted = muted;
        }
    }

    /// Live-update gain in dB (clamped to `-60.0..=24.0`) on a running track.
    pub fn set_track_gain_db(&self, kind: AudioTrackKind, gain_db: f32) {
        if let Some(track) = self.tracks.iter().find(|t| t.kind == kind) {
            if gain_db.is_finite() {
                track.live_settings.write().gain_db = gain_db.clamp(-60.0, 24.0);
            }
        }
    }

    /// Live-toggle pure-Rust RNNoise noise suppression on a running track.
    pub fn set_track_noise_suppression(&self, kind: AudioTrackKind, enabled: bool) {
        if let Some(track) = self.tracks.iter().find(|t| t.kind == kind) {
            track.live_settings.write().noise_suppression = enabled;
        }
    }

    /// Snapshot current live settings for `kind`, if active.
    pub fn track_settings(&self, kind: AudioTrackKind) -> Option<AudioTrackSettings> {
        self.tracks
            .iter()
            .find(|t| t.kind == kind)
            .map(|t| t.live_settings.read().clone())
    }

    /// Snapshot current emitted/dropped packet counts across all tracks.
    pub fn stats(&self) -> AudioEngineStats {
        let mut by_track = HashMap::with_capacity(self.tracks.len());
        let mut total = 0u64;
        for track in &self.tracks {
            let count = track.packets_emitted.load(Ordering::Relaxed);
            by_track.insert(track.track_id, count);
            total = total.saturating_add(count);
        }
        AudioEngineStats {
            packets_emitted_total: total,
            packets_dropped_total: self.dropped_counter.load(Ordering::Relaxed),
            packets_by_track: by_track,
        }
    }

    /// Stop all capture tracks, flush encoders so remaining packets are emitted, and join
    /// all worker threads cleanly. Idempotent.
    pub fn stop(&mut self) -> Result<()> {
        if !self.running {
            return Ok(());
        }
        self.running = false;
        self.stop_flag.store(true, Ordering::Release);

        for track in &mut self.tracks {
            if let Some(worker) = track.worker.take() {
                let _ = worker.join();
            }
        }

        info!(
            stats = ?self.stats(),
            "MultiTrackAudioEngine stopped cleanly"
        );
        Ok(())
    }
}

impl Drop for MultiTrackAudioEngine {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[allow(clippy::too_many_arguments)]
fn run_track_worker(
    track_id: u8,
    kind: AudioTrackKind,
    target_rate: u32,
    mut capture: Box<dyn AudioCaptureBackend>,
    mut encoder: Box<dyn AudioEncoder>,
    live_settings: Arc<RwLock<AudioTrackSettings>>,
    stop_flag: Arc<AtomicBool>,
    output: Arc<PacketOutput>,
    packets_emitted: Arc<AtomicU64>,
    dropped_counter: Arc<AtomicU64>,
) {
    // Ensure this worker thread has a properly paired thread-local COM MTA initialization on
    // Windows for the full lifetime of the capture & Media Foundation encoder loop.
    #[cfg(target_os = "windows")]
    let _com = match crate::windows::ComGuard::new() {
        Ok(guard) => Some(guard),
        Err(err) => {
            warn!(track_id, ?kind, error = %err, "failed to initialize COM MTA on audio track worker");
            None
        }
    };

    debug!(
        track_id,
        ?kind,
        capture = capture.name(),
        encoder = encoder.name(),
        "audio track worker started"
    );

    let mut rnnoise: Option<RnnoiseProcessor> = None;
    let mut was_muted = false;
    let mut last_pts_us: i64 = 0;

    while !stop_flag.load(Ordering::Acquire) {
        let frame_opt = match capture.next_frame(CAPTURE_POLL_TIMEOUT) {
            Ok(opt) => opt,
            Err(err) => {
                warn!(track_id, ?kind, error = %err, "audio capture next_frame error");
                break;
            }
        };

        let Some(mut frame) = frame_opt else {
            continue;
        };

        if frame.samples.is_empty() {
            continue;
        }

        let settings = live_settings.read().clone();

        if settings.noise_suppression {
            let needs_init = rnnoise.as_ref().is_none_or(|p| {
                p.input_sample_rate() != frame.sample_rate
                    || p.output_sample_rate() != target_rate
                    || p.channels() != frame.channels
            });
            if needs_init {
                match RnnoiseProcessor::with_output_rate(
                    frame.sample_rate,
                    target_rate,
                    frame.channels,
                ) {
                    Ok(proc) => rnnoise = Some(proc),
                    Err(err) => {
                        warn!(track_id, ?kind, error = %err, "failed to initialize RnnoiseProcessor");
                        rnnoise = None;
                    }
                }
            }

            if settings.muted {
                // On transition into mute, reset RNNoise FIFOs and state so unmuting later
                // never emits stale buffered pre-mute audio as an audible pop/burst.
                if !was_muted {
                    if let Some(proc) = rnnoise.as_mut() {
                        proc.reset();
                    }
                }
                frame.samples.fill(0.0);
            } else if let Some(proc) = rnnoise.as_mut() {
                if let Err(err) = proc.process_frame_in_place(&mut frame) {
                    warn!(track_id, ?kind, error = %err, "RnnoiseProcessor failed on frame");
                }
            }
        } else if rnnoise.is_some() {
            // Release RNN state when user toggles noise suppression off.
            rnnoise = None;
        }
        was_muted = settings.muted;

        if frame.samples.is_empty() {
            continue;
        }

        apply_track_gain(&mut frame.samples, &settings);
        last_pts_us = frame.pts_us;

        match encoder.encode(&frame) {
            Ok(packets) => {
                for pkt in packets {
                    packets_emitted.fetch_add(1, Ordering::Relaxed);
                    output.emit(pkt, &dropped_counter);
                }
            }
            Err(err) => {
                warn!(track_id, ?kind, error = %err, "audio encoder encode() failed");
            }
        }
    }

    // Stop capture first, then flush any buffered RNNoise samples and drain the encoder.
    let _ = capture.stop();

    if let Some(mut proc) = rnnoise.take() {
        let proc_channels = proc.channels();
        let mut tail = proc.flush();
        if !tail.is_empty() {
            let settings = live_settings.read().clone();
            apply_track_gain(&mut tail, &settings);
            let tail_frame = AudioPcmFrame {
                track_id,
                kind,
                pts_us: last_pts_us.saturating_add(1),
                sample_rate: target_rate,
                channels: proc_channels,
                samples: tail,
            };
            if let Ok(packets) = encoder.encode(&tail_frame) {
                for pkt in packets {
                    packets_emitted.fetch_add(1, Ordering::Relaxed);
                    output.emit(pkt, &dropped_counter);
                }
            }
        }
    }

    match encoder.flush() {
        Ok(packets) => {
            for pkt in packets {
                packets_emitted.fetch_add(1, Ordering::Relaxed);
                output.emit(pkt, &dropped_counter);
            }
        }
        Err(err) => {
            warn!(track_id, ?kind, error = %err, "audio encoder flush() failed");
        }
    }

    debug!(
        track_id,
        ?kind,
        emitted = packets_emitted.load(Ordering::Relaxed),
        "audio track worker stopped"
    );
}
