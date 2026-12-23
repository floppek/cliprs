//! Cross-platform audio DSP utilities, pure-Rust RNNoise (`nnnoiseless`) microphone
//! denoising, linear resampling, channel adaptation, gain/soft-clipping, PCM conversion,
//! and ISO 14496-3 AAC-LC `AudioSpecificConfig` / ADTS framing helpers.

use std::collections::VecDeque;

use bytes::Bytes;
use cliprs_common::{AudioPcmFrame, AudioTrackSettings, ClipError, Result};
use nnnoiseless::DenoiseState;

use crate::clock::samples_to_us;

/// Required sample rate (Hz) for RNNoise (`nnnoiseless`) processing.
pub const RNNOISE_SAMPLE_RATE: u32 = 48_000;

/// Exact per-channel sample frame count processed by each RNNoise step (10 ms @ 48 kHz).
pub const RNNOISE_FRAME_SIZE: usize = DenoiseState::FRAME_SIZE;

/// Standard AAC-LC access unit sample count per channel (1024 PCM samples).
pub const AAC_FRAME_SAMPLES: usize = 1024;

/// Scale factor converting normalized `[-1.0, 1.0]` float PCM to RNNoise's `i16`-scale float input.
const RNNOISE_SCALE: f32 = 32_768.0;
const RNNOISE_MIN: f32 = -32_768.0;
const RNNOISE_MAX: f32 = 32_767.0;

/// Linear knee threshold above which [`soft_clip_sample`] smoothly compresses toward `±1.0`.
const SOFT_CLIP_KNEE: f32 = 0.95;

/// Stateful, multi-channel interleaved `f32` linear resampler.
///
/// Preserves fractional sample phase and the boundary frame across calls so arbitrary
/// capture packet sizes resample continuously without clicks or dropped samples.
#[derive(Debug, Clone)]
pub struct LinearResampler {
    in_rate: u32,
    out_rate: u32,
    channels: usize,
    /// Input-frames-per-output-frame ratio (`in_rate / out_rate`).
    step: f64,
    /// Fractional position inside the sliding buffer `[prev_frame, input[0], input[1], ...]`.
    phase: f64,
    prev_frame: Vec<f32>,
    has_prev: bool,
}

impl LinearResampler {
    /// Construct a new resampler converting interleaved `channels`-channel PCM from
    /// `in_rate` Hz to `out_rate` Hz.
    pub fn new(in_rate: u32, out_rate: u32, channels: u16) -> Result<Self> {
        if in_rate == 0 || out_rate == 0 {
            return Err(ClipError::InvalidArgument(format!(
                "resampler sample rates must be > 0 (got {in_rate} -> {out_rate})"
            )));
        }
        if channels == 0 {
            return Err(ClipError::InvalidArgument(
                "resampler channel count must be >= 1".to_string(),
            ));
        }

        let ch = usize::from(channels);
        Ok(Self {
            in_rate,
            out_rate,
            channels: ch,
            step: f64::from(in_rate) / f64::from(out_rate),
            phase: 0.0,
            prev_frame: vec![0.0; ch],
            has_prev: false,
        })
    }

    #[inline]
    pub fn in_rate(&self) -> u32 {
        self.in_rate
    }

    #[inline]
    pub fn out_rate(&self) -> u32 {
        self.out_rate
    }

    #[inline]
    pub fn channels(&self) -> u16 {
        self.channels as u16
    }

    /// Reset internal filter history and fractional phase.
    pub fn reset(&mut self) {
        self.phase = 0.0;
        self.prev_frame.fill(0.0);
        self.has_prev = false;
    }

    /// Resample interleaved `input` samples and append results to `output`.
    pub fn process(&mut self, input: &[f32], output: &mut Vec<f32>) {
        let ch = self.channels;
        let in_frames = input.len() / ch;
        if in_frames == 0 {
            return;
        }

        if self.in_rate == self.out_rate {
            output.reserve(in_frames * ch);
            for &s in &input[..in_frames * ch] {
                output.push(sanitize_sample(s));
            }
            return;
        }

        // Virtual timeline layout for this call:
        //   if has_prev: index 0 is `prev_frame`, indices 1..=in_frames are `input[0..in_frames]`
        //                (total_frames = in_frames + 1, valid interpolation for pos < in_frames)
        //   if !has_prev: indices 0..in_frames are `input[0..in_frames]`
        //                (total_frames = in_frames, valid interpolation for pos < in_frames - 1)
        let offset = usize::from(self.has_prev);
        let total_frames = in_frames + offset;

        if total_frames < 2 {
            // Single first frame ever seen: store as `prev_frame` and emit at phase 0.
            for (c, &sample) in input.iter().enumerate().take(ch) {
                let s = sanitize_sample(sample);
                self.prev_frame[c] = s;
                output.push(s);
            }
            self.has_prev = true;
            self.phase = self.step;
            return;
        }

        let estimated_out = (((total_frames as f64) / self.step).ceil() as usize).saturating_add(2);
        output.reserve(estimated_out * ch);

        let limit = (total_frames - 1) as f64;
        let mut pos = self.phase;

        while pos < limit {
            let idx0 = pos.floor() as usize;
            let idx1 = idx0 + 1;
            let frac = (pos - idx0 as f64) as f32;

            for c in 0..ch {
                let s0 = self.virtual_sample(input, offset, idx0, c);
                let s1 = self.virtual_sample(input, offset, idx1, c);
                output.push(s0 + (s1 - s0) * frac);
            }

            pos += self.step;
        }

        // Shift `prev_frame` to the last input frame and adjust `phase` so index 0 on the
        // next call maps to that same sample.
        let last_start = (in_frames - 1) * ch;
        for c in 0..ch {
            self.prev_frame[c] = sanitize_sample(input[last_start + c]);
        }
        self.phase = (pos - limit).max(0.0);
        self.has_prev = true;
    }

    #[inline]
    fn virtual_sample(&self, input: &[f32], offset: usize, frame_idx: usize, ch_idx: usize) -> f32 {
        if offset == 1 {
            if frame_idx == 0 {
                self.prev_frame[ch_idx]
            } else {
                sanitize_sample(input[(frame_idx - 1) * self.channels + ch_idx])
            }
        } else {
            sanitize_sample(input[frame_idx * self.channels + ch_idx])
        }
    }
}

/// Real-time pure-Rust RNNoise (`nnnoiseless`) audio denoiser supporting mono and stereo
/// streams, arbitrary input chunk sizes, and automatic resampling to/from 48 kHz.
///
/// Internally maintains:
/// - Independent [`DenoiseState`] instances per channel (preventing stereo crosstalk),
/// - An optional input [`LinearResampler`] when `input_sample_rate != 48_000`,
/// - Leftover per-channel sample FIFOs so arbitrary WASAPI/synthetic packet sizes never
///   drop or distort samples across the 480-sample (10 ms) RNNoise frame boundary,
/// - An optional output [`LinearResampler`] if `output_sample_rate != 48_000`.
pub struct RnnoiseProcessor {
    input_sample_rate: u32,
    output_sample_rate: u32,
    channels: u16,
    states: Vec<Box<DenoiseState<'static>>>,
    input_resampler: Option<LinearResampler>,
    output_resampler: Option<LinearResampler>,
    /// Per-channel FIFO of 48 kHz float samples in `[-1.0, 1.0]`.
    fifos: Vec<VecDeque<f32>>,
    /// Scratch buffers to avoid per-frame heap allocations.
    resample_buf: Vec<f32>,
    in_frame_buf: [f32; RNNOISE_FRAME_SIZE],
    out_frame_buf: [f32; RNNOISE_FRAME_SIZE],
    /// Most recent voice activity probability reported by RNNoise (`0.0..=1.0`).
    last_vad_prob: f32,
}

impl std::fmt::Debug for RnnoiseProcessor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RnnoiseProcessor")
            .field("input_sample_rate", &self.input_sample_rate)
            .field("output_sample_rate", &self.output_sample_rate)
            .field("channels", &self.channels)
            .field("pending_frames", &self.pending_frames())
            .field("last_vad_prob", &self.last_vad_prob)
            .finish()
    }
}

impl RnnoiseProcessor {
    /// Create a new RNNoise processor that accepts `input_sample_rate` Hz mono/stereo PCM
    /// and outputs denoised 48 kHz PCM (resampling automatically if `input_sample_rate != 48_000`).
    pub fn new(input_sample_rate: u32, channels: u16) -> Result<Self> {
        Self::with_output_rate(input_sample_rate, RNNOISE_SAMPLE_RATE, channels)
    }

    /// Create a new RNNoise processor with explicit input and output sample rates.
    pub fn with_output_rate(
        input_sample_rate: u32,
        output_sample_rate: u32,
        channels: u16,
    ) -> Result<Self> {
        if input_sample_rate == 0 || output_sample_rate == 0 {
            return Err(ClipError::InvalidArgument(format!(
                "RNNoise sample rates must be > 0 (got {input_sample_rate} -> {output_sample_rate})"
            )));
        }
        if !matches!(channels, 1 | 2) {
            return Err(ClipError::InvalidArgument(format!(
                "RNNoise supports 1 (mono) or 2 (stereo) channels, got {channels}"
            )));
        }

        let ch = usize::from(channels);
        let states = (0..ch).map(|_| DenoiseState::new()).collect();
        let fifos = (0..ch)
            .map(|_| VecDeque::with_capacity(RNNOISE_FRAME_SIZE * 2))
            .collect();

        let input_resampler = if input_sample_rate != RNNOISE_SAMPLE_RATE {
            Some(LinearResampler::new(
                input_sample_rate,
                RNNOISE_SAMPLE_RATE,
                channels,
            )?)
        } else {
            None
        };

        let output_resampler = if output_sample_rate != RNNOISE_SAMPLE_RATE {
            Some(LinearResampler::new(
                RNNOISE_SAMPLE_RATE,
                output_sample_rate,
                channels,
            )?)
        } else {
            None
        };

        Ok(Self {
            input_sample_rate,
            output_sample_rate,
            channels,
            states,
            input_resampler,
            output_resampler,
            fifos,
            resample_buf: Vec::with_capacity(RNNOISE_FRAME_SIZE * ch * 2),
            in_frame_buf: [0.0; RNNOISE_FRAME_SIZE],
            out_frame_buf: [0.0; RNNOISE_FRAME_SIZE],
            last_vad_prob: 0.0,
        })
    }

    #[inline]
    pub fn input_sample_rate(&self) -> u32 {
        self.input_sample_rate
    }

    #[inline]
    pub fn output_sample_rate(&self) -> u32 {
        self.output_sample_rate
    }

    #[inline]
    pub fn channels(&self) -> u16 {
        self.channels
    }

    /// Number of 48 kHz per-channel sample frames currently buffered awaiting the next 480-sample step.
    #[inline]
    pub fn pending_frames(&self) -> usize {
        self.fifos.first().map_or(0, VecDeque::len)
    }

    /// Most recent voice activity detection (VAD) probability (`0.0..=1.0`).
    #[inline]
    pub fn last_vad_probability(&self) -> f32 {
        self.last_vad_prob
    }

    /// Reset internal RNNoise RNN state, resamplers, and leftover FIFOs.
    pub fn reset(&mut self) {
        for state in &mut self.states {
            *state = DenoiseState::new();
        }
        if let Some(resampler) = &mut self.input_resampler {
            resampler.reset();
        }
        if let Some(resampler) = &mut self.output_resampler {
            resampler.reset();
        }
        for fifo in &mut self.fifos {
            fifo.clear();
        }
        self.last_vad_prob = 0.0;
    }

    /// Denoise an interleaved `f32` PCM buffer (`[-1.0, 1.0]`) of arbitrary length.
    ///
    /// Returns denoised interleaved `f32` PCM at `output_sample_rate()` Hz (always finite and
    /// bounded to `[-1.0, 1.0]`). Any partial remainder under 480 frames at 48 kHz is kept in
    /// the internal FIFO until the next `process()` or `flush()` call.
    pub fn process(&mut self, interleaved_input: &[f32]) -> Vec<f32> {
        let ch = usize::from(self.channels);
        let full_samples = (interleaved_input.len() / ch) * ch;
        if full_samples == 0 {
            return Vec::new();
        }
        let aligned_input = &interleaved_input[..full_samples];

        // 1. Convert input to 48 kHz interleaved samples.
        let samples_48k: &[f32] = if let Some(resampler) = &mut self.input_resampler {
            self.resample_buf.clear();
            resampler.process(aligned_input, &mut self.resample_buf);
            &self.resample_buf
        } else {
            aligned_input
        };

        // 2. De-interleave into per-channel 48 kHz FIFOs.
        let frames_48k = samples_48k.len() / ch;
        for frame_idx in 0..frames_48k {
            let base = frame_idx * ch;
            for c in 0..ch {
                self.fifos[c].push_back(sanitize_sample(samples_48k[base + c]));
            }
        }

        // 3. Process all complete 480-sample RNNoise frames.
        let mut denoised_48k = self.drain_complete_frames_48k();
        if denoised_48k.is_empty() {
            return denoised_48k;
        }

        // 4. Optional output resampling if target rate != 48 kHz.
        if let Some(out_resampler) = &mut self.output_resampler {
            let mut resampled = Vec::new();
            out_resampler.process(&denoised_48k, &mut resampled);
            for s in &mut resampled {
                *s = sanitize_sample(*s).clamp(-1.0, 1.0);
            }
            resampled
        } else {
            // Ensure values stay strictly bounded.
            for s in &mut denoised_48k {
                *s = sanitize_sample(*s).clamp(-1.0, 1.0);
            }
            denoised_48k
        }
    }

    /// Process an [`AudioPcmFrame`] in place, updating `sample_rate`, `samples`, and adjusting
    /// `pts_us` backward for buffered FIFO latency so timestamps remain continuous.
    pub fn process_frame_in_place(&mut self, frame: &mut AudioPcmFrame) -> Result<()> {
        if frame.channels != self.channels {
            return Err(ClipError::InvalidArgument(format!(
                "RnnoiseProcessor expected {} channels, got {}",
                self.channels, frame.channels
            )));
        }
        if frame.sample_rate != self.input_sample_rate {
            return Err(ClipError::InvalidArgument(format!(
                "RnnoiseProcessor expected {} Hz input, got {} Hz",
                self.input_sample_rate, frame.sample_rate
            )));
        }

        let pending_before_us =
            samples_to_us(self.pending_frames() as u64, RNNOISE_SAMPLE_RATE) as i64;
        let out_samples = self.process(&frame.samples);
        frame.pts_us = frame.pts_us.saturating_sub(pending_before_us).max(0);
        frame.sample_rate = self.output_sample_rate;
        frame.samples = out_samples;
        Ok(())
    }

    /// Flush any leftover buffered samples (< 480 frames at 48 kHz) by zero-padding to a full
    /// RNNoise frame and returning the exact remaining sample count.
    pub fn flush(&mut self) -> Vec<f32> {
        let remaining = self.pending_frames();
        if remaining == 0 {
            return Vec::new();
        }

        let ch = usize::from(self.channels);
        let rem_mod = remaining % RNNOISE_FRAME_SIZE;
        let pad_frames = if rem_mod == 0 {
            0
        } else {
            RNNOISE_FRAME_SIZE - rem_mod
        };
        if pad_frames > 0 {
            for fifo in self.fifos.iter_mut().take(ch) {
                for _ in 0..pad_frames {
                    fifo.push_back(0.0);
                }
            }
        }

        let mut denoised_48k = self.drain_complete_frames_48k();
        denoised_48k.truncate(remaining * ch);

        if let Some(out_resampler) = &mut self.output_resampler {
            let mut resampled = Vec::new();
            out_resampler.process(&denoised_48k, &mut resampled);
            for s in &mut resampled {
                *s = sanitize_sample(*s).clamp(-1.0, 1.0);
            }
            resampled
        } else {
            for s in &mut denoised_48k {
                *s = sanitize_sample(*s).clamp(-1.0, 1.0);
            }
            denoised_48k
        }
    }

    fn drain_complete_frames_48k(&mut self) -> Vec<f32> {
        let ch = usize::from(self.channels);
        let available_blocks = self.pending_frames() / RNNOISE_FRAME_SIZE;
        if available_blocks == 0 {
            return Vec::new();
        }

        let mut out_48k = vec![0.0_f32; available_blocks * RNNOISE_FRAME_SIZE * ch];

        for block_idx in 0..available_blocks {
            let block_base = block_idx * RNNOISE_FRAME_SIZE * ch;
            let mut vad_sum = 0.0_f32;

            for c in 0..ch {
                let fifo = &mut self.fifos[c];
                for dst in &mut self.in_frame_buf {
                    let s = fifo.pop_front().unwrap_or(0.0);
                    *dst = (s.clamp(-1.0, 1.0) * RNNOISE_SCALE).clamp(RNNOISE_MIN, RNNOISE_MAX);
                }

                let vad = self.states[c].process_frame(&mut self.out_frame_buf, &self.in_frame_buf);
                vad_sum += if vad.is_finite() { vad } else { 0.0 };

                for (i, &denoised) in self.out_frame_buf.iter().enumerate() {
                    let scaled = sanitize_sample(denoised) / RNNOISE_SCALE;
                    out_48k[block_base + i * ch + c] = scaled.clamp(-1.0, 1.0);
                }
            }

            self.last_vad_prob = (vad_sum / ch as f32).clamp(0.0, 1.0);
        }

        out_48k
    }
}

/// Replace `NaN`/`±Inf` with `0.0`.
#[inline]
pub fn sanitize_sample(x: f32) -> f32 {
    if x.is_finite() {
        x
    } else {
        0.0
    }
}

/// Smooth soft-clipper keeping `|x| <= 0.95` bit-exact linear while gently saturating
/// peaks above `0.95` asymptotically into `[-1.0, 1.0]`.
#[inline]
pub fn soft_clip_sample(x: f32) -> f32 {
    if !x.is_finite() {
        return 0.0;
    }
    let abs = x.abs();
    if abs <= SOFT_CLIP_KNEE {
        x
    } else {
        let headroom = 1.0 - SOFT_CLIP_KNEE;
        let excess = (abs - SOFT_CLIP_KNEE) / headroom;
        let compressed = SOFT_CLIP_KNEE + headroom * excess.tanh();
        compressed.copysign(x).clamp(-1.0, 1.0)
    }
}

/// Apply track mute, decibel gain (`AudioTrackSettings::linear_gain()`), and soft clipping
/// in place to an interleaved `f32` PCM slice.
pub fn apply_track_gain(samples: &mut [f32], settings: &AudioTrackSettings) {
    if settings.muted {
        samples.fill(0.0);
        return;
    }

    let gain = settings.linear_gain();
    if !gain.is_finite() || gain <= 0.0 {
        samples.fill(0.0);
        return;
    }

    if (gain - 1.0).abs() < 1e-6 {
        for s in samples.iter_mut() {
            *s = soft_clip_sample(*s);
        }
    } else {
        for s in samples.iter_mut() {
            *s = soft_clip_sample(sanitize_sample(*s) * gain);
        }
    }
}

/// Adapt interleaved `f32` PCM samples from `in_channels` to `out_channels` (1 or 2).
///
/// Supports:
/// - Identity copy (`in_channels == out_channels`)
/// - Mono -> Stereo duplication
/// - Stereo -> Mono average (`0.5 * (L + R)`)
/// - Multi-channel surround (3..=8 ch, e.g. 5.1/7.1 headsets) -> Stereo or Mono downmix
pub fn adapt_channels(input: &[f32], in_channels: u16, out_channels: u16) -> Result<Vec<f32>> {
    if in_channels == 0 || out_channels == 0 {
        return Err(ClipError::InvalidArgument(format!(
            "channel counts must be >= 1 (got {in_channels} -> {out_channels})"
        )));
    }
    let in_ch = usize::from(in_channels);
    let out_ch = usize::from(out_channels);
    let frames = input.len() / in_ch;

    if in_ch == out_ch {
        return Ok(input[..frames * in_ch]
            .iter()
            .map(|&s| sanitize_sample(s))
            .collect());
    }

    let mut out = Vec::with_capacity(frames * out_ch);
    match (in_ch, out_ch) {
        (1, 2) => {
            for &s in &input[..frames] {
                let v = sanitize_sample(s);
                out.push(v);
                out.push(v);
            }
        }
        (2, 1) => {
            for frame in input[..frames * 2].as_chunks::<2>().0 {
                let l = sanitize_sample(frame[0]);
                let r = sanitize_sample(frame[1]);
                out.push(0.5 * (l + r));
            }
        }
        (n, 2) if n > 2 => {
            // Standard WAVEFORMATEXTENSIBLE order: FL, FR, FC, LFE, BL/SL, BR/SR, ...
            const INV_SQRT2: f32 = std::f32::consts::FRAC_1_SQRT_2;
            for frame in input[..frames * n].chunks_exact(n) {
                let mut l = sanitize_sample(frame[0]);
                let mut r = sanitize_sample(frame[1]);
                if n >= 3 {
                    let center = sanitize_sample(frame[2]) * INV_SQRT2;
                    l += center;
                    r += center;
                }
                if n >= 6 {
                    // Skip LFE (index 3), fold rear/surround pair (4, 5).
                    l += sanitize_sample(frame[4]) * INV_SQRT2;
                    r += sanitize_sample(frame[5]) * INV_SQRT2;
                }
                if n >= 8 {
                    // Fold side surround pair (6, 7) on 7.1 devices.
                    l += sanitize_sample(frame[6]) * 0.5;
                    r += sanitize_sample(frame[7]) * 0.5;
                }
                out.push(soft_clip_sample(l));
                out.push(soft_clip_sample(r));
            }
        }
        (n, 1) if n > 2 => {
            let inv = 1.0 / (n as f32);
            for frame in input[..frames * n].chunks_exact(n) {
                let sum: f32 = frame.iter().map(|&s| sanitize_sample(s)).sum();
                out.push(soft_clip_sample(sum * inv));
            }
        }
        _ => {
            return Err(ClipError::InvalidArgument(format!(
                "unsupported channel adaptation {in_channels} -> {out_channels}"
            )));
        }
    }

    Ok(out)
}

/// Convert non-interleaved (planar) `f32` channel buffers (such as macOS ScreenCaptureKit's
/// `AudioBufferList` where buffer 0 holds Left and buffer 1 holds Right) into interleaved
/// `f32` PCM (`[L0, R0, L1, R1, ...]`), sanitizing any non-finite samples to `0.0`.
///
/// Appends `frames * planes.len()` samples to `out` and returns `frames` (the minimum length
/// across all provided channel planes).
pub fn interleave_planar_f32(planes: &[&[f32]], out: &mut Vec<f32>) -> usize {
    if planes.is_empty() {
        return 0;
    }
    let frames = planes.iter().map(|p| p.len()).min().unwrap_or(0);
    if frames == 0 {
        return 0;
    }

    let channels = planes.len();
    out.reserve(frames * channels);
    if channels == 2 {
        let left = planes[0];
        let right = planes[1];
        for i in 0..frames {
            out.push(sanitize_sample(left[i]));
            out.push(sanitize_sample(right[i]));
        }
    } else {
        for i in 0..frames {
            for plane in planes {
                out.push(sanitize_sample(plane[i]));
            }
        }
    }
    frames
}

/// Convert a single `f32` PCM sample (`[-1.0, 1.0]`) to signed 16-bit PCM (`i16`).
#[inline]
pub fn f32_to_i16_sample(sample: f32) -> i16 {
    let clamped = sanitize_sample(sample).clamp(-1.0, 1.0);
    if clamped >= 1.0 {
        i16::MAX
    } else if clamped <= -1.0 {
        i16::MIN
    } else {
        (clamped * 32_767.0).round() as i16
    }
}

/// Convert a single signed 16-bit PCM sample (`i16`) to normalized `f32` (`[-1.0, 1.0]`).
#[inline]
pub fn i16_to_f32_sample(sample: i16) -> f32 {
    if sample == i16::MIN {
        -1.0
    } else {
        f32::from(sample) / 32_768.0
    }
}

/// Convert an `f32` PCM slice to `i16` samples, appending to `out`.
pub fn f32_to_i16_pcm(samples: &[f32], out: &mut Vec<i16>) {
    out.reserve(samples.len());
    for &s in samples {
        out.push(f32_to_i16_sample(s));
    }
}

/// Convert an `f32` PCM slice to little-endian `i16` bytes, appending to `out`.
pub fn f32_to_i16_le_bytes(samples: &[f32], out: &mut Vec<u8>) {
    out.reserve(samples.len() * 2);
    for &s in samples {
        out.extend_from_slice(&f32_to_i16_sample(s).to_le_bytes());
    }
}

/// Decode little-endian `i16` PCM bytes into normalized `f32` samples (`[-1.0, 1.0]`).
pub fn i16_le_bytes_to_f32(bytes: &[u8], out: &mut Vec<f32>) {
    out.reserve(bytes.len() / 2);
    for chunk in bytes.as_chunks::<2>().0 {
        let s = i16::from_le_bytes(*chunk);
        out.push(i16_to_f32_sample(s));
    }
}

/// Decode little-endian `f32` PCM bytes into sanitized `f32` samples.
pub fn f32_le_bytes_to_f32(bytes: &[u8], out: &mut Vec<f32>) {
    out.reserve(bytes.len() / 4);
    for chunk in bytes.as_chunks::<4>().0 {
        let s = f32::from_le_bytes(*chunk);
        out.push(sanitize_sample(s));
    }
}

/// Decode signed 24-bit packed little-endian PCM bytes into normalized `f32` samples.
pub fn i24_le_bytes_to_f32(bytes: &[u8], out: &mut Vec<f32>) {
    out.reserve(bytes.len() / 3);
    for chunk in bytes.as_chunks::<3>().0 {
        let raw = ((i32::from(chunk[2]) << 24)
            | (i32::from(chunk[1]) << 16)
            | (i32::from(chunk[0]) << 8))
            >> 8;
        out.push((raw as f32 / 8_388_608.0).clamp(-1.0, 1.0));
    }
}

/// Decode signed 32-bit little-endian integer PCM bytes into normalized `f32` samples.
pub fn i32_le_bytes_to_f32(bytes: &[u8], out: &mut Vec<f32>) {
    out.reserve(bytes.len() / 4);
    for chunk in bytes.as_chunks::<4>().0 {
        let raw = i32::from_le_bytes(*chunk);
        out.push((raw as f64 / 2_147_483_648.0) as f32);
    }
}

/// Synthesize a standards-compliant ISO/IEC 14496-3 AAC-LC `AudioSpecificConfig`.
///
/// Produces the canonical 2-byte record for all standard MPEG-4 sampling frequencies:
/// - 48 kHz stereo -> `[0x11, 0x90]`
/// - 48 kHz mono   -> `[0x11, 0x88]`
/// - 44.1 kHz stereo -> `[0x12, 0x10]`
/// - 44.1 kHz mono   -> `[0x12, 0x08]`
///
/// For non-standard sampling rates, encodes the 5-byte explicit-frequency ASC form.
pub fn aac_lc_audio_specific_config(sample_rate: u32, channels: u16) -> Result<Bytes> {
    let channel_cfg: u8 = match channels {
        1..=6 => channels as u8,
        8 => 7,
        _ => {
            return Err(ClipError::InvalidArgument(format!(
                "unsupported AAC channel count {channels} (expected 1..=6 or 8)"
            )));
        }
    };

    const OBJECT_TYPE_AAC_LC: u8 = 2;

    if let Some(freq_idx) = aac_sampling_frequency_index(sample_rate) {
        let b0 = (OBJECT_TYPE_AAC_LC << 3) | ((freq_idx >> 1) & 0x07);
        let b1 = ((freq_idx & 0x01) << 7) | ((channel_cfg & 0x0F) << 3);
        Ok(Bytes::copy_from_slice(&[b0, b1]))
    } else {
        if sample_rate == 0 || sample_rate > 0x00FF_FFFF {
            return Err(ClipError::InvalidArgument(format!(
                "invalid AAC sample rate {sample_rate}"
            )));
        }
        let mut bits: u64 = 0;
        bits |= u64::from(OBJECT_TYPE_AAC_LC) << 35;
        bits |= 0x0Fu64 << 31;
        bits |= u64::from(sample_rate) << 7;
        bits |= u64::from(channel_cfg) << 3;
        Ok(Bytes::copy_from_slice(&bits.to_be_bytes()[3..8]))
    }
}

fn aac_sampling_frequency_index(sample_rate: u32) -> Option<u8> {
    match sample_rate {
        96_000 => Some(0),
        88_200 => Some(1),
        64_000 => Some(2),
        48_000 => Some(3),
        44_100 => Some(4),
        32_000 => Some(5),
        24_000 => Some(6),
        22_050 => Some(7),
        16_000 => Some(8),
        12_000 => Some(9),
        11_025 => Some(10),
        8_000 => Some(11),
        7_350 => Some(12),
        _ => None,
    }
}

/// Extract the ISO 14496-3 `AudioSpecificConfig` bytes from a Windows Media Foundation
/// `MF_MT_USER_DATA` blob (which begins with a 12-byte `HEAACWAVEINFO` header followed by
/// the raw `AudioSpecificConfig` bytes).
///
/// Falls back to [`aac_lc_audio_specific_config`] if `user_data` is empty or too short.
pub fn extract_asc_from_mf_user_data(
    user_data: &[u8],
    sample_rate: u32,
    channels: u16,
) -> Result<Bytes> {
    const HEAACWAVEINFO_HEADER_LEN: usize = 12;
    if user_data.len() >= HEAACWAVEINFO_HEADER_LEN + 2 {
        let trailing = &user_data[HEAACWAVEINFO_HEADER_LEN..];
        if !trailing.is_empty() && (trailing[0] >> 3) != 0 {
            return Ok(Bytes::copy_from_slice(trailing));
        }
    }
    aac_lc_audio_specific_config(sample_rate, channels)
}

/// Strip a 7-byte (or 9-byte CRC-protected) ADTS header from a single AAC frame if present.
///
/// Validates the 12-bit syncword (`0xFFF`), layer bits (`00`), and exact 13-bit
/// `aac_frame_length == data.len()` so raw AAC access units are never misidentified.
pub fn strip_adts_header(data: &[u8]) -> &[u8] {
    if data.len() < 7 {
        return data;
    }
    if data[0] != 0xFF || (data[1] & 0xF6) != 0xF0 {
        return data;
    }
    let protection_absent = (data[1] & 0x01) != 0;
    let header_len = if protection_absent { 7 } else { 9 };
    if data.len() <= header_len {
        return data;
    }
    let frame_len = ((usize::from(data[3] & 0x03)) << 11)
        | (usize::from(data[4]) << 3)
        | (usize::from(data[5] & 0xE0) >> 5);
    if frame_len == data.len() {
        &data[header_len..]
    } else {
        data
    }
}

/// Incremental ADTS bitstream framer that splits an arbitrary byte stream (e.g. `ffmpeg`
/// stdout in `-f adts` mode) into raw ADTS-stripped AAC-LC access units.
#[derive(Debug, Default)]
pub struct AdtsFrameParser {
    buf: Vec<u8>,
}

impl AdtsFrameParser {
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(8192),
        }
    }

    /// Append incoming ADTS bytes and extract every complete raw AAC access unit.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<Bytes> {
        self.buf.extend_from_slice(chunk);
        let mut frames = Vec::new();

        let mut offset = 0usize;
        while offset + 7 <= self.buf.len() {
            // Resynchronize to ADTS 12-bit syncword `0xFFF`, layer `00`, and valid sampling
            // frequency index (`0..=12`, never the reserved `0x0F` escape code).
            if self.buf[offset] != 0xFF
                || (self.buf[offset + 1] & 0xF6) != 0xF0
                || ((self.buf[offset + 2] >> 2) & 0x0F) == 0x0F
            {
                offset += 1;
                continue;
            }

            let protection_absent = (self.buf[offset + 1] & 0x01) != 0;
            let header_len = if protection_absent { 7 } else { 9 };
            let frame_len = ((usize::from(self.buf[offset + 3] & 0x03)) << 11)
                | (usize::from(self.buf[offset + 4]) << 3)
                | (usize::from(self.buf[offset + 5] & 0xE0) >> 5);

            if frame_len <= header_len {
                // Corrupt syncword candidate; advance one byte and keep searching.
                offset += 1;
                continue;
            }

            if offset + frame_len > self.buf.len() {
                // Need more bytes from the stream before this frame is complete.
                break;
            }

            let payload = &self.buf[offset + header_len..offset + frame_len];
            if !payload.is_empty() {
                frames.push(Bytes::copy_from_slice(payload));
            }
            offset += frame_len;
        }

        if offset > 0 {
            self.buf.drain(..offset);
        }

        frames
    }
}
