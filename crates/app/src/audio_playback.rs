//! Real-time synchronized multi-track audio preview playback powered by `cpal` and
//! [`cliprs_editor::AudioPreviewMixer`].
//!
//! Designed for zero blocking, zero heap allocations, and zero audible clicks/pops inside the
//! real-time OS audio callback:
//! - Playhead position, play/pause state, seek generation, and trim/loop frame bounds are tracked
//!   via lock-free atomics.
//! - Per-track gains (`0.0..=2.0`), mute flags, and the active [`AudioPreviewMixer`] snapshot are
//!   transferred via `parking_lot::Mutex::try_lock()` so the audio callback never waits on the UI
//!   thread.
//! - Smooth ~5 ms de-click gain ramps (`240` samples at 48 kHz) eliminate audible clicks on
//!   play, pause, seek, trim-loop wrap, EOF stop, and per-track mute/gain changes.
//! - Arbitrary device sample rates (e.g. 44.1 kHz, 48 kHz, 96 kHz) and channel layouts (mono,
//!   stereo, multichannel) are handled cleanly with continuous `f64` fractional phase
//!   accumulation across callback boundaries.
//! - If no OS audio output device is available (e.g. headless CI or disabled audio service), the
//!   player degrades cleanly to silent mode without panicking or blocking playback.

use std::f32::consts::PI;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use cliprs_editor::{
    soft_clip, AudioPreviewMixer, DecodedAudioTrack, PREVIEW_AUDIO_CHANNELS,
    PREVIEW_AUDIO_SAMPLE_RATE,
};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, Stream, StreamConfig, I24, U24};
use parking_lot::Mutex;

/// Maximum per-track linear gain accepted by the live preview mixer.
const MAX_TRACK_GAIN: f32 = 2.0;

/// Maximum number of simultaneous audio tracks mixed lock-free inside the real-time callback
/// without heap allocation (`cliprs` records up to 3 tracks: Game, Microphone, Voice Chat).
const MAX_CALLBACK_TRACKS: usize = 16;

/// De-click envelope / crossfade ramp duration in milliseconds (`240` samples at 48 kHz).
const DECLICK_RAMP_MS: usize = 5;

#[inline]
fn declick_ramp_frames(sample_rate: u32) -> usize {
    ((usize::try_from(sample_rate).unwrap_or(48_000) * DECLICK_RAMP_MS) / 1000).max(16)
}

/// Mutable per-track mixer controls synchronized from the editor UI to the audio callback.
#[derive(Debug, Clone)]
struct MixerLevels {
    gains: Vec<f32>,
    muted: Vec<bool>,
}

impl Default for MixerLevels {
    fn default() -> Self {
        Self {
            gains: Vec::with_capacity(8),
            muted: Vec::with_capacity(8),
        }
    }
}

/// Snapshot of the loaded audio mixer paired with a monotonic generation counter.
#[derive(Default)]
struct LoadedMixerSlot {
    generation: u64,
    mixer: Option<Arc<AudioPreviewMixer>>,
}

/// Lock-free / try-lock shared state between [`LiveAudioPreview`] on the UI thread and the
/// real-time `cpal` audio output callback.
struct SharedAudioState {
    playing: AtomicBool,
    /// Current playhead position in source 48 kHz stereo frames.
    playhead_frame: AtomicU64,
    /// Monotonic counter incremented on explicit `seek_secs`, `load`, or `clear` so the audio
    /// callback snaps its fractional resampling cursor cleanly with a de-click crossfade.
    seek_generation: AtomicU64,
    /// Active trim start frame (inclusive, in source 48 kHz frames).
    trim_start_frame: AtomicU64,
    /// Active trim end frame (exclusive, in source 48 kHz frames; `0` means full audio duration).
    trim_end_frame: AtomicU64,
    /// Whether playback seamlessly wraps from `trim_end_frame` back to `trim_start_frame`.
    loop_selection: AtomicBool,
    /// Playback speed multiplier (`0.25..=2.0`, default `1.0`) stored as `f64::to_bits`.
    playback_rate_bits: AtomicU64,
    /// Loaded mixer source sample rate (Hz, typically `48_000`).
    source_sample_rate: AtomicU64,
    /// Total stereo frames across all loaded audio tracks (`0` when empty or unloaded).
    total_frames: AtomicU64,
    /// Loaded multi-track mixer snapshot (read via `try_lock()` in the audio callback).
    mixer_slot: Mutex<LoadedMixerSlot>,
    /// Live per-track linear gains (`0.0..=2.0`) and mute flags (read via `try_lock()`).
    levels: Mutex<MixerLevels>,
}

impl SharedAudioState {
    fn new() -> Self {
        Self {
            playing: AtomicBool::new(false),
            playhead_frame: AtomicU64::new(0),
            seek_generation: AtomicU64::new(0),
            trim_start_frame: AtomicU64::new(0),
            trim_end_frame: AtomicU64::new(0),
            loop_selection: AtomicBool::new(false),
            playback_rate_bits: AtomicU64::new(1.0_f64.to_bits()),
            source_sample_rate: AtomicU64::new(u64::from(PREVIEW_AUDIO_SAMPLE_RATE)),
            total_frames: AtomicU64::new(0),
            mixer_slot: Mutex::new(LoadedMixerSlot::default()),
            levels: Mutex::new(MixerLevels::default()),
        }
    }

    fn sample_rate_u32(&self) -> u32 {
        let sr = self.source_sample_rate.load(Ordering::Acquire) as u32;
        if sr == 0 {
            PREVIEW_AUDIO_SAMPLE_RATE
        } else {
            sr
        }
    }

    fn secs_to_frame(&self, secs: f64) -> u64 {
        if !secs.is_finite() || secs <= 0.0 {
            return 0;
        }
        let sr = f64::from(self.sample_rate_u32());
        let raw = (secs * sr).round();
        if !raw.is_finite() || raw <= 0.0 {
            return 0;
        }
        let total = self.total_frames.load(Ordering::Acquire);
        let frame = raw as u64;
        if total > 0 {
            frame.min(total)
        } else {
            frame
        }
    }

    fn frame_to_secs(&self, frame: u64) -> f64 {
        let sr = f64::from(self.sample_rate_u32());
        frame as f64 / sr
    }
}

/// Real-time callback-owned state avoiding any per-callback heap allocation or blocking,
/// with smooth ~5 ms de-click envelopes for play, pause, seek, loop wrap, EOF, and per-track
/// mute/gain transitions.
struct CallbackRenderState {
    shared: Arc<SharedAudioState>,
    dst_sample_rate: u32,
    dst_channels: usize,
    ramp_frames: usize,
    cached_mixer_gen: u64,
    cached_mixer: Option<Arc<AudioPreviewMixer>>,
    cached_gains: [f32; MAX_CALLBACK_TRACKS],
    cached_gains_len: usize,
    cached_muted: [bool; MAX_CALLBACK_TRACKS],
    cached_muted_len: usize,
    /// Per-track smoothed effective gains (`0.0` when muted, else `gain`) currently active.
    current_track_gains: [f32; MAX_CALLBACK_TRACKS],
    /// Per-track target effective gains computed from `cached_gains` + `cached_muted`.
    target_track_gains: [f32; MAX_CALLBACK_TRACKS],
    /// Per-track linear ramp increment per output frame (`|target - current| / ramp_frames`).
    track_gain_steps: [f32; MAX_CALLBACK_TRACKS],
    track_gains_initialized: bool,
    /// Master play/pause envelope (`0.0` silent .. `1.0` full level).
    master_gain: f32,
    /// Previous rendered output stereo sample used to anchor seam crossfades on seek/loop/EOF.
    last_out_l: f32,
    last_out_r: f32,
    /// Seam crossfade state blending `seam_tail -> new_signal` over `seam_len` output frames.
    seam_tail_l: f32,
    seam_tail_r: f32,
    seam_pos: usize,
    seam_len: usize,
    last_seek_gen: u64,
    cursor_frames: f64,
}

impl CallbackRenderState {
    fn new(shared: Arc<SharedAudioState>, dst_sample_rate: u32, dst_channels: usize) -> Self {
        let dst_rate = dst_sample_rate.max(1);
        let init_seek_gen = shared.seek_generation.load(Ordering::Acquire);
        let init_cursor = shared.playhead_frame.load(Ordering::Acquire) as f64;
        Self {
            shared,
            dst_sample_rate: dst_rate,
            dst_channels: dst_channels.max(1),
            ramp_frames: declick_ramp_frames(dst_rate),
            cached_mixer_gen: 0,
            cached_mixer: None,
            cached_gains: [1.0; MAX_CALLBACK_TRACKS],
            cached_gains_len: 0,
            cached_muted: [false; MAX_CALLBACK_TRACKS],
            cached_muted_len: 0,
            current_track_gains: [1.0; MAX_CALLBACK_TRACKS],
            target_track_gains: [1.0; MAX_CALLBACK_TRACKS],
            track_gain_steps: [0.0; MAX_CALLBACK_TRACKS],
            track_gains_initialized: false,
            master_gain: 0.0,
            last_out_l: 0.0,
            last_out_r: 0.0,
            seam_tail_l: 0.0,
            seam_tail_r: 0.0,
            seam_pos: 0,
            seam_len: 0,
            last_seek_gen: init_seek_gen,
            cursor_frames: init_cursor,
        }
    }

    #[inline]
    fn has_active_seam(&self) -> bool {
        self.seam_pos < self.seam_len
    }

    #[inline]
    fn trigger_seam_crossfade(&mut self) {
        if self.last_out_l.abs() > 1e-6 || self.last_out_r.abs() > 1e-6 {
            self.seam_tail_l = self.last_out_l;
            self.seam_tail_r = self.last_out_r;
            self.seam_pos = 0;
            self.seam_len = self.ramp_frames;
        }
    }

    #[inline]
    fn apply_seam_and_record(&mut self, mut l: f32, mut r: f32) -> (f32, f32) {
        if self.seam_pos < self.seam_len {
            self.seam_pos += 1;
            let frac = self.seam_pos as f32 / self.seam_len as f32;
            let w = 0.5 * (1.0 - (PI * frac).cos());
            let inv_w = 1.0 - w;
            l = self.seam_tail_l * inv_w + l * w;
            r = self.seam_tail_r * inv_w + r * w;
        }
        self.last_out_l = l;
        self.last_out_r = r;
        (l, r)
    }

    fn refresh_levels(&mut self, snap_immediately: bool) {
        if let Some(levels) = self.shared.levels.try_lock() {
            let gains_n = levels.gains.len().min(MAX_CALLBACK_TRACKS);
            self.cached_gains[..gains_n].copy_from_slice(&levels.gains[..gains_n]);
            self.cached_gains_len = gains_n;
            let muted_n = levels.muted.len().min(MAX_CALLBACK_TRACKS);
            self.cached_muted[..muted_n].copy_from_slice(&levels.muted[..muted_n]);
            self.cached_muted_len = muted_n;
        }

        let ramp_f = self.ramp_frames as f32;
        for t in 0..MAX_CALLBACK_TRACKS {
            let gain = if t < self.cached_gains_len {
                self.cached_gains[t]
            } else {
                1.0
            };
            let muted = t < self.cached_muted_len && self.cached_muted[t];
            let target = if muted { 0.0 } else { gain };

            if snap_immediately || !self.track_gains_initialized {
                self.current_track_gains[t] = target;
                self.target_track_gains[t] = target;
                self.track_gain_steps[t] = 0.0;
            } else if (target - self.target_track_gains[t]).abs() > 1e-6 {
                self.target_track_gains[t] = target;
                let delta = (target - self.current_track_gains[t]).abs();
                self.track_gain_steps[t] = (delta / ramp_f).max(1e-6);
            }
        }
        self.track_gains_initialized = true;
    }

    #[inline]
    fn step_track_gains(&mut self, track_count: usize) {
        let n = track_count.min(MAX_CALLBACK_TRACKS);
        for t in 0..n {
            let cur = self.current_track_gains[t];
            let tgt = self.target_track_gains[t];
            if cur != tgt {
                let step = self.track_gain_steps[t];
                if (tgt - cur).abs() <= step || step <= 0.0 {
                    self.current_track_gains[t] = tgt;
                } else if tgt > cur {
                    self.current_track_gains[t] = cur + step;
                } else {
                    self.current_track_gains[t] = cur - step;
                }
            }
        }
    }

    fn drain_seam_to_silence<T>(&mut self, output: &mut [T], start_frame: usize)
    where
        T: SizedSample + FromSample<f32>,
    {
        let dst_ch = self.dst_channels;
        let total_out_frames = output.len() / dst_ch;
        for out_i in start_frame..total_out_frames {
            if !self.has_active_seam() {
                self.last_out_l = 0.0;
                self.last_out_r = 0.0;
                let zero = T::from_sample(0.0f32);
                output[out_i * dst_ch..].fill(zero);
                return;
            }
            let (l, r) = self.apply_seam_and_record(0.0, 0.0);
            let dst_start = out_i * dst_ch;
            write_stereo_frame(&mut output[dst_start..dst_start + dst_ch], l, r);
        }
    }

    /// Fill `output` with real-time mixed, resampled, de-clicked, channel-mapped audio samples.
    ///
    /// Strictly non-blocking (`try_lock` only) and allocation-free on steady state.
    fn fill_buffer<T>(&mut self, output: &mut [T])
    where
        T: SizedSample + FromSample<f32>,
    {
        let dst_ch = self.dst_channels;
        let total_out_frames = output.len() / dst_ch;
        if total_out_frames == 0 {
            fill_silence(output);
            return;
        }

        let is_playing = self.shared.playing.load(Ordering::Acquire);
        let was_completely_silent = self.master_gain <= 0.0 && !self.has_active_seam();

        // Refresh cached mixer snapshot without blocking.
        let mut mixer_changed = false;
        if let Some(slot) = self.shared.mixer_slot.try_lock() {
            if slot.generation != self.cached_mixer_gen {
                self.cached_mixer_gen = slot.generation;
                self.cached_mixer = slot.mixer.clone();
                mixer_changed = true;
            }
        }

        // Refresh live track gains and mute toggles without blocking or heap allocation.
        // Snap gains immediately when starting from complete silence so pre-muted tracks never
        // briefly leak during play fade-in; otherwise ramp smoothly over ~5 ms.
        self.refresh_levels(was_completely_silent);

        let seek_gen = self.shared.seek_generation.load(Ordering::Acquire);
        let seek_occurred = seek_gen != self.last_seek_gen;
        if seek_occurred {
            self.last_seek_gen = seek_gen;
            self.cursor_frames = self.shared.playhead_frame.load(Ordering::Acquire) as f64;
        }

        // Fast idle path: paused and already completely faded to silence.
        if !is_playing && was_completely_silent {
            fill_silence(output);
            return;
        }

        // If the mixer was unloaded (e.g. `clear()`) while audio was audible, smoothly fade
        // the last sample to zero over ~5 ms instead of popping.
        let has_playable_mixer = self
            .cached_mixer
            .as_ref()
            .is_some_and(|m| m.total_frames() > 0 && m.track_count() > 0);
        if !has_playable_mixer {
            if self.master_gain > 0.0 {
                self.trigger_seam_crossfade();
                self.master_gain = 0.0;
            }
            self.drain_seam_to_silence(output, 0);
            return;
        }

        // If paused while only a seam tail remains (`master_gain == 0`), drain smoothly to 0.
        if !is_playing && self.master_gain <= 0.0 {
            self.drain_seam_to_silence(output, 0);
            return;
        }

        // Smoothly crossfade across seeks or mixer swaps while audio is audible.
        if (seek_occurred || mixer_changed) && self.master_gain > 0.0 {
            self.trigger_seam_crossfade();
        }

        // Clone the Arc locally (atomic refcount bump, zero heap allocation) so we can borrow
        // `&mut self` freely while reading immutable decoded track buffers.
        let Some(mixer) = self.cached_mixer.clone() else {
            fill_silence(output);
            return;
        };

        let total_frames = mixer.total_frames();
        let raw_start = self.shared.trim_start_frame.load(Ordering::Acquire) as usize;
        let raw_end = self.shared.trim_end_frame.load(Ordering::Acquire) as usize;
        let lo = raw_start.min(total_frames);
        let hi = if raw_end == 0 {
            total_frames
        } else {
            raw_end.min(total_frames)
        };
        let loop_range = self.shared.loop_selection.load(Ordering::Acquire);

        if hi <= lo {
            self.cursor_frames = lo as f64;
            if self.master_gain > 0.0 {
                self.trigger_seam_crossfade();
                self.master_gain = 0.0;
            }
            self.drain_seam_to_silence(output, 0);
            if is_playing && !loop_range {
                self.shared.playing.store(false, Ordering::Release);
            }
            return;
        }

        let lo_f = lo as f64;
        let hi_f = hi as f64;
        let span_f = hi_f - lo_f;

        if !self.cursor_frames.is_finite() || self.cursor_frames < lo_f {
            self.cursor_frames = lo_f;
        } else if self.cursor_frames >= hi_f {
            if loop_range {
                self.cursor_frames = lo_f + ((self.cursor_frames - lo_f) % span_f);
            } else {
                self.cursor_frames = hi_f;
                if self.master_gain > 0.0 {
                    self.trigger_seam_crossfade();
                    self.master_gain = 0.0;
                }
                self.drain_seam_to_silence(output, 0);
                if is_playing {
                    self.shared.playing.store(false, Ordering::Release);
                }
                return;
            }
        }

        debug_assert_eq!(mixer.channels(), PREVIEW_AUDIO_CHANNELS);

        let src_rate = mixer.sample_rate().max(1);
        let playback_rate = {
            let raw = f64::from_bits(self.shared.playback_rate_bits.load(Ordering::Acquire));
            if raw.is_finite() {
                raw.clamp(0.25, 2.0)
            } else {
                1.0
            }
        };
        let is_one_to_one = self.dst_sample_rate == src_rate && (playback_rate - 1.0).abs() < 1e-6;
        let step = if is_one_to_one {
            1.0
        } else {
            (f64::from(src_rate) / f64::from(self.dst_sample_rate)) * playback_rate
        };

        let tracks = &mixer.tracks().tracks;
        let track_count = tracks.len().min(MAX_CALLBACK_TRACKS);
        let master_step = 1.0 / (self.ramp_frames as f32);
        let target_master = if is_playing { 1.0 } else { 0.0 };

        let mut pos = self.cursor_frames;
        let mut reached_end = false;
        let mut out_i = 0usize;

        while out_i < total_out_frames {
            // Advance master play/pause de-click envelope smoothly (~5 ms).
            if self.master_gain < target_master {
                self.master_gain = (self.master_gain + master_step).min(target_master);
            } else if self.master_gain > target_master {
                self.master_gain = (self.master_gain - master_step).max(target_master);
            }

            // Once paused fade-out finishes reaching 0.0, zero-fill remaining samples cleanly.
            if !is_playing && self.master_gain <= 0.0 {
                self.drain_seam_to_silence(output, out_i);
                break;
            }

            if pos >= hi_f {
                if loop_range {
                    pos = lo_f + ((pos - lo_f) % span_f);
                    self.trigger_seam_crossfade();
                } else {
                    pos = hi_f;
                    reached_end = true;
                    if self.master_gain > 0.0 {
                        self.trigger_seam_crossfade();
                        self.master_gain = 0.0;
                    }
                    self.drain_seam_to_silence(output, out_i);
                    break;
                }
            }

            // Advance per-track gain/mute de-click ramps (~5 ms).
            self.step_track_gains(track_count);

            let (raw_l, raw_r) = if is_one_to_one {
                let idx = (pos.floor() as usize).clamp(lo, hi - 1);
                mix_tracks_at_frame(tracks, idx, &self.current_track_gains[..track_count])
            } else {
                let idx0 = (pos.floor() as usize).clamp(lo, hi - 1);
                let idx1 = if idx0 + 1 < hi { idx0 + 1 } else { idx0 };
                let frac = (pos - idx0 as f64).clamp(0.0, 1.0) as f32;
                mix_tracks_interpolated(
                    tracks,
                    idx0,
                    idx1,
                    frac,
                    &self.current_track_gains[..track_count],
                )
            };

            let gained_l = raw_l * self.master_gain;
            let gained_r = raw_r * self.master_gain;
            let (out_l, out_r) = self.apply_seam_and_record(gained_l, gained_r);

            let dst_start = out_i * dst_ch;
            write_stereo_frame(&mut output[dst_start..dst_start + dst_ch], out_l, out_r);

            pos += step;
            out_i += 1;

            if pos >= hi_f {
                if loop_range {
                    pos = lo_f + ((pos - lo_f) % span_f);
                    self.trigger_seam_crossfade();
                } else {
                    pos = hi_f;
                    reached_end = true;
                    if self.master_gain > 0.0 {
                        self.trigger_seam_crossfade();
                        self.master_gain = 0.0;
                    }
                    self.drain_seam_to_silence(output, out_i);
                    break;
                }
            }
        }

        // Only advance cursor & publish playhead while actively playing (keep the paused playhead
        // stationary during the 5 ms pause fade-out tail).
        if is_playing {
            self.cursor_frames = pos;
            if self.shared.seek_generation.load(Ordering::Acquire) == seek_gen {
                let published_frame = self.cursor_frames.max(0.0).round() as u64;
                self.shared
                    .playhead_frame
                    .store(published_frame.min(total_frames as u64), Ordering::Release);
                if reached_end {
                    self.shared.playing.store(false, Ordering::Release);
                }
            }
        }
    }
}

#[inline]
fn mix_tracks_at_frame(
    tracks: &[DecodedAudioTrack],
    frame_idx: usize,
    effective_gains: &[f32],
) -> (f32, f32) {
    let base = frame_idx * 2;
    let mut sum_l = 0.0_f32;
    let mut sum_r = 0.0_f32;
    for (track, &gain) in tracks.iter().zip(effective_gains.iter()) {
        if gain <= 0.0 {
            continue;
        }
        if base + 1 < track.samples.len() {
            sum_l += track.samples[base] * gain;
            sum_r += track.samples[base + 1] * gain;
        }
    }
    (soft_clip(sum_l), soft_clip(sum_r))
}

#[inline]
fn mix_tracks_interpolated(
    tracks: &[DecodedAudioTrack],
    idx0: usize,
    idx1: usize,
    frac: f32,
    effective_gains: &[f32],
) -> (f32, f32) {
    let inv_frac = 1.0 - frac;
    let b0 = idx0 * 2;
    let b1 = idx1 * 2;
    let mut sum_l = 0.0_f32;
    let mut sum_r = 0.0_f32;
    for (track, &gain) in tracks.iter().zip(effective_gains.iter()) {
        if gain <= 0.0 {
            continue;
        }
        let samples = &track.samples;
        let (l0, r0) = if b0 + 1 < samples.len() {
            (samples[b0], samples[b0 + 1])
        } else {
            (0.0, 0.0)
        };
        let (l1, r1) = if b1 + 1 < samples.len() {
            (samples[b1], samples[b1 + 1])
        } else {
            (0.0, 0.0)
        };
        sum_l += (l0 * inv_frac + l1 * frac) * gain;
        sum_r += (r0 * inv_frac + r1 * frac) * gain;
    }
    (soft_clip(sum_l), soft_clip(sum_r))
}

/// Live synchronized multi-track audio preview player for the `cliprs` editor.
pub struct LiveAudioPreview {
    shared: Arc<SharedAudioState>,
    stream: Option<Stream>,
    output_sample_rate: Option<u32>,
    output_channels: Option<u16>,
    output_error_logged: bool,
}

impl LiveAudioPreview {
    /// Construct a new idle audio preview player without opening an OS audio device until needed.
    pub fn new() -> Self {
        Self {
            shared: Arc::new(SharedAudioState::new()),
            stream: None,
            output_sample_rate: None,
            output_channels: None,
            output_error_logged: false,
        }
    }

    /// Load a decoded multi-track [`AudioPreviewMixer`] into the player.
    ///
    /// Preserves the current trim/loop bounds and per-track mixer levels while clamping the
    /// playhead to the new clip's duration. If playback is already active, ensures the OS output
    /// stream is running seamlessly.
    pub fn load(&mut self, mixer: Arc<AudioPreviewMixer>) {
        let sample_rate = mixer.sample_rate().max(1);
        let total_frames = mixer.total_frames() as u64;

        self.shared
            .source_sample_rate
            .store(u64::from(sample_rate), Ordering::Release);
        self.shared
            .total_frames
            .store(total_frames, Ordering::Release);

        // Clamp any previously set playhead / trim frames into the newly loaded clip bounds.
        let cur_playhead = self.shared.playhead_frame.load(Ordering::Acquire);
        self.shared
            .playhead_frame
            .store(cur_playhead.min(total_frames), Ordering::Release);

        {
            let mut slot = self.shared.mixer_slot.lock();
            slot.generation = slot.generation.wrapping_add(1).max(1);
            slot.mixer = Some(mixer);
        }
        self.shared.seek_generation.fetch_add(1, Ordering::AcqRel);

        if self.shared.playing.load(Ordering::Acquire) && total_frames > 0 {
            self.ensure_output_stream_running();
        }
    }

    /// Stop playback, unload the active audio mixer, and release any open OS audio stream.
    pub fn clear(&mut self) {
        self.shared.playing.store(false, Ordering::Release);
        self.shared.playhead_frame.store(0, Ordering::Release);
        self.shared.trim_start_frame.store(0, Ordering::Release);
        self.shared.trim_end_frame.store(0, Ordering::Release);
        self.shared.total_frames.store(0, Ordering::Release);
        {
            let mut slot = self.shared.mixer_slot.lock();
            slot.generation = slot.generation.wrapping_add(1).max(1);
            slot.mixer = None;
        }
        self.shared.seek_generation.fetch_add(1, Ordering::AcqRel);
        self.drop_output_stream();
    }

    /// Begin or resume synchronized audio playback, lazily opening the default OS output device.
    pub fn play(&mut self) {
        self.shared.playing.store(true, Ordering::Release);
        if self.has_audio() {
            self.ensure_output_stream_running();
        }
    }

    /// Pause audio playback cleanly without unloading the decoded tracks.
    ///
    /// Keeps the OS output stream open so the audio callback renders a smooth ~5 ms de-click
    /// fade-out tail to digital silence instead of halting hardware DMA mid-waveform.
    pub fn pause(&mut self) {
        self.shared.playing.store(false, Ordering::Release);
    }

    /// Seek the audio playhead instantaneously to `secs` on the clip timeline.
    pub fn seek_secs(&self, secs: f64) {
        let frame = self.shared.secs_to_frame(secs);
        self.shared.playhead_frame.store(frame, Ordering::Release);
        self.shared.seek_generation.fetch_add(1, Ordering::AcqRel);
    }

    /// Update playback speed multiplier (`0.25..=2.0`, default `1.0`) atomically.
    pub fn set_playback_rate(&self, rate: f64) {
        let clamped = if rate.is_finite() {
            rate.clamp(0.25, 2.0)
        } else {
            1.0
        };
        self.shared
            .playback_rate_bits
            .store(clamped.to_bits(), Ordering::Release);
    }

    /// Current playback speed multiplier (`0.25..=2.0`).
    pub fn playback_rate(&self) -> f64 {
        let raw = f64::from_bits(self.shared.playback_rate_bits.load(Ordering::Acquire));
        if raw.is_finite() {
            raw.clamp(0.25, 2.0)
        } else {
            1.0
        }
    }

    /// Update the active `[in_secs, out_secs]` trim bounds and loop toggle atomically.
    pub fn set_trim_loop(&self, in_secs: f64, out_secs: f64, loop_selection: bool) {
        let start_frame = self.shared.secs_to_frame(in_secs);
        let end_frame = if out_secs.is_finite() && out_secs > 0.0 {
            self.shared.secs_to_frame(out_secs)
        } else {
            0
        };
        self.shared
            .trim_start_frame
            .store(start_frame, Ordering::Release);
        self.shared
            .trim_end_frame
            .store(end_frame, Ordering::Release);
        self.shared
            .loop_selection
            .store(loop_selection, Ordering::Release);
    }

    /// Update per-track linear gains (`0.0..=2.0`) and mute flags in real time.
    pub fn set_track_levels(&self, gains: &[f32], muted: &[bool]) {
        let mut levels = self.shared.levels.lock();
        levels.gains.clear();
        levels.gains.extend(gains.iter().map(|&g| {
            if g.is_finite() {
                g.clamp(0.0, MAX_TRACK_GAIN)
            } else {
                0.0
            }
        }));
        levels.muted.clear();
        levels.muted.extend_from_slice(muted);
    }

    /// Return the current audio playback timestamp in seconds, or `None` when no playable audio
    /// tracks are loaded.
    pub fn current_timestamp_secs(&self) -> Option<f64> {
        if !self.has_audio() {
            return None;
        }
        let frame = self.shared.playhead_frame.load(Ordering::Acquire);
        Some(self.shared.frame_to_secs(frame))
    }

    /// Returns `true` when an OS audio output stream is currently open and ready to render audio.
    pub fn is_output_available(&self) -> bool {
        self.stream.is_some()
    }

    /// Returns `true` when non-empty decoded audio tracks are currently loaded.
    pub fn has_audio(&self) -> bool {
        self.shared.total_frames.load(Ordering::Acquire) > 0
    }

    /// Returns `true` while audio playback is actively running.
    pub fn is_playing(&self) -> bool {
        self.shared.playing.load(Ordering::Acquire)
    }

    /// Total duration of the currently loaded decoded audio tracks in seconds (`0.0` if unloaded).
    pub fn duration_secs(&self) -> f64 {
        let total = self.shared.total_frames.load(Ordering::Acquire);
        if total == 0 {
            0.0
        } else {
            self.shared.frame_to_secs(total)
        }
    }

    /// Active OS output device sample rate (Hz) when a stream is open.
    pub fn output_sample_rate(&self) -> Option<u32> {
        self.output_sample_rate
    }

    /// Active OS output device channel count when a stream is open.
    pub fn output_channels(&self) -> Option<u16> {
        self.output_channels
    }

    fn drop_output_stream(&mut self) {
        self.stream = None;
        self.output_sample_rate = None;
        self.output_channels = None;
    }

    fn ensure_output_stream_running(&mut self) {
        if let Some(ref stream) = self.stream {
            if stream.play().is_ok() {
                return;
            }
            // Output device may have been invalidated (e.g. headphones unplugged); recreate once.
            self.drop_output_stream();
        }

        match open_default_output_stream(Arc::clone(&self.shared)) {
            Ok((stream, sample_rate, channels)) => match stream.play() {
                Ok(()) => {
                    self.stream = Some(stream);
                    self.output_sample_rate = Some(sample_rate);
                    self.output_channels = Some(channels);
                    self.output_error_logged = false;
                }
                Err(err) => {
                    if !self.output_error_logged {
                        tracing::warn!(
                            error = %err,
                            "cpal output stream failed to start; continuing in silent preview mode"
                        );
                        self.output_error_logged = true;
                    }
                    self.drop_output_stream();
                }
            },
            Err(err) => {
                if !self.output_error_logged {
                    tracing::warn!(
                        error = %err,
                        "no audio output device available; continuing in silent preview mode"
                    );
                    self.output_error_logged = true;
                }
                self.drop_output_stream();
            }
        }
    }
}

impl Default for LiveAudioPreview {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for LiveAudioPreview {
    fn drop(&mut self) {
        self.shared.playing.store(false, Ordering::Release);
        self.drop_output_stream();
    }
}

/// Open the default OS audio output device via `cpal`, handling arbitrary sample formats,
/// sample rates, and channel counts cleanly.
fn open_default_output_stream(
    shared: Arc<SharedAudioState>,
) -> std::result::Result<(Stream, u32, u16), String> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or_else(|| "default audio output device not found".to_string())?;
    let supported = device
        .default_output_config()
        .map_err(|err| format!("failed to query default audio output config: {err}"))?;

    let sample_format = supported.sample_format();
    let sample_rate = supported.sample_rate();
    let channels = supported.channels();
    let stream_config: StreamConfig = supported.into();

    let stream = match sample_format {
        SampleFormat::F32 => build_typed_output_stream::<f32>(&device, stream_config, shared)?,
        SampleFormat::F64 => build_typed_output_stream::<f64>(&device, stream_config, shared)?,
        SampleFormat::I16 => build_typed_output_stream::<i16>(&device, stream_config, shared)?,
        SampleFormat::I32 => build_typed_output_stream::<i32>(&device, stream_config, shared)?,
        SampleFormat::I24 => build_typed_output_stream::<I24>(&device, stream_config, shared)?,
        SampleFormat::U16 => build_typed_output_stream::<u16>(&device, stream_config, shared)?,
        SampleFormat::U32 => build_typed_output_stream::<u32>(&device, stream_config, shared)?,
        SampleFormat::U24 => build_typed_output_stream::<U24>(&device, stream_config, shared)?,
        SampleFormat::I8 => build_typed_output_stream::<i8>(&device, stream_config, shared)?,
        SampleFormat::U8 => build_typed_output_stream::<u8>(&device, stream_config, shared)?,
        other => {
            return Err(format!("unsupported output sample format {other:?}"));
        }
    };

    Ok((stream, sample_rate, channels))
}

fn build_typed_output_stream<T>(
    device: &cpal::Device,
    config: StreamConfig,
    shared: Arc<SharedAudioState>,
) -> std::result::Result<Stream, String>
where
    T: SizedSample + FromSample<f32>,
{
    let mut state =
        CallbackRenderState::new(shared, config.sample_rate, usize::from(config.channels));
    device
        .build_output_stream(
            config,
            move |data: &mut [T], _| {
                state.fill_buffer(data);
            },
            |err| {
                tracing::debug!(error = %err, "cpal audio preview output stream error");
            },
            None,
        )
        .map_err(|err| format!("failed to build cpal output stream: {err}"))
}

#[inline]
fn fill_silence<T>(output: &mut [T])
where
    T: SizedSample + FromSample<f32>,
{
    let zero = T::from_sample(0.0f32);
    output.fill(zero);
}

#[inline]
fn write_stereo_frame<T>(dst_frame: &mut [T], left: f32, right: f32)
where
    T: SizedSample + FromSample<f32>,
{
    let l = left.clamp(-1.0, 1.0);
    let r = right.clamp(-1.0, 1.0);
    match dst_frame.len() {
        0 => {}
        1 => {
            dst_frame[0] = T::from_sample((l + r) * 0.5);
        }
        2 => {
            dst_frame[0] = T::from_sample(l);
            dst_frame[1] = T::from_sample(r);
        }
        _ => {
            let zero = T::from_sample(0.0f32);
            dst_frame[0] = T::from_sample(l);
            dst_frame[1] = T::from_sample(r);
            for ch in &mut dst_frame[2..] {
                *ch = zero;
            }
        }
    }
}

/// Mix and linearly resample `[range_start, range_end)` from `mixer` into `output` at
/// `dst_sample_rate` and `dst_channels` with zero heap allocations and continuous `f64`
/// fractional phase accumulation across calls.
///
/// Advances `cursor_frames` (in source sample-rate frame units) and returns `true` if
/// non-looping playback reached `range_end`.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_mixed_output<T>(
    mixer: &AudioPreviewMixer,
    cursor_frames: &mut f64,
    range_start: usize,
    range_end: usize,
    loop_range: bool,
    gains: &[f32],
    muted: &[bool],
    dst_sample_rate: u32,
    dst_channels: usize,
    output: &mut [T],
) -> bool
where
    T: SizedSample + FromSample<f32>,
{
    fill_silence(output);

    let dst_ch = dst_channels.max(1);
    let total_out_frames = output.len() / dst_ch;
    let total_src_frames = mixer.total_frames();
    let src_rate = mixer.sample_rate().max(1);
    let dst_rate = dst_sample_rate.max(1);

    if total_out_frames == 0 || total_src_frames == 0 || mixer.track_count() == 0 {
        return !loop_range;
    }

    let lo = range_start.min(total_src_frames);
    let hi = if range_end == 0 {
        total_src_frames
    } else {
        range_end.min(total_src_frames)
    };
    if hi <= lo {
        *cursor_frames = lo as f64;
        return !loop_range;
    }

    let lo_f = lo as f64;
    let hi_f = hi as f64;
    let span_f = hi_f - lo_f;

    if !cursor_frames.is_finite() || *cursor_frames < lo_f {
        *cursor_frames = lo_f;
    } else if *cursor_frames >= hi_f {
        if loop_range {
            *cursor_frames = lo_f + ((*cursor_frames - lo_f) % span_f);
        } else {
            *cursor_frames = hi_f;
            return true;
        }
    }

    debug_assert_eq!(mixer.channels(), PREVIEW_AUDIO_CHANNELS);

    let tracks = &mixer.tracks().tracks;
    let track_count = tracks.len().min(MAX_CALLBACK_TRACKS);
    let mut effective_gains = [1.0_f32; MAX_CALLBACK_TRACKS];
    for (t, dst) in effective_gains.iter_mut().take(track_count).enumerate() {
        let is_muted = muted.get(t).copied().unwrap_or(false);
        let gain = gains.get(t).copied().unwrap_or(1.0);
        *dst = if is_muted || !gain.is_finite() {
            0.0
        } else {
            gain.clamp(0.0, MAX_TRACK_GAIN)
        };
    }

    let is_one_to_one = dst_rate == src_rate;
    let step = if is_one_to_one {
        1.0
    } else {
        f64::from(src_rate) / f64::from(dst_rate)
    };

    let mut pos = *cursor_frames;
    let mut reached_end = false;

    for out_i in 0..total_out_frames {
        if pos >= hi_f {
            if loop_range {
                pos = lo_f + ((pos - lo_f) % span_f);
            } else {
                pos = hi_f;
                reached_end = true;
                break;
            }
        }

        let (l, r) = if is_one_to_one {
            let idx = (pos.floor() as usize).clamp(lo, hi - 1);
            mix_tracks_at_frame(tracks, idx, &effective_gains[..track_count])
        } else {
            let idx0 = (pos.floor() as usize).clamp(lo, hi - 1);
            let idx1 = if idx0 + 1 < hi {
                idx0 + 1
            } else if loop_range {
                lo
            } else {
                idx0
            };
            let frac = (pos - idx0 as f64).clamp(0.0, 1.0) as f32;
            mix_tracks_interpolated(tracks, idx0, idx1, frac, &effective_gains[..track_count])
        };

        let dst_start = out_i * dst_ch;
        write_stereo_frame(&mut output[dst_start..dst_start + dst_ch], l, r);

        pos += step;
        if pos >= hi_f {
            if loop_range {
                pos = lo_f + ((pos - lo_f) % span_f);
            } else {
                pos = hi_f;
                reached_end = true;
                break;
            }
        }
    }

    *cursor_frames = pos;
    reached_end
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;

    use cliprs_editor::{DecodedAudioTrack, DecodedAudioTracks};

    use super::*;

    fn make_constant_track(
        track_index: usize,
        frames: usize,
        left: f32,
        right: f32,
    ) -> DecodedAudioTrack {
        let mut samples = Vec::with_capacity(frames * 2);
        for _ in 0..frames {
            samples.push(left);
            samples.push(right);
        }
        DecodedAudioTrack {
            track_index,
            sample_rate: PREVIEW_AUDIO_SAMPLE_RATE,
            channels: PREVIEW_AUDIO_CHANNELS,
            samples,
            truncated: false,
        }
    }

    fn make_ramp_track(track_index: usize, frames: usize) -> DecodedAudioTrack {
        let mut samples = Vec::with_capacity(frames * 2);
        let denom = frames.max(1) as f32;
        for i in 0..frames {
            let v = (i as f32 / denom) * 0.6;
            samples.push(v);
            samples.push(-v);
        }
        DecodedAudioTrack {
            track_index,
            sample_rate: PREVIEW_AUDIO_SAMPLE_RATE,
            channels: PREVIEW_AUDIO_CHANNELS,
            samples,
            truncated: false,
        }
    }

    fn make_sine_track(
        track_index: usize,
        frames: usize,
        freq_hz: f32,
        amp: f32,
    ) -> DecodedAudioTrack {
        let mut samples = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let s = ((i as f32) * TAU * freq_hz / (PREVIEW_AUDIO_SAMPLE_RATE as f32)).sin() * amp;
            samples.push(s);
            samples.push(-s);
        }
        DecodedAudioTrack {
            track_index,
            sample_rate: PREVIEW_AUDIO_SAMPLE_RATE,
            channels: PREVIEW_AUDIO_CHANNELS,
            samples,
            truncated: false,
        }
    }

    fn max_adjacent_stereo_jump(interleaved: &[f32]) -> f32 {
        let frames = interleaved.len() / 2;
        let mut max_jump = 0.0_f32;
        for i in 1..frames {
            let dl = (interleaved[i * 2] - interleaved[(i - 1) * 2]).abs();
            let dr = (interleaved[i * 2 + 1] - interleaved[(i - 1) * 2 + 1]).abs();
            max_jump = max_jump.max(dl).max(dr);
        }
        max_jump
    }

    #[test]
    fn atomic_playhead_seek_trim_loop_and_levels_work_without_audio_hardware() {
        let track0 = make_constant_track(0, PREVIEW_AUDIO_SAMPLE_RATE as usize * 2, 0.25, 0.50);
        let track1 = make_constant_track(1, PREVIEW_AUDIO_SAMPLE_RATE as usize * 2, 0.15, -0.20);
        let mixer = Arc::new(DecodedAudioTracks::new(vec![track0, track1]).into_mixer());

        let mut player = LiveAudioPreview::new();
        assert!(!player.has_audio());
        assert_eq!(player.current_timestamp_secs(), None);
        assert!(!player.is_output_available());

        player.load(Arc::clone(&mixer));
        assert!(player.has_audio());
        assert_eq!(player.current_timestamp_secs(), Some(0.0));
        assert!((player.duration_secs() - 2.0).abs() < 1e-6);

        player.seek_secs(1.25);
        let ts = player.current_timestamp_secs().expect("loaded timestamp");
        assert!((ts - 1.25).abs() < 1e-4);

        // Seeking beyond duration clamps cleanly to clip end.
        player.seek_secs(99.0);
        let clamped_ts = player.current_timestamp_secs().expect("clamped timestamp");
        assert!((clamped_ts - 2.0).abs() < 1e-4);

        // Exercise live callback state directly with gains & mute updates (no OS device needed).
        player.seek_secs(0.5);
        player.set_trim_loop(0.5, 1.5, true);
        player.set_track_levels(&[1.0, 2.0], &[false, false]);
        player.shared.playing.store(true, Ordering::Release);

        let mut cb = CallbackRenderState::new(Arc::clone(&player.shared), 48_000, 2);
        // 512 frames covers the 240-frame (~5 ms) de-click fade-in plus steady state.
        let mut buf = [0.0f32; 512 * 2];
        cb.fill_buffer(&mut buf);

        // Sample 0 ramps smoothly from silence (no hard step to 0.55).
        assert!(
            buf[0].abs() < 0.01,
            "expected smooth fade-in, got {}",
            buf[0]
        );
        // Steady-state after 240 frames: L = 0.25*1 + 0.15*2 = 0.55; R = 0.50*1 + (-0.20)*2 = 0.10.
        assert!(
            (buf[511 * 2] - 0.55).abs() < 1e-5,
            "got steady L={}",
            buf[511 * 2]
        );
        assert!(
            (buf[511 * 2 + 1] - 0.10).abs() < 1e-5,
            "got steady R={}",
            buf[511 * 2 + 1]
        );

        // Muting track 1 smoothly ramps down over ~5 ms to track 0 alone (0.25, 0.50).
        player.set_track_levels(&[1.0, 2.0], &[false, true]);
        cb.fill_buffer(&mut buf);
        assert!(
            (buf[511 * 2] - 0.25).abs() < 1e-5,
            "muted track1 steady L={}",
            buf[511 * 2]
        );
        assert!(
            (buf[511 * 2 + 1] - 0.50).abs() < 1e-5,
            "muted track1 steady R={}",
            buf[511 * 2 + 1]
        );

        // Playhead advanced by 1024 stereo frames from 0.5s (= 24000 -> 25024 frames).
        let after_ts = player.current_timestamp_secs().expect("after callback");
        let expected_ts = (24_000.0 + 1024.0) / 48_000.0;
        assert!(
            (after_ts - expected_ts).abs() < 1e-4,
            "expected {expected_ts}, got {after_ts}"
        );

        // Pausing fades out smoothly over ~5 ms (240 frames) and settles to exact silence.
        player.pause();
        cb.fill_buffer(&mut buf);
        assert_eq!(buf[511 * 2], 0.0, "expected silence after 5 ms pause fade");
        assert_eq!(buf[511 * 2 + 1], 0.0);
        // Subsequent callback while paused outputs exact all-zero silence.
        cb.fill_buffer(&mut buf);
        assert!(buf.iter().all(|&s| s == 0.0));

        // Clearing resets loaded state cleanly.
        player.clear();
        assert!(!player.has_audio());
        assert_eq!(player.current_timestamp_secs(), None);
    }

    #[test]
    fn declick_ramps_eliminate_clicks_on_play_pause_seek_loop_and_mute() {
        // Track with opposite polarity halves: [+0.7, -0.7] in first half, [-0.7, +0.7] in second.
        let half = 2_400usize;
        let mut samples = Vec::with_capacity(half * 4);
        for _ in 0..half {
            samples.push(0.7);
            samples.push(-0.7);
        }
        for _ in 0..half {
            samples.push(-0.7);
            samples.push(0.7);
        }
        let track = DecodedAudioTrack {
            track_index: 0,
            sample_rate: PREVIEW_AUDIO_SAMPLE_RATE,
            channels: PREVIEW_AUDIO_CHANNELS,
            samples,
            truncated: false,
        };
        let mixer = Arc::new(DecodedAudioTracks::new(vec![track]).into_mixer());

        let mut player = LiveAudioPreview::new();
        player.load(mixer);
        player.set_trim_loop(0.0, 0.10, true); // loops across +0.7 -> -0.7 seam AND -0.7 -> +0.7 wrap
        player.set_track_levels(&[1.0], &[false]);
        player.shared.playing.store(true, Ordering::Release);

        let mut cb = CallbackRenderState::new(Arc::clone(&player.shared), 48_000, 2);
        let mut stream_out = Vec::new();
        let mut block = [0.0f32; 512 * 2];

        // 1. Play fade-in (0.0 -> +0.7).
        cb.fill_buffer(&mut block);
        stream_out.extend_from_slice(&block);
        assert!(
            max_adjacent_stereo_jump(&block) < 0.015,
            "play fade-in jump too large: {}",
            max_adjacent_stereo_jump(&block)
        );
        assert!((block[511 * 2] - 0.7).abs() < 1e-5);

        // 2. Hard seek from +0.7 region directly into -0.7 region.
        player.seek_secs(0.06); // frame 2880 (-0.7, +0.7)
        cb.fill_buffer(&mut block);
        let boundary_jump = (block[0] - stream_out[stream_out.len() - 2]).abs();
        assert!(
            boundary_jump < 0.02,
            "seek boundary jump too large: {boundary_jump}"
        );
        assert!(
            max_adjacent_stereo_jump(&block) < 0.02,
            "seek crossfade jump too large: {}",
            max_adjacent_stereo_jump(&block)
        );
        assert!((block[511 * 2] + 0.7).abs() < 1e-5);
        stream_out.extend_from_slice(&block);

        // 3. Loop wrap across end (-0.7) -> start (+0.7).
        player.seek_secs(0.095); // frame 4560 (240 frames before loop end at 4800)
        cb.fill_buffer(&mut block);
        let prev_l = block[511 * 2];
        // Render one more block so wrap crossfade fully settles to +0.7.
        cb.fill_buffer(&mut block);
        let wrap_boundary_jump = (block[0] - prev_l).abs();
        assert!(
            wrap_boundary_jump < 0.02,
            "loop wrap boundary jump too large: {wrap_boundary_jump}"
        );
        assert!(
            max_adjacent_stereo_jump(&block) < 0.02,
            "loop wrap crossfade jump too large: {}",
            max_adjacent_stereo_jump(&block)
        );
        assert!((block[511 * 2] - 0.7).abs() < 1e-5);

        // 4. Live mute toggle (+0.7 -> 0.0) & unmute (0.0 -> +0.7).
        let before_mute_l = block[511 * 2];
        player.set_track_levels(&[1.0], &[true]);
        cb.fill_buffer(&mut block);
        assert!(
            (block[0] - before_mute_l).abs() < 0.015,
            "mute boundary jump too large: {}",
            (block[0] - before_mute_l).abs()
        );
        assert!(
            max_adjacent_stereo_jump(&block) < 0.015,
            "mute ramp jump too large: {}",
            max_adjacent_stereo_jump(&block)
        );
        assert_eq!(block[511 * 2], 0.0);

        player.set_track_levels(&[1.0], &[false]);
        cb.fill_buffer(&mut block);
        assert!(
            block[0].abs() < 0.015,
            "unmute start jump too large: {}",
            block[0]
        );
        assert!(
            max_adjacent_stereo_jump(&block) < 0.015,
            "unmute ramp jump too large: {}",
            max_adjacent_stereo_jump(&block)
        );
        assert!((block[511 * 2] - 0.7).abs() < 1e-5);

        // 5. Pause fade-out (+0.7 -> 0.0).
        let before_pause_l = block[511 * 2];
        player.pause();
        cb.fill_buffer(&mut block);
        assert!(
            (block[0] - before_pause_l).abs() < 0.015,
            "pause start jump too large: {}",
            (block[0] - before_pause_l).abs()
        );
        assert!(
            max_adjacent_stereo_jump(&block) < 0.015,
            "pause fade-out jump too large: {}",
            max_adjacent_stereo_jump(&block)
        );
        assert_eq!(block[511 * 2], 0.0);
    }

    #[test]
    fn cross_callback_resampling_preserves_exact_phase_continuity() {
        let src_frames = PREVIEW_AUDIO_SAMPLE_RATE as usize; // 1.0s clean 440 Hz sine
        let mixer = Arc::new(
            DecodedAudioTracks::new(vec![make_sine_track(0, src_frames, 440.0, 0.5)]).into_mixer(),
        );

        for &dst_rate in &[44_100u32, 48_000, 96_000] {
            // 1. Compare chunked callbacks (odd 137-frame chunks) vs one monolithic render.
            let total_out_frames = 2_048usize;
            let mut mono_cursor = 0.0;
            let mut monolithic = vec![0.0f32; total_out_frames * 2];
            render_mixed_output(
                &mixer,
                &mut mono_cursor,
                0,
                src_frames,
                false,
                &[1.0],
                &[false],
                dst_rate,
                2,
                &mut monolithic,
            );

            let mut chunk_cursor = 0.0;
            let mut chunked = vec![0.0f32; total_out_frames * 2];
            let mut offset = 0usize;
            while offset < total_out_frames {
                let n = (total_out_frames - offset).min(137);
                render_mixed_output(
                    &mixer,
                    &mut chunk_cursor,
                    0,
                    src_frames,
                    false,
                    &[1.0],
                    &[false],
                    dst_rate,
                    2,
                    &mut chunked[offset * 2..(offset + n) * 2],
                );
                offset += n;
            }

            assert!(
                (mono_cursor - chunk_cursor).abs() < 1e-9,
                "cursor drift at {dst_rate} Hz: mono={mono_cursor} vs chunked={chunk_cursor}"
            );
            for i in 0..chunked.len() {
                assert!(
                    (monolithic[i] - chunked[i]).abs() < 1e-5,
                    "resampling mismatch at {dst_rate} Hz sample {i}: mono={} vs chunked={}",
                    monolithic[i],
                    chunked[i]
                );
            }

            // 2. Verify CallbackRenderState across consecutive OS callbacks has zero crackle.
            let mut player = LiveAudioPreview::new();
            player.load(Arc::clone(&mixer));
            player.set_track_levels(&[1.0], &[false]);
            player.shared.playing.store(true, Ordering::Release);

            let mut cb = CallbackRenderState::new(Arc::clone(&player.shared), dst_rate, 2);
            let mut continuous = Vec::new();
            let mut block = [0.0f32; 256 * 2];
            for _ in 0..12 {
                cb.fill_buffer(&mut block);
                continuous.extend_from_slice(&block);
            }

            // Theoretical max step of a 0.5-amp 440 Hz sine at `dst_rate`, with small headroom.
            let max_allowed_step = 0.5 * TAU * 440.0 / (dst_rate as f32) + 0.01;
            let measured_jump = max_adjacent_stereo_jump(&continuous);
            assert!(
                measured_jump <= max_allowed_step,
                "boundary crackle detected at {dst_rate} Hz: jump={measured_jump:.5} > {max_allowed_step:.5}"
            );
        }
    }

    #[test]
    fn linear_resampling_preserves_timing_slope_and_channel_downmix_or_expansion() {
        let src_frames = PREVIEW_AUDIO_SAMPLE_RATE as usize; // 1.0 second linear ramp 0.0 -> 0.6
        let mixer = DecodedAudioTracks::new(vec![make_ramp_track(0, src_frames)]).into_mixer();

        // 1. Resample 48 kHz -> 44.1 kHz stereo for 4410 output frames (= 0.100s = 4800 src frames).
        let mut cursor = 0.0;
        let mut out_44k = vec![0.0f32; 4_410 * 2];
        let ended = render_mixed_output(
            &mixer,
            &mut cursor,
            0,
            src_frames,
            false,
            &[1.0],
            &[false],
            44_100,
            2,
            &mut out_44k,
        );
        assert!(!ended);
        assert!(
            (cursor - 4_800.0).abs() < 1.5,
            "expected ~4800 src frames after 0.1s at 44.1kHz, got {cursor}"
        );
        // Check midpoint sample (frame 2205 @ 44.1kHz -> src frame 2400 -> value 2400/48000 * 0.6 = 0.03).
        let mid_l = out_44k[2_205 * 2];
        let mid_r = out_44k[2_205 * 2 + 1];
        assert!((mid_l - 0.03).abs() < 1e-3, "mid_l={mid_l}");
        assert!((mid_r + 0.03).abs() < 1e-3, "mid_r={mid_r}");

        // 2. Resample 48 kHz -> 96 kHz mono (downmixes L+R / 2 -> 0.3 for constant L=0.4, R=0.2).
        let const_mixer =
            DecodedAudioTracks::new(vec![make_constant_track(0, 4800, 0.4, 0.2)]).into_mixer();
        let mut mono_cursor = 0.0;
        let mut mono_out = vec![0.0f32; 960]; // 10ms at 96kHz = 480 src frames
        let mono_ended = render_mixed_output(
            &const_mixer,
            &mut mono_cursor,
            0,
            4800,
            false,
            &[1.0],
            &[false],
            96_000,
            1,
            &mut mono_out,
        );
        assert!(!mono_ended);
        assert!((mono_cursor - 480.0).abs() < 1.0);
        assert!((mono_out[100] - 0.3).abs() < 1e-4, "mono={}", mono_out[100]);

        // 3. Multichannel (4ch) places stereo in front L/R and zeroes rear channels.
        let mut quad_cursor = 0.0;
        let mut quad_out = vec![0.0f32; 64 * 4];
        let _ = render_mixed_output(
            &const_mixer,
            &mut quad_cursor,
            0,
            4800,
            false,
            &[1.0],
            &[false],
            48_000,
            4,
            &mut quad_out,
        );
        assert!((quad_out[0] - 0.4).abs() < 1e-5);
        assert!((quad_out[1] - 0.2).abs() < 1e-5);
        assert_eq!(quad_out[2], 0.0);
        assert_eq!(quad_out[3], 0.0);
    }

    #[test]
    fn resampled_loop_and_non_loop_trim_bounds_wrap_and_stop_cleanly() {
        let mixer =
            DecodedAudioTracks::new(vec![make_constant_track(0, 4_800, 0.5, -0.5)]).into_mixer();

        // Loop inside [1000, 1500) at 44.1 kHz across multiple loop cycles.
        let mut loop_cursor = 1_400.0;
        let mut loop_out = vec![0.0f32; 2_000 * 2];
        let loop_ended = render_mixed_output(
            &mixer,
            &mut loop_cursor,
            1_000,
            1_500,
            true,
            &[1.0],
            &[false],
            44_100,
            2,
            &mut loop_out,
        );
        assert!(!loop_ended);
        assert!(
            (1_000.0..1_500.0).contains(&loop_cursor),
            "cursor={loop_cursor}"
        );
        assert!((loop_out[1_999 * 2] - 0.5).abs() < 1e-4);

        // Non-loop stops cleanly at range_end and zero-fills remaining samples.
        let mut stop_cursor = 1_450.0;
        let mut stop_out = vec![0.0f32; 500 * 2];
        let stop_ended = render_mixed_output(
            &mixer,
            &mut stop_cursor,
            1_000,
            1_500,
            false,
            &[1.0],
            &[false],
            44_100,
            2,
            &mut stop_out,
        );
        assert!(stop_ended);
        assert!((stop_cursor - 1_500.0).abs() < 1e-6);
        assert!((stop_out[0] - 0.5).abs() < 1e-4);
        assert_eq!(stop_out[499 * 2], 0.0);
        assert_eq!(stop_out[499 * 2 + 1], 0.0);
    }

    #[test]
    fn callback_respects_playback_rate_scaling() {
        let total = 48_000usize;
        let samples = vec![0.25f32; total * 2];
        let mixer = Arc::new(AudioPreviewMixer::new(cliprs_editor::DecodedAudioTracks {
            sample_rate: 48_000,
            channels: 2,
            tracks: vec![DecodedAudioTrack {
                track_index: 0,
                sample_rate: 48_000,
                channels: 2,
                truncated: false,
                samples,
            }],
        }));

        let shared = Arc::new(SharedAudioState::new());
        shared.source_sample_rate.store(48_000, Ordering::Release);
        shared.total_frames.store(total as u64, Ordering::Release);
        {
            let mut slot = shared.mixer_slot.lock();
            slot.generation = 1;
            slot.mixer = Some(mixer);
        }
        shared.playing.store(true, Ordering::Release);

        // 0.5x speed: 1000 output frames advances cursor by ~500 source frames.
        shared
            .playback_rate_bits
            .store(0.5_f64.to_bits(), Ordering::Release);
        let mut cb = CallbackRenderState::new(Arc::clone(&shared), 48_000, 2);
        let mut buf = vec![0.0f32; 1_000 * 2];
        cb.fill_buffer(&mut buf);
        assert!(
            (cb.cursor_frames - 500.0).abs() < 1e-6,
            "0.5x cursor expected 500, got {}",
            cb.cursor_frames
        );

        // 2.0x speed: next 1000 output frames advances cursor by ~2000 source frames (to ~2500).
        shared
            .playback_rate_bits
            .store(2.0_f64.to_bits(), Ordering::Release);
        cb.fill_buffer(&mut buf);
        assert!(
            (cb.cursor_frames - 2_500.0).abs() < 1e-6,
            "2.0x cursor expected 2500, got {}",
            cb.cursor_frames
        );
    }
}
