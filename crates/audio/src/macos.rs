//! Native macOS multi-track audio capture and CoreAudio device enumeration.
//!
//! - **Track 1 (`GameSystem`)**: [`MacOsSckAudioBackend`] captures real system/desktop audio
//!   via Apple's ScreenCaptureKit (`SCStream` with `capturesAudio = YES`,
//!   `excludesCurrentProcessAudio = YES`, minimal 16x16 1fps dummy video) bridged through
//!   `src/macos_sck.m`. Both non-interleaved (planar float32, ScreenCaptureKit's native format)
//!   and interleaved PCM layouts are handled cleanly. If Screen Recording permission is denied
//!   or ScreenCaptureKit is unavailable, falls back seamlessly to silent zero frames
//!   ([`SilenceAudioCaptureBackend`]) with a `tracing::warn!` — never synthetic sine waves.
//! - **Track 2 (`Microphone`)**: [`MacOsMicAudioBackend`] captures real microphone input via
//!   `cpal` CoreAudio, supporting arbitrary native sample rates (44.1 / 48 / 96 kHz, etc.),
//!   channel counts (mono / stereo / multi-channel), and sample formats, resampling cleanly to
//!   the target capture format synced to [`SharedMediaClock`]. Falls back cleanly to silence
//!   when no microphone is present or Microphone permission is denied.
//! - **Device Enumeration**: [`enumerate_audio_devices`] enumerates active CoreAudio output
//!   (`render_devices`) and input (`capture_devices`) devices via `cpal::default_host()`.

use std::collections::HashSet;
use std::ffi::{c_char, c_void, CStr};
use std::slice;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cliprs_common::{
    AudioCaptureBackend, AudioPcmFrame, AudioTrackKind, AudioTrackSettings, ClipError, Result,
};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample, Stream, StreamConfig, I24, U24};
use crossbeam_channel::{bounded, Receiver, RecvTimeoutError, Sender};
use parking_lot::Mutex;
use tracing::{debug, info, warn};

use crate::clock::{samples_to_us, SharedMediaClock, TrackPtsTracker};
use crate::devices::{AudioDeviceFlow, AudioDeviceInfo, AudioDeviceList};
use crate::dsp::{
    adapt_channels, apply_track_gain, sanitize_sample, LinearResampler, RnnoiseProcessor,
};
use crate::synthetic::{send_drop_oldest, SilenceAudioCaptureBackend};

/// Bounded PCM frame queue capacity (~640 ms at 10 ms frames).
const MACOS_AUDIO_QUEUE_CAPACITY: usize = 64;

/// If ScreenCaptureKit delivers no audio buffers for this long while healthy (e.g., when no
/// macOS process is currently producing audio), emit paced digital silence keepalive frames
/// so Track 1 stays continuous and timeline-aligned with video.
const SCK_SILENCE_KEEPALIVE_THRESHOLD: Duration = Duration::from_millis(60);

// =========================================================================
// CoreAudio Device Enumeration (cpal)
// =========================================================================

/// Enumerate active macOS CoreAudio output (`render_devices`) and input (`capture_devices`)
/// endpoints via `cpal::default_host()`.
pub fn enumerate_audio_devices() -> Result<AudioDeviceList> {
    let host = cpal::default_host();

    let default_render_id = host
        .default_output_device()
        .and_then(|d| device_stable_id(&d));
    let default_capture_id = host
        .default_input_device()
        .and_then(|d| device_stable_id(&d));

    let mut render_devices = Vec::new();
    let mut seen_render = HashSet::new();
    match host.output_devices() {
        Ok(iter) => {
            for dev in iter {
                let name = device_friendly_name(&dev);
                let id = device_stable_id(&dev).unwrap_or_else(|| name.clone());
                if !seen_render.insert(id.clone()) {
                    continue;
                }
                let is_default = default_render_id.as_deref() == Some(id.as_str());
                render_devices.push(AudioDeviceInfo {
                    id,
                    name,
                    flow: AudioDeviceFlow::Render,
                    is_default,
                });
            }
        }
        Err(err) => {
            warn!(error = %err, "failed to enumerate macOS CoreAudio output devices");
        }
    }

    let mut capture_devices = Vec::new();
    let mut seen_capture = HashSet::new();
    match host.input_devices() {
        Ok(iter) => {
            for dev in iter {
                let name = device_friendly_name(&dev);
                let id = device_stable_id(&dev).unwrap_or_else(|| name.clone());
                if !seen_capture.insert(id.clone()) {
                    continue;
                }
                let is_default = default_capture_id.as_deref() == Some(id.as_str());
                capture_devices.push(AudioDeviceInfo {
                    id,
                    name,
                    flow: AudioDeviceFlow::Capture,
                    is_default,
                });
            }
        }
        Err(err) => {
            warn!(error = %err, "failed to enumerate macOS CoreAudio input devices");
        }
    }

    sort_devices_default_first(&mut render_devices);
    sort_devices_default_first(&mut capture_devices);

    debug!(
        render_count = render_devices.len(),
        capture_count = capture_devices.len(),
        "enumerated macOS CoreAudio endpoints"
    );

    Ok(AudioDeviceList {
        render_devices,
        capture_devices,
    })
}

fn device_stable_id(device: &cpal::Device) -> Option<String> {
    device.id().ok().map(|id| id.to_string())
}

fn device_friendly_name(device: &cpal::Device) -> String {
    // IMPORTANT: Never call `device.to_string()` on a `cpal::Device`! In `cpal 0.18`,
    // `Display::fmt` propagates `description()` failures as `fmt::Error`, which panics
    // inside `ToString::to_string()` on Macs with no input device (where CoreAudio returns
    // `kAudioObjectUnknown`). Always query `description()` safely instead.
    if let Ok(desc) = device.description() {
        let name = desc.name().trim();
        if !name.is_empty() {
            return name.to_string();
        }
    }
    if let Some(id) = device_stable_id(device) {
        return id;
    }
    "CoreAudio Device".to_string()
}

fn sort_devices_default_first(devices: &mut [AudioDeviceInfo]) {
    devices.sort_by(|a, b| {
        b.is_default.cmp(&a.is_default).then_with(|| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
        })
    });
}

fn select_input_device(host: &cpal::Host, requested_id: Option<&str>) -> Option<cpal::Device> {
    let wanted = requested_id.map(str::trim).filter(|s| !s.is_empty());

    if let Some(wanted) = wanted {
        if let Ok(devices) = host.input_devices() {
            let candidates: Vec<cpal::Device> = devices.collect();

            // 1. Exact full cpal DeviceId match (e.g. "coreaudio:<UID>").
            if let Some(dev) = candidates
                .iter()
                .find(|d| device_stable_id(d).as_deref() == Some(wanted))
            {
                return Some(dev.clone());
            }

            // 2. Raw CoreAudio UID match (without "coreaudio:" prefix).
            if let Some(dev) = candidates
                .iter()
                .find(|d| d.id().ok().is_some_and(|id| id.id() == wanted))
            {
                return Some(dev.clone());
            }

            // 3. Exact or case-insensitive friendly name match.
            if let Some(dev) = candidates
                .iter()
                .find(|d| device_friendly_name(d) == wanted)
            {
                return Some(dev.clone());
            }
            if let Some(dev) = candidates
                .iter()
                .find(|d| device_friendly_name(d).eq_ignore_ascii_case(wanted))
            {
                return Some(dev.clone());
            }

            warn!(
                requested_device = wanted,
                "configured macOS microphone device not found; falling back to system default input"
            );
        }
    }

    // Filter out sentinel `kAudioObjectUnknown` handles that `cpal 0.18` can return from
    // `default_input_device()` on desktop Macs (e.g. Mac mini / Mac Studio) with no mic attached.
    host.default_input_device()
        .filter(|d| d.supports_input() && d.default_input_config().is_ok())
        .or_else(|| {
            host.input_devices()
                .ok()
                .and_then(|mut iter| iter.find(|d| d.default_input_config().is_ok()))
        })
}

// =========================================================================
// ScreenCaptureKit System Audio Capture Backend (Track 1: GameSystem)
// =========================================================================

#[repr(C)]
struct CliprsSckAudioStream {
    _private: [u8; 0],
}

type CliprsSckAudioCallback = extern "C" fn(
    interleaved_samples: *const f32,
    frame_count: usize,
    sample_rate: u32,
    channels: u16,
    user_data: *mut c_void,
);

type CliprsSckErrorCallback = extern "C" fn(message: *const c_char, user_data: *mut c_void);

extern "C" {
    fn cliprs_sck_audio_start(
        sample_rate: u32,
        channels: u16,
        audio_cb: CliprsSckAudioCallback,
        error_cb: CliprsSckErrorCallback,
        user_data: *mut c_void,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> *mut CliprsSckAudioStream;

    fn cliprs_sck_audio_stop(handle: *mut CliprsSckAudioStream);

    #[cfg(test)]
    pub(crate) fn cliprs_sck_interleave_planar_f32(
        planes: *const *const f32,
        channels: u16,
        frame_count: usize,
        out_interleaved: *mut f32,
    );

    #[cfg(test)]
    pub(crate) fn cliprs_sck_test_extract_cmsamplebuffer(
        left_or_interleaved: *const f32,
        right_if_planar: *const f32,
        frame_count: usize,
        sample_rate: u32,
        planar: std::ffi::c_int,
        out_interleaved: *mut f32,
        out_capacity_floats: usize,
    ) -> usize;
}

struct SckStreamHandle(*mut CliprsSckAudioStream);

// SAFETY: `CliprsSckAudioStream` is a retained Objective-C object whose lifecycle and callback
// quiescing are internally synchronized via `os_unfair_lock` and serial GCD dispatch queues.
unsafe impl Send for SckStreamHandle {}

struct SckProcessingState {
    resampler: Option<LinearResampler>,
    rnnoise: Option<RnnoiseProcessor>,
}

struct SckCallbackContext {
    track_id: u8,
    kind: AudioTrackKind,
    target_sample_rate: u32,
    target_channels: u16,
    settings: AudioTrackSettings,
    tx: Sender<AudioPcmFrame>,
    drop_rx: Receiver<AudioPcmFrame>,
    pts_tracker: Arc<Mutex<TrackPtsTracker>>,
    state: Mutex<SckProcessingState>,
    frames_captured: Arc<AtomicU64>,
    stream_failed: Arc<AtomicBool>,
    failure_reason: Arc<Mutex<Option<String>>>,
}

extern "C" fn sck_audio_callback(
    interleaved_samples: *const f32,
    frame_count: usize,
    sample_rate: u32,
    channels: u16,
    user_data: *mut c_void,
) {
    let _ = std::panic::catch_unwind(|| {
        if interleaved_samples.is_null()
            || user_data.is_null()
            || frame_count == 0
            || sample_rate == 0
            || channels == 0
        {
            return;
        }

        // SAFETY: `user_data` points to a heap-allocated `SckCallbackContext` kept alive until
        // after `cliprs_sck_audio_stop` quiesces all callbacks under `_cbLock`.
        let ctx = unsafe { &*(user_data as *const SckCallbackContext) };
        let Some(total_samples) = frame_count.checked_mul(usize::from(channels)) else {
            return;
        };
        // SAFETY: `macos_sck.m` passes a valid buffer of `frame_count * channels` floats for the
        // duration of this callback invocation.
        let raw_slice = unsafe { slice::from_raw_parts(interleaved_samples, total_samples) };

        let adapted = if channels != ctx.target_channels {
            match adapt_channels(raw_slice, channels, ctx.target_channels) {
                Ok(v) => v,
                Err(_) => return,
            }
        } else {
            raw_slice.iter().map(|&s| sanitize_sample(s)).collect()
        };

        let mut state = ctx.state.lock();

        let mut samples = if sample_rate != ctx.target_sample_rate {
            let needs_new = state.resampler.as_ref().is_none_or(|r| {
                r.in_rate() != sample_rate
                    || r.out_rate() != ctx.target_sample_rate
                    || r.channels() != ctx.target_channels
            });
            if needs_new {
                state.resampler =
                    LinearResampler::new(sample_rate, ctx.target_sample_rate, ctx.target_channels)
                        .ok();
            }
            let mut out = Vec::new();
            if let Some(resampler) = state.resampler.as_mut() {
                resampler.process(&adapted, &mut out);
            }
            out
        } else {
            adapted
        };

        if let Some(denoiser) = state.rnnoise.as_mut() {
            if ctx.settings.muted {
                samples.fill(0.0);
            } else {
                samples = denoiser.process(&samples);
            }
        }

        if ctx.settings.muted || ctx.settings.gain_db.abs() > 1e-4 {
            apply_track_gain(&mut samples, &ctx.settings);
        }

        let ch = usize::from(ctx.target_channels);
        let out_frames = samples.len() / ch;
        if out_frames == 0 {
            return;
        }
        samples.truncate(out_frames * ch);
        drop(state);

        // Hold `pts_tracker` across non-blocking enqueue so silence keepalive in `next_frame`
        // can never observe an empty queue and allocate a higher PTS ahead of this SCK frame.
        {
            let mut pts_tracker = ctx.pts_tracker.lock();
            let pts_us = pts_tracker.next_pts_us(out_frames);

            ctx.frames_captured
                .fetch_add(out_frames as u64, Ordering::Relaxed);

            let frame = AudioPcmFrame {
                track_id: ctx.track_id,
                kind: ctx.kind,
                pts_us,
                sample_rate: ctx.target_sample_rate,
                channels: ctx.target_channels,
                samples,
            };
            let _ = send_drop_oldest(&ctx.tx, &ctx.drop_rx, frame);
        }
    });
}

extern "C" fn sck_error_callback(message: *const c_char, user_data: *mut c_void) {
    let _ = std::panic::catch_unwind(|| {
        if user_data.is_null() {
            return;
        }
        // SAFETY: `user_data` is kept alive until after `cliprs_sck_audio_stop` returns.
        let ctx = unsafe { &*(user_data as *const SckCallbackContext) };
        let msg = if message.is_null() {
            "ScreenCaptureKit audio stream stopped unexpectedly".to_string()
        } else {
            // SAFETY: `macos_sck.m` passes a valid NUL-terminated UTF-8 string.
            unsafe { CStr::from_ptr(message) }
                .to_string_lossy()
                .into_owned()
        };
        *ctx.failure_reason.lock() = Some(msg);
        ctx.stream_failed.store(true, Ordering::Release);
    });
}

struct LiveSckState {
    handle: SckStreamHandle,
    ctx_ptr: *mut SckCallbackContext,
    rx: Receiver<AudioPcmFrame>,
    sample_rate: u32,
    channels: u16,
    settings: AudioTrackSettings,
    pts_tracker: Arc<Mutex<TrackPtsTracker>>,
    frames_captured: Arc<AtomicU64>,
    stream_failed: Arc<AtomicBool>,
    failure_reason: Arc<Mutex<Option<String>>>,
    last_frame_at: Instant,
    in_silence_keepalive: bool,
}

// SAFETY: `LiveSckState` owns `ctx_ptr` exclusively and only drops it after
// `cliprs_sck_audio_stop` quiesces all Obj-C callbacks.
unsafe impl Send for LiveSckState {}

impl LiveSckState {
    fn shutdown(self) {
        // Stop ScreenCaptureKit first so no Obj-C callback can ever access `ctx_ptr` again.
        unsafe {
            cliprs_sck_audio_stop(self.handle.0);
        }
        drop(self.rx);
        if !self.ctx_ptr.is_null() {
            // SAFETY: `ctx_ptr` was allocated via `Box::into_raw` and all callbacks are quiesced.
            unsafe {
                drop(Box::from_raw(self.ctx_ptr));
            }
        }
    }
}

enum ActiveSckCapture {
    Live(LiveSckState),
    SilenceFallback(SilenceAudioCaptureBackend),
}

/// Native macOS ScreenCaptureKit system audio capture backend (`Track 1 · GameSystem`).
///
/// Captures desktop/game audio via `SCStream` (`capturesAudio = YES`,
/// `excludesCurrentProcessAudio = YES`) and falls back cleanly to exact silent zero frames
/// ([`SilenceAudioCaptureBackend`]) if Screen Recording permission is denied or SCK fails.
pub struct MacOsSckAudioBackend {
    track_id: u8,
    kind: AudioTrackKind,
    clock: SharedMediaClock,
    active: Option<ActiveSckCapture>,
    last_fallback_reason: Option<String>,
}

impl MacOsSckAudioBackend {
    /// Construct a ScreenCaptureKit system audio backend for `GameSystem` (track 1).
    pub fn new(kind: AudioTrackKind, clock: SharedMediaClock) -> Self {
        Self::with_track_id(kind.default_track_id(), kind, clock)
    }

    /// Construct a ScreenCaptureKit audio backend with an explicit 1-based `track_id`.
    pub fn with_track_id(track_id: u8, kind: AudioTrackKind, clock: SharedMediaClock) -> Self {
        Self {
            track_id,
            kind,
            clock,
            active: None,
            last_fallback_reason: None,
        }
    }

    /// Returns `true` when actively capturing live audio from ScreenCaptureKit (not silence fallback).
    pub fn is_live_sck(&self) -> bool {
        matches!(self.active, Some(ActiveSckCapture::Live(_)))
    }

    /// Returns the reason SCK fell back to silence, if fallback is active.
    pub fn fallback_reason(&self) -> Option<&str> {
        self.last_fallback_reason.as_deref()
    }

    /// Total PCM frames received directly from ScreenCaptureKit since `start()`.
    pub fn frames_captured(&self) -> u64 {
        match &self.active {
            Some(ActiveSckCapture::Live(live)) => live.frames_captured.load(Ordering::Relaxed),
            _ => 0,
        }
    }

    fn start_silence_fallback(
        &mut self,
        sample_rate: u32,
        channels: u16,
        settings: &AudioTrackSettings,
        reason: String,
    ) -> Result<()> {
        warn!(
            track_id = self.track_id,
            kind = ?self.kind,
            reason = %reason,
            "macOS ScreenCaptureKit system audio unavailable; falling back to silent zero frames"
        );
        self.last_fallback_reason = Some(reason);
        let mut silence =
            SilenceAudioCaptureBackend::with_track_id(self.track_id, self.kind, self.clock.clone());
        silence.start(sample_rate, channels, settings)?;
        self.active = Some(ActiveSckCapture::SilenceFallback(silence));
        Ok(())
    }
}

impl AudioCaptureBackend for MacOsSckAudioBackend {
    fn name(&self) -> &str {
        "macos-sck-system-audio"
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
                "macOS SCK audio sample_rate must be > 0".to_string(),
            ));
        }
        if !matches!(channels, 1 | 2) {
            return Err(ClipError::InvalidArgument(format!(
                "macOS SCK audio supports 1 or 2 channels, got {channels}"
            )));
        }

        self.last_fallback_reason = None;

        let rnnoise = if settings.noise_suppression {
            Some(RnnoiseProcessor::with_output_rate(
                sample_rate,
                sample_rate,
                channels,
            )?)
        } else {
            None
        };

        let (tx, rx) = bounded::<AudioPcmFrame>(MACOS_AUDIO_QUEUE_CAPACITY);
        let drop_rx = rx.clone();
        let pts_tracker = Arc::new(Mutex::new(TrackPtsTracker::new(
            self.clock.clone(),
            sample_rate,
        )));
        let frames_captured = Arc::new(AtomicU64::new(0));
        let stream_failed = Arc::new(AtomicBool::new(false));
        let failure_reason = Arc::new(Mutex::new(None));

        let ctx = Box::new(SckCallbackContext {
            track_id: self.track_id,
            kind: self.kind,
            target_sample_rate: sample_rate,
            target_channels: channels,
            settings: settings.clone(),
            tx,
            drop_rx,
            pts_tracker: Arc::clone(&pts_tracker),
            state: Mutex::new(SckProcessingState {
                resampler: None,
                rnnoise,
            }),
            frames_captured: Arc::clone(&frames_captured),
            stream_failed: Arc::clone(&stream_failed),
            failure_reason: Arc::clone(&failure_reason),
        });
        let ctx_ptr = Box::into_raw(ctx);

        let mut err_buf = [0 as c_char; 512];
        let handle = unsafe {
            cliprs_sck_audio_start(
                sample_rate,
                channels,
                sck_audio_callback,
                sck_error_callback,
                ctx_ptr as *mut c_void,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };

        if handle.is_null() {
            // SAFETY: Start failed before returning a live stream; no callbacks can fire.
            unsafe {
                drop(Box::from_raw(ctx_ptr));
            }
            let err_msg = unsafe { CStr::from_ptr(err_buf.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            let reason = if err_msg.is_empty() {
                "ScreenCaptureKit audio stream failed to start".to_string()
            } else {
                err_msg
            };
            return self.start_silence_fallback(sample_rate, channels, settings, reason);
        }

        info!(
            track_id = self.track_id,
            kind = ?self.kind,
            sample_rate,
            channels,
            "started native macOS ScreenCaptureKit system audio capture"
        );

        self.active = Some(ActiveSckCapture::Live(LiveSckState {
            handle: SckStreamHandle(handle),
            ctx_ptr,
            rx,
            sample_rate,
            channels,
            settings: settings.clone(),
            pts_tracker,
            frames_captured,
            stream_failed,
            failure_reason,
            last_frame_at: Instant::now(),
            in_silence_keepalive: false,
        }));
        Ok(())
    }

    fn next_frame(&mut self, timeout: Duration) -> Result<Option<AudioPcmFrame>> {
        // Detect asynchronous SCK stream error (e.g. display sleep or revoked permission)
        // and switch seamlessly into digital silence fallback.
        let failed_info = match &self.active {
            Some(ActiveSckCapture::Live(live)) if live.stream_failed.load(Ordering::Acquire) => {
                let reason = live
                    .failure_reason
                    .lock()
                    .clone()
                    .unwrap_or_else(|| "ScreenCaptureKit audio stream stopped".to_string());
                Some((
                    live.sample_rate,
                    live.channels,
                    live.settings.clone(),
                    reason,
                ))
            }
            _ => None,
        };

        if let Some((sr, ch, settings, reason)) = failed_info {
            if let Some(ActiveSckCapture::Live(live)) = self.active.take() {
                live.shutdown();
            }
            self.start_silence_fallback(sr, ch, &settings, reason)?;
        }

        match self.active.as_mut() {
            Some(ActiveSckCapture::Live(live)) => match live.rx.recv_timeout(timeout) {
                Ok(frame) => {
                    live.last_frame_at = Instant::now();
                    live.in_silence_keepalive = false;
                    Ok(Some(frame))
                }
                Err(RecvTimeoutError::Timeout) => {
                    // When macOS has no active audio playback, ScreenCaptureKit may pause
                    // audio callbacks. Once silence exceeds the threshold, emit paced exact
                    // zero frames matching elapsed wall-clock time on the shared PTS tracker
                    // so Track 1 stays continuous without gaps or synthetic tones.
                    let elapsed = live.last_frame_at.elapsed();
                    let min_wait = if live.in_silence_keepalive {
                        Duration::from_millis(10)
                    } else {
                        SCK_SILENCE_KEEPALIVE_THRESHOLD
                    };
                    if elapsed >= min_wait {
                        // Serialize with `sck_audio_callback` under `pts_tracker` and re-check
                        // `live.rx.try_recv()` first so an SCK frame that just arrived is always
                        // returned in strictly monotonic PTS order ahead of any silence frame.
                        let mut pts_tracker = live.pts_tracker.lock();
                        if let Ok(frame) = live.rx.try_recv() {
                            drop(pts_tracker);
                            live.last_frame_at = Instant::now();
                            live.in_silence_keepalive = false;
                            return Ok(Some(frame));
                        }

                        live.in_silence_keepalive = true;
                        let clamped_us = (elapsed.as_micros() as u64).min(50_000);
                        let min_chunk = ((live.sample_rate as usize) / 100).max(1);
                        let silence_frames = (((clamped_us as u128 * u128::from(live.sample_rate))
                            / 1_000_000u128)
                            as usize)
                            .max(min_chunk);
                        let emitted_dur = Duration::from_micros(samples_to_us(
                            silence_frames as u64,
                            live.sample_rate,
                        ));
                        let now = Instant::now();
                        live.last_frame_at = (live.last_frame_at + emitted_dur).min(now);
                        if now.saturating_duration_since(live.last_frame_at)
                            > Duration::from_millis(100)
                        {
                            live.last_frame_at = now;
                        }
                        let pts_us = pts_tracker.next_pts_us(silence_frames);
                        drop(pts_tracker);
                        return Ok(Some(AudioPcmFrame {
                            track_id: self.track_id,
                            kind: self.kind,
                            pts_us,
                            sample_rate: live.sample_rate,
                            channels: live.channels,
                            samples: vec![0.0_f32; silence_frames * usize::from(live.channels)],
                        }));
                    }
                    Ok(None)
                }
                Err(RecvTimeoutError::Disconnected) => Ok(None),
            },
            Some(ActiveSckCapture::SilenceFallback(silence)) => silence.next_frame(timeout),
            None => Ok(None),
        }
    }

    fn stop(&mut self) -> Result<()> {
        match self.active.take() {
            Some(ActiveSckCapture::Live(live)) => {
                live.shutdown();
                Ok(())
            }
            Some(ActiveSckCapture::SilenceFallback(mut silence)) => silence.stop(),
            None => Ok(()),
        }
    }

    fn is_running(&self) -> bool {
        match &self.active {
            Some(ActiveSckCapture::Live(live)) => !live.stream_failed.load(Ordering::Acquire),
            Some(ActiveSckCapture::SilenceFallback(silence)) => silence.is_running(),
            None => false,
        }
    }
}

impl Drop for MacOsSckAudioBackend {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

// =========================================================================
// CoreAudio Microphone Capture Backend via `cpal` (Track 2: Microphone)
// =========================================================================

struct LiveMicState {
    _stream: Stream,
    rx: Receiver<AudioPcmFrame>,
    sample_rate: u32,
    channels: u16,
    settings: AudioTrackSettings,
    device_name: String,
    native_sample_rate: u32,
    native_channels: u16,
    frames_captured: Arc<AtomicU64>,
    stream_failed: Arc<AtomicBool>,
    failure_reason: Arc<Mutex<Option<String>>>,
}

enum ActiveMicCapture {
    Live(LiveMicState),
    SilenceFallback(SilenceAudioCaptureBackend),
}

/// Native macOS CoreAudio microphone capture backend powered by `cpal` (`Track 2 · Microphone`).
///
/// Opens the user-selected input device (by ID or name) or the system default input device,
/// converts arbitrary native sample formats / rates / channel layouts cleanly to the target
/// `f32` PCM format synced to [`SharedMediaClock`], and falls back cleanly to exact zero
/// silence if no microphone is available or Microphone permission is denied.
pub struct MacOsMicAudioBackend {
    track_id: u8,
    kind: AudioTrackKind,
    device_id: Option<String>,
    clock: SharedMediaClock,
    active: Option<ActiveMicCapture>,
    last_fallback_reason: Option<String>,
}

impl MacOsMicAudioBackend {
    /// Construct a CoreAudio microphone capture backend for `Microphone` (track 2).
    pub fn new(device_id: Option<String>, clock: SharedMediaClock) -> Self {
        Self::with_track_id(
            AudioTrackKind::Microphone.default_track_id(),
            AudioTrackKind::Microphone,
            device_id,
            clock,
        )
    }

    /// Construct a CoreAudio input backend with an explicit 1-based `track_id` and `kind`.
    pub fn with_track_id(
        track_id: u8,
        kind: AudioTrackKind,
        device_id: Option<String>,
        clock: SharedMediaClock,
    ) -> Self {
        Self {
            track_id,
            kind,
            device_id,
            clock,
            active: None,
            last_fallback_reason: None,
        }
    }

    /// Returns `true` when capturing live audio from a real CoreAudio microphone device.
    pub fn is_live_mic(&self) -> bool {
        matches!(self.active, Some(ActiveMicCapture::Live(_)))
    }

    /// Returns the reason microphone capture fell back to silence, if fallback is active.
    pub fn fallback_reason(&self) -> Option<&str> {
        self.last_fallback_reason.as_deref()
    }

    /// Active CoreAudio input device name and native `(sample_rate, channels)` when live.
    pub fn active_device_info(&self) -> Option<(&str, u32, u16)> {
        match &self.active {
            Some(ActiveMicCapture::Live(live)) => Some((
                live.device_name.as_str(),
                live.native_sample_rate,
                live.native_channels,
            )),
            _ => None,
        }
    }

    /// Total PCM frames captured directly from CoreAudio since `start()`.
    pub fn frames_captured(&self) -> u64 {
        match &self.active {
            Some(ActiveMicCapture::Live(live)) => live.frames_captured.load(Ordering::Relaxed),
            _ => 0,
        }
    }

    fn start_silence_fallback(
        &mut self,
        sample_rate: u32,
        channels: u16,
        settings: &AudioTrackSettings,
        reason: String,
    ) -> Result<()> {
        warn!(
            track_id = self.track_id,
            kind = ?self.kind,
            reason = %reason,
            "macOS CoreAudio microphone capture unavailable; falling back to silent zero frames"
        );
        self.last_fallback_reason = Some(reason);
        let mut silence =
            SilenceAudioCaptureBackend::with_track_id(self.track_id, self.kind, self.clock.clone());
        silence.start(sample_rate, channels, settings)?;
        self.active = Some(ActiveMicCapture::SilenceFallback(silence));
        Ok(())
    }
}

struct MicCallbackProcessor {
    track_id: u8,
    kind: AudioTrackKind,
    native_rate: u32,
    native_channels: u16,
    target_rate: u32,
    target_channels: u16,
    settings: AudioTrackSettings,
    tx: Sender<AudioPcmFrame>,
    drop_rx: Receiver<AudioPcmFrame>,
    pts_tracker: TrackPtsTracker,
    resampler: Option<LinearResampler>,
    rnnoise: Option<RnnoiseProcessor>,
    f32_scratch: Vec<f32>,
    frames_captured: Arc<AtomicU64>,
}

impl MicCallbackProcessor {
    fn push_raw_samples<T>(&mut self, input: &[T])
    where
        T: SizedSample,
        f32: FromSample<T>,
    {
        if input.is_empty() {
            return;
        }
        let native_ch = usize::from(self.native_channels.max(1));
        let in_frames = input.len() / native_ch;
        if in_frames == 0 {
            return;
        }

        self.f32_scratch.clear();
        self.f32_scratch.reserve(in_frames * native_ch);
        for &s in &input[..in_frames * native_ch] {
            self.f32_scratch.push(sanitize_sample(f32::from_sample(s)));
        }

        let adapted = if self.native_channels != self.target_channels {
            match adapt_channels(
                &self.f32_scratch,
                self.native_channels,
                self.target_channels,
            ) {
                Ok(v) => v,
                Err(_) => return,
            }
        } else {
            self.f32_scratch.clone()
        };

        let mut samples = if self.native_rate != self.target_rate {
            if self.resampler.is_none() {
                self.resampler =
                    LinearResampler::new(self.native_rate, self.target_rate, self.target_channels)
                        .ok();
            }
            let mut out = Vec::new();
            if let Some(resampler) = self.resampler.as_mut() {
                resampler.process(&adapted, &mut out);
            }
            out
        } else {
            adapted
        };

        if let Some(denoiser) = self.rnnoise.as_mut() {
            if self.settings.muted {
                samples.fill(0.0);
            } else {
                samples = denoiser.process(&samples);
            }
        }

        if self.settings.muted || self.settings.gain_db.abs() > 1e-4 {
            apply_track_gain(&mut samples, &self.settings);
        }

        let target_ch = usize::from(self.target_channels);
        let out_frames = samples.len() / target_ch;
        if out_frames == 0 {
            return;
        }
        samples.truncate(out_frames * target_ch);

        let pts_us = self.pts_tracker.next_pts_us(out_frames);
        self.frames_captured
            .fetch_add(out_frames as u64, Ordering::Relaxed);

        let frame = AudioPcmFrame {
            track_id: self.track_id,
            kind: self.kind,
            pts_us,
            sample_rate: self.target_rate,
            channels: self.target_channels,
            samples,
        };
        let _ = send_drop_oldest(&self.tx, &self.drop_rx, frame);
    }
}

fn build_typed_input_stream<T>(
    device: &cpal::Device,
    config: StreamConfig,
    mut processor: MicCallbackProcessor,
    stream_failed: Arc<AtomicBool>,
    failure_reason: Arc<Mutex<Option<String>>>,
) -> std::result::Result<Stream, String>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    device
        .build_input_stream(
            config,
            move |data: &[T], _| {
                processor.push_raw_samples(data);
            },
            move |err| {
                *failure_reason.lock() = Some(format!("CoreAudio input stream error: {err}"));
                stream_failed.store(true, Ordering::Release);
            },
            None,
        )
        .map_err(|err| format!("failed to build CoreAudio input stream: {err}"))
}

impl AudioCaptureBackend for MacOsMicAudioBackend {
    fn name(&self) -> &str {
        "macos-coreaudio-mic"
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
                "macOS mic audio sample_rate must be > 0".to_string(),
            ));
        }
        if !matches!(channels, 1 | 2) {
            return Err(ClipError::InvalidArgument(format!(
                "macOS mic audio supports 1 or 2 channels, got {channels}"
            )));
        }

        self.last_fallback_reason = None;

        let host = cpal::default_host();
        let Some(device) = select_input_device(&host, self.device_id.as_deref()) else {
            return self.start_silence_fallback(
                sample_rate,
                channels,
                settings,
                "no macOS microphone input device available".to_string(),
            );
        };

        let device_name = device_friendly_name(&device);
        let supported = match device.default_input_config() {
            Ok(cfg) => cfg,
            Err(err) => {
                return self.start_silence_fallback(
                    sample_rate,
                    channels,
                    settings,
                    format!(
                        "failed to query default input config for '{device_name}': {err} \
                         (check Microphone permission in System Settings -> Privacy & Security)"
                    ),
                );
            }
        };

        let sample_format = supported.sample_format();
        let native_rate = supported.sample_rate().max(1);
        let native_channels = supported.channels().max(1);
        let stream_config: StreamConfig = supported.into();

        let rnnoise = if settings.noise_suppression {
            Some(RnnoiseProcessor::with_output_rate(
                sample_rate,
                sample_rate,
                channels,
            )?)
        } else {
            None
        };

        let (tx, rx) = bounded::<AudioPcmFrame>(MACOS_AUDIO_QUEUE_CAPACITY);
        let drop_rx = rx.clone();
        let frames_captured = Arc::new(AtomicU64::new(0));
        let stream_failed = Arc::new(AtomicBool::new(false));
        let failure_reason = Arc::new(Mutex::new(None));

        let processor = MicCallbackProcessor {
            track_id: self.track_id,
            kind: self.kind,
            native_rate,
            native_channels,
            target_rate: sample_rate,
            target_channels: channels,
            settings: settings.clone(),
            tx,
            drop_rx,
            pts_tracker: TrackPtsTracker::new(self.clock.clone(), sample_rate),
            resampler: if native_rate != sample_rate {
                LinearResampler::new(native_rate, sample_rate, channels).ok()
            } else {
                None
            },
            rnnoise,
            f32_scratch: Vec::with_capacity(2048),
            frames_captured: Arc::clone(&frames_captured),
        };

        let build_result = match sample_format {
            SampleFormat::F32 => build_typed_input_stream::<f32>(
                &device,
                stream_config,
                processor,
                Arc::clone(&stream_failed),
                Arc::clone(&failure_reason),
            ),
            SampleFormat::F64 => build_typed_input_stream::<f64>(
                &device,
                stream_config,
                processor,
                Arc::clone(&stream_failed),
                Arc::clone(&failure_reason),
            ),
            SampleFormat::I16 => build_typed_input_stream::<i16>(
                &device,
                stream_config,
                processor,
                Arc::clone(&stream_failed),
                Arc::clone(&failure_reason),
            ),
            SampleFormat::I32 => build_typed_input_stream::<i32>(
                &device,
                stream_config,
                processor,
                Arc::clone(&stream_failed),
                Arc::clone(&failure_reason),
            ),
            SampleFormat::I24 => build_typed_input_stream::<I24>(
                &device,
                stream_config,
                processor,
                Arc::clone(&stream_failed),
                Arc::clone(&failure_reason),
            ),
            SampleFormat::U16 => build_typed_input_stream::<u16>(
                &device,
                stream_config,
                processor,
                Arc::clone(&stream_failed),
                Arc::clone(&failure_reason),
            ),
            SampleFormat::U32 => build_typed_input_stream::<u32>(
                &device,
                stream_config,
                processor,
                Arc::clone(&stream_failed),
                Arc::clone(&failure_reason),
            ),
            SampleFormat::U24 => build_typed_input_stream::<U24>(
                &device,
                stream_config,
                processor,
                Arc::clone(&stream_failed),
                Arc::clone(&failure_reason),
            ),
            SampleFormat::I8 => build_typed_input_stream::<i8>(
                &device,
                stream_config,
                processor,
                Arc::clone(&stream_failed),
                Arc::clone(&failure_reason),
            ),
            SampleFormat::U8 => build_typed_input_stream::<u8>(
                &device,
                stream_config,
                processor,
                Arc::clone(&stream_failed),
                Arc::clone(&failure_reason),
            ),
            other => Err(format!(
                "unsupported CoreAudio input sample format {other:?}"
            )),
        };

        let stream = match build_result {
            Ok(s) => s,
            Err(err) => {
                return self.start_silence_fallback(sample_rate, channels, settings, err);
            }
        };

        if let Err(err) = stream.play() {
            return self.start_silence_fallback(
                sample_rate,
                channels,
                settings,
                format!("failed to start CoreAudio microphone stream on '{device_name}': {err}"),
            );
        }

        info!(
            track_id = self.track_id,
            kind = ?self.kind,
            device = %device_name,
            native_rate,
            native_channels,
            target_rate = sample_rate,
            target_channels = channels,
            "started native macOS CoreAudio microphone capture"
        );

        self.active = Some(ActiveMicCapture::Live(LiveMicState {
            _stream: stream,
            rx,
            sample_rate,
            channels,
            settings: settings.clone(),
            device_name,
            native_sample_rate: native_rate,
            native_channels,
            frames_captured,
            stream_failed,
            failure_reason,
        }));
        Ok(())
    }

    fn next_frame(&mut self, timeout: Duration) -> Result<Option<AudioPcmFrame>> {
        let failed_info = match &self.active {
            Some(ActiveMicCapture::Live(live)) if live.stream_failed.load(Ordering::Acquire) => {
                let reason = live
                    .failure_reason
                    .lock()
                    .clone()
                    .unwrap_or_else(|| "CoreAudio microphone stream disconnected".to_string());
                Some((
                    live.sample_rate,
                    live.channels,
                    live.settings.clone(),
                    reason,
                ))
            }
            _ => None,
        };

        if let Some((sr, ch, settings, reason)) = failed_info {
            self.active = None;
            self.start_silence_fallback(sr, ch, &settings, reason)?;
        }

        match self.active.as_mut() {
            Some(ActiveMicCapture::Live(live)) => match live.rx.recv_timeout(timeout) {
                Ok(frame) => Ok(Some(frame)),
                Err(RecvTimeoutError::Timeout) => Ok(None),
                Err(RecvTimeoutError::Disconnected) => Ok(None),
            },
            Some(ActiveMicCapture::SilenceFallback(silence)) => silence.next_frame(timeout),
            None => Ok(None),
        }
    }

    fn stop(&mut self) -> Result<()> {
        match self.active.take() {
            Some(ActiveMicCapture::Live(live)) => {
                drop(live);
                Ok(())
            }
            Some(ActiveMicCapture::SilenceFallback(mut silence)) => silence.stop(),
            None => Ok(()),
        }
    }

    fn is_running(&self) -> bool {
        match &self.active {
            Some(ActiveMicCapture::Live(live)) => !live.stream_failed.load(Ordering::Acquire),
            Some(ActiveMicCapture::SilenceFallback(silence)) => silence.is_running(),
            None => false,
        }
    }
}

impl Drop for MacOsMicAudioBackend {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}
