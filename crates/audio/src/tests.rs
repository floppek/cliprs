use std::collections::HashMap;
use std::f32::consts::TAU;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use cliprs_common::{
    AudioCaptureBackend, AudioCodec, AudioConfig, AudioEncoder, AudioPcmFrame, AudioTrackKind,
    AudioTrackSettings, EncodedAudioPacket,
};
use parking_lot::Mutex;

use crate::{
    aac_lc_audio_specific_config, adapt_channels, apply_track_gain, create_audio_encoder,
    create_initialized_audio_encoder, create_platform_capture_backend, enumerate_audio_devices,
    extract_asc_from_mf_user_data, f32_le_bytes_to_f32, f32_to_i16_le_bytes, f32_to_i16_pcm,
    f32_to_i16_sample, find_ffmpeg, i16_le_bytes_to_f32, i16_to_f32_sample, i24_le_bytes_to_f32,
    i32_le_bytes_to_f32, interleave_planar_f32, samples_to_us, soft_clip_sample, strip_adts_header,
    AdtsFrameParser, AudioClock, AudioEngineOptions, FfmpegAacEncoder, LinearResampler,
    MultiTrackAudioEngine, PcmAudioEncoder, RnnoiseProcessor, SharedMediaClock,
    SilenceAudioCaptureBackend, SyntheticAudioCaptureBackend, AAC_FRAME_SAMPLES,
    RNNOISE_FRAME_SIZE, RNNOISE_SAMPLE_RATE,
};

fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    (sum_sq / samples.len() as f64).sqrt() as f32
}

/// Deterministic LCG pseudo-random zero-mean white noise generator in `[-amplitude, amplitude]`.
fn generate_white_noise(sample_count: usize, amplitude: f32, seed: u64) -> Vec<f32> {
    let mut state = seed;
    let mut out = Vec::with_capacity(sample_count);
    for _ in 0..sample_count {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let unit = ((state >> 33) as f32) / ((1u32 << 31) as f32); // [0.0, 1.0)
        out.push((unit * 2.0 - 1.0) * amplitude);
    }
    out
}

fn generate_sine(
    frames: usize,
    sample_rate: u32,
    freq_hz: f32,
    channels: u16,
    amp: f32,
) -> Vec<f32> {
    let ch = usize::from(channels);
    let mut out = Vec::with_capacity(frames * ch);
    for i in 0..frames {
        let s = ((i as f32) * TAU * freq_hz / (sample_rate as f32)).sin() * amp;
        for _ in 0..ch {
            out.push(s);
        }
    }
    out
}

// =========================================================================
// SharedMediaClock tests
// =========================================================================

#[test]
fn shared_media_clock_is_monotonic_and_clone_shares_origin() {
    let clock: AudioClock = SharedMediaClock::now();
    let cloned = clock.clone();
    assert_eq!(clock.origin(), cloned.origin());

    let t0 = clock.now_us();
    thread::sleep(Duration::from_millis(5));
    let t1 = cloned.now_us();
    assert!(
        t1 >= t0 + 3_000,
        "expected >= 3ms elapsed, got {} -> {}",
        t0,
        t1
    );

    // Negative offset when querying an Instant earlier than the clock's origin.
    let earlier = Instant::now();
    thread::sleep(Duration::from_millis(2));
    let later_clock = SharedMediaClock::now();
    assert!(later_clock.elapsed_us_at(earlier) < 0);

    // TrackPtsTracker advances smoothly by sample count and stays strictly monotonic after pauses.
    let mut tracker = crate::clock::TrackPtsTracker::new(clock, 48_000);
    let p0 = tracker.next_pts_us(480);
    let p1 = tracker.next_pts_us(480);
    assert_eq!(p1 - p0, 10_000);
    // Allow for the two queued 10 ms chunks and the incoming chunk as well as drift.
    thread::sleep(Duration::from_millis(100));
    let p2 = tracker.next_pts_us(480);
    assert!(
        p2 > p1 + 30_000,
        "expected tracker to re-anchor after >50ms pause: p1={p1}, p2={p2}"
    );
}

// =========================================================================
// RnnoiseProcessor tests
// =========================================================================

#[test]
fn rnnoise_handles_arbitrary_chunk_sizes_without_dropping_samples() {
    for &chunk_frames in &[128usize, 441, 480, 960, 1024] {
        for &channels in &[1u16, 2u16] {
            let mut proc = RnnoiseProcessor::new(RNNOISE_SAMPLE_RATE, channels)
                .expect("create RnnoiseProcessor");
            let total_in_frames = 4_800usize; // 100 ms @ 48 kHz = 10 RNNoise frames
            let input = generate_sine(total_in_frames, RNNOISE_SAMPLE_RATE, 300.0, channels, 0.35);

            let ch = usize::from(channels);
            let mut output = Vec::new();
            for chunk in input.chunks(chunk_frames * ch) {
                let processed = proc.process(chunk);
                assert!(
                    processed.iter().all(|s| s.is_finite() && (-1.0..=1.0).contains(s)),
                    "non-finite or out-of-range sample for chunk_frames={chunk_frames}, ch={channels}"
                );
                output.extend_from_slice(&processed);
            }

            let pending = proc.pending_frames();
            let produced_frames = output.len() / ch;
            assert_eq!(
                produced_frames + pending,
                total_in_frames,
                "FIFO conservation violated for chunk_frames={chunk_frames}, ch={channels}"
            );

            let tail = proc.flush();
            assert_eq!(proc.pending_frames(), 0);
            assert_eq!(
                produced_frames + tail.len() / ch,
                total_in_frames,
                "flush must drain exact leftover sample count"
            );
        }
    }
}

#[test]
fn rnnoise_stereo_channels_are_independent() {
    let mut proc = RnnoiseProcessor::new(RNNOISE_SAMPLE_RATE, 2).expect("stereo RnnoiseProcessor");
    let frames = RNNOISE_FRAME_SIZE * 20; // 200 ms
    let mut input = Vec::with_capacity(frames * 2);
    for i in 0..frames {
        let speech_like = ((i as f32) * TAU * 220.0 / 48_000.0).sin() * 0.4
            + ((i as f32) * TAU * 440.0 / 48_000.0).sin() * 0.2;
        input.push(speech_like); // Left channel active
        input.push(0.0); // Right channel pure silence
    }

    let output = proc.process(&input);
    assert_eq!(output.len(), frames * 2);
    assert!(output.iter().all(|s| s.is_finite()));

    let right_rms = rms(&output
        .iter()
        .skip(1)
        .step_by(2)
        .copied()
        .collect::<Vec<_>>());
    assert!(
        right_rms < 1e-4,
        "silent right channel must remain silent (no L->R crosstalk), got RMS {right_rms}"
    );
}

#[test]
fn rnnoise_resamples_44100_to_48000_with_finite_output() {
    let mut proc = RnnoiseProcessor::new(44_100, 2).expect("44.1k -> 48k RnnoiseProcessor");
    assert_eq!(proc.input_sample_rate(), 44_100);
    assert_eq!(proc.output_sample_rate(), 48_000);

    // 1 second of stereo 44.1 kHz audio fed in arbitrary 441-sample (10 ms) chunks.
    let input = generate_sine(44_100, 44_100, 440.0, 2, 0.3);
    let mut out = Vec::new();
    for chunk in input.chunks(441 * 2) {
        out.extend_from_slice(&proc.process(chunk));
    }
    out.extend_from_slice(&proc.flush());

    assert!(out
        .iter()
        .all(|s| s.is_finite() && (-1.0..=1.0).contains(s)));
    let out_frames = out.len() / 2;
    assert!(
        (47_500..=48_500).contains(&out_frames),
        "expected ~48000 resampled frames from 1s of 44.1kHz input, got {out_frames}"
    );
}

#[test]
fn rnnoise_attenuates_stationary_broadband_noise() {
    let mut proc = RnnoiseProcessor::new(RNNOISE_SAMPLE_RATE, 1).expect("mono RnnoiseProcessor");
    // 1.5 seconds of realistic stationary microphone background noise (low-pass pink/fan hiss)
    // at 48 kHz fed in irregular WASAPI-like chunks (320 samples).
    let raw_white =
        generate_white_noise(RNNOISE_SAMPLE_RATE as usize * 3 / 2, 0.08, 0x00C0_FFEE_1234);
    let mut noise = Vec::with_capacity(raw_white.len());
    let mut lp = 0.0_f32;
    for s in raw_white {
        // 1-pole low-pass approximating PC fan / room HVAC ambient mic noise.
        lp = 0.85 * lp + 0.15 * s;
        noise.push(lp * 2.5);
    }

    let mut denoised = Vec::with_capacity(noise.len());
    for chunk in noise.chunks(320) {
        denoised.extend_from_slice(&proc.process(chunk));
    }

    assert!(denoised
        .iter()
        .all(|s| s.is_finite() && (-1.0..=1.0).contains(s)));

    // Measure steady-state RMS after the first 250 ms adaptation period.
    let skip = (RNNOISE_SAMPLE_RATE as usize) / 4;
    let in_rms = rms(&noise[skip..denoised.len()]);
    let out_rms = rms(&denoised[skip..]);

    assert!(
        out_rms < in_rms * 0.25,
        "expected RNNoise to strongly attenuate stationary background noise (in_rms={in_rms:.4}, out_rms={out_rms:.4}, vad={:.3})",
        proc.last_vad_probability()
    );
}

#[test]
fn rnnoise_sanitizes_non_finite_and_out_of_range_inputs() {
    let mut proc = RnnoiseProcessor::new(RNNOISE_SAMPLE_RATE, 1).expect("mono RnnoiseProcessor");
    let mut dirty = vec![0.1_f32; RNNOISE_FRAME_SIZE * 2];
    dirty[10] = f32::NAN;
    dirty[25] = f32::INFINITY;
    dirty[50] = f32::NEG_INFINITY;
    dirty[100] = 50.0;
    dirty[101] = -50.0;

    let out = proc.process(&dirty);
    assert_eq!(out.len(), RNNOISE_FRAME_SIZE * 2);
    assert!(out
        .iter()
        .all(|s| s.is_finite() && (-1.0..=1.0).contains(s)));
}

#[test]
fn rnnoise_process_frame_in_place_updates_rate_and_pts() {
    let mut proc = RnnoiseProcessor::new(44_100, 2).expect("44.1k stereo RNNoise");
    let mut frame = AudioPcmFrame {
        track_id: 2,
        kind: AudioTrackKind::Microphone,
        pts_us: 100_000,
        sample_rate: 44_100,
        channels: 2,
        samples: generate_sine(1_000, 44_100, 300.0, 2, 0.25),
    };

    proc.process_frame_in_place(&mut frame)
        .expect("process_frame_in_place");
    assert_eq!(frame.sample_rate, 48_000);
    assert!(!frame.samples.is_empty());
    assert!(frame.samples.iter().all(|s| s.is_finite()));
    assert_eq!(frame.pts_us, 100_000);

    // Mismatched channel count returns Err cleanly.
    let mut bad_frame = frame.clone();
    bad_frame.channels = 1;
    assert!(proc.process_frame_in_place(&mut bad_frame).is_err());
}

// =========================================================================
// DSP: Gain, Mute, Soft-Clip, Resampler, Channel Adapt, PCM, ASC, ADTS
// =========================================================================

#[test]
fn gain_mute_and_soft_clipping_behave_accurately() {
    // Unity gain preserves normal-level samples bit-accurately.
    let mut unity = vec![-0.5, 0.0, 0.5, 0.9];
    let unity_settings = AudioTrackSettings::default();
    apply_track_gain(&mut unity, &unity_settings);
    assert!((unity[0] + 0.5).abs() < 1e-6);
    assert!((unity[2] - 0.5).abs() < 1e-6);
    assert!((unity[3] - 0.9).abs() < 1e-6);

    // -6 dB attenuation (~0.5012x).
    let mut quiet = vec![0.5, -0.5];
    let quiet_settings = AudioTrackSettings {
        gain_db: -6.0,
        ..AudioTrackSettings::default()
    };
    apply_track_gain(&mut quiet, &quiet_settings);
    assert!((quiet[0] - 0.25059).abs() < 1e-3);
    assert!((quiet[1] + 0.25059).abs() < 1e-3);

    // +18 dB boost soft-clips smoothly within [-1.0, 1.0] without wrapping or NaN.
    let mut loud = vec![0.8, -0.8, f32::NAN, f32::INFINITY];
    let loud_settings = AudioTrackSettings {
        gain_db: 18.0,
        ..AudioTrackSettings::default()
    };
    apply_track_gain(&mut loud, &loud_settings);
    assert!(loud[0] > 0.95 && loud[0] <= 1.0);
    assert!(loud[1] < -0.95 && loud[1] >= -1.0);
    assert_eq!(loud[2], 0.0);
    assert_eq!(loud[3], 0.0);

    // Muted track zeroes immediately.
    let mut muted = vec![0.4, -0.6, 0.9];
    let muted_settings = AudioTrackSettings {
        muted: true,
        gain_db: 12.0,
        ..AudioTrackSettings::default()
    };
    apply_track_gain(&mut muted, &muted_settings);
    assert_eq!(muted, vec![0.0, 0.0, 0.0]);

    // Soft-clipping monotonic and bounded.
    assert_eq!(soft_clip_sample(0.5), 0.5);
    assert!(soft_clip_sample(5.0) <= 1.0 && soft_clip_sample(5.0) > 0.99);
    assert!(soft_clip_sample(-5.0) >= -1.0 && soft_clip_sample(-5.0) < -0.99);
}

#[test]
fn channel_adaptation_handles_mono_stereo_and_surround() {
    let mono = vec![0.25, -0.5, 0.75];
    let stereo = adapt_channels(&mono, 1, 2).expect("1->2");
    assert_eq!(stereo, vec![0.25, 0.25, -0.5, -0.5, 0.75, 0.75]);

    let back_to_mono = adapt_channels(&[0.2, 0.6, -0.4, 0.4], 2, 1).expect("2->1");
    assert!((back_to_mono[0] - 0.4).abs() < 1e-6);
    assert!(back_to_mono[1].abs() < 1e-6);

    // 5.1 (FL, FR, FC, LFE, SL, SR) -> stereo downmix.
    let surround_51 = vec![0.4, 0.2, 0.2, 0.9, 0.1, 0.1];
    let downmix = adapt_channels(&surround_51, 6, 2).expect("6->2");
    assert_eq!(downmix.len(), 2);
    assert!(downmix
        .iter()
        .all(|s| s.is_finite() && (-1.0..=1.0).contains(s)));
    assert!(downmix[0] > downmix[1]);

    // Invalid channel count rejected.
    assert!(adapt_channels(&mono, 0, 2).is_err());
    assert!(adapt_channels(&mono, 1, 0).is_err());
}

#[test]
fn pcm_conversions_roundtrip_and_clamp_safely() {
    assert_eq!(f32_to_i16_sample(0.0), 0);
    assert_eq!(f32_to_i16_sample(1.0), i16::MAX);
    assert_eq!(f32_to_i16_sample(2.5), i16::MAX);
    assert_eq!(f32_to_i16_sample(-1.0), i16::MIN);
    assert_eq!(f32_to_i16_sample(-2.5), i16::MIN);
    assert_eq!(f32_to_i16_sample(f32::NAN), 0);
    assert_eq!(i16_to_f32_sample(i16::MIN), -1.0);
    assert_eq!(i16_to_f32_sample(0), 0.0);

    let original = vec![-1.0, -0.5, 0.0, 0.25, 0.5, 1.0];
    let mut pcm16 = Vec::new();
    f32_to_i16_pcm(&original, &mut pcm16);
    assert_eq!(pcm16.len(), original.len());

    let mut bytes = Vec::new();
    f32_to_i16_le_bytes(&original, &mut bytes);
    assert_eq!(bytes.len(), original.len() * 2);

    let mut decoded = Vec::new();
    i16_le_bytes_to_f32(&bytes, &mut decoded);
    assert_eq!(decoded.len(), original.len());
    for (&a, &b) in original.iter().zip(decoded.iter()) {
        assert!((a - b).abs() < 1e-3, "expected ~{a}, got {b}");
    }

    // Float32 LE decoding sanitizes NaN.
    let mut f32_bytes = Vec::new();
    f32_bytes.extend_from_slice(&0.5_f32.to_le_bytes());
    f32_bytes.extend_from_slice(&f32::NAN.to_le_bytes());
    let mut f32_out = Vec::new();
    f32_le_bytes_to_f32(&f32_bytes, &mut f32_out);
    assert_eq!(f32_out, vec![0.5, 0.0]);

    // 24-bit & 32-bit signed integer PCM decoding.
    let mut i24_out = Vec::new();
    // +0.5 in 24-bit signed = 0x400000 -> LE [0x00, 0x00, 0x40]
    i24_le_bytes_to_f32(&[0x00, 0x00, 0x40, 0x00, 0x00, 0x80], &mut i24_out);
    assert!((i24_out[0] - 0.5).abs() < 1e-5);
    assert!((i24_out[1] + 1.0).abs() < 1e-5);

    let mut i32_out = Vec::new();
    let mut i32_bytes = Vec::new();
    i32_bytes.extend_from_slice(&0i32.to_le_bytes());
    i32_bytes.extend_from_slice(&i32::MIN.to_le_bytes());
    i32_le_bytes_to_f32(&i32_bytes, &mut i32_out);
    assert_eq!(i32_out[0], 0.0);
    assert!((i32_out[1] + 1.0).abs() < 1e-6);
}

#[test]
fn aac_specific_config_and_mf_user_data_extraction() {
    assert_eq!(
        aac_lc_audio_specific_config(48_000, 2).unwrap().as_ref(),
        &[0x11, 0x90]
    );
    assert_eq!(
        aac_lc_audio_specific_config(48_000, 1).unwrap().as_ref(),
        &[0x11, 0x88]
    );
    assert_eq!(
        aac_lc_audio_specific_config(44_100, 2).unwrap().as_ref(),
        &[0x12, 0x10]
    );
    assert_eq!(
        aac_lc_audio_specific_config(44_100, 1).unwrap().as_ref(),
        &[0x12, 0x08]
    );

    // Custom non-table sample rate produces 5-byte explicit ASC.
    let custom = aac_lc_audio_specific_config(40_000, 2).unwrap();
    assert_eq!(custom.len(), 5);
    assert!(aac_lc_audio_specific_config(48_000, 0).is_err());

    // Windows MF `MF_MT_USER_DATA` (`HEAACWAVEINFO` 12-byte header + trailing ASC).
    let mut mf_blob = vec![0u8; 12];
    mf_blob.extend_from_slice(&[0x11, 0x90]);
    assert_eq!(
        extract_asc_from_mf_user_data(&mf_blob, 48_000, 2)
            .unwrap()
            .as_ref(),
        &[0x11, 0x90]
    );
    // Short/empty blob falls back cleanly to synthesized ASC.
    assert_eq!(
        extract_asc_from_mf_user_data(&[0u8; 4], 44_100, 2)
            .unwrap()
            .as_ref(),
        &[0x12, 0x10]
    );
}

#[test]
fn adts_strip_and_streaming_parser_extract_raw_aac_frames() {
    fn make_adts_frame(payload: &[u8], with_crc: bool) -> Vec<u8> {
        let header_len = if with_crc { 9 } else { 7 };
        let frame_len = header_len + payload.len();
        let mut frame = vec![0u8; header_len];
        frame[0] = 0xFF;
        frame[1] = if with_crc { 0xF0 } else { 0xF1 };
        frame[2] = 0x4C; // AAC-LC, 48 kHz
        frame[3] = 0x80 | (((frame_len >> 11) & 0x03) as u8);
        frame[4] = ((frame_len >> 3) & 0xFF) as u8;
        frame[5] = (((frame_len & 0x07) << 5) as u8) | 0x1F;
        frame[6] = 0xFC;
        frame.extend_from_slice(payload);
        frame
    }

    let raw1 = b"\x21\x10\x04\x60\x8c\x1c";
    let raw2 = b"\x21\x20\x05\x70\x9d\x2d\x3e";
    let adts1 = make_adts_frame(raw1, false);
    let adts2 = make_adts_frame(raw2, true);

    assert_eq!(strip_adts_header(&adts1), raw1);
    assert_eq!(strip_adts_header(&adts2), raw2);
    // Raw AAC without ADTS syncword is preserved untouched.
    assert_eq!(strip_adts_header(raw1), raw1);

    // Feed concatenated frames split across arbitrary tiny chunks.
    let mut stream = Vec::new();
    stream.extend_from_slice(&adts1);
    stream.extend_from_slice(&adts2);

    let mut parser = AdtsFrameParser::new();
    let mut extracted = Vec::new();
    for piece in stream.chunks(3) {
        extracted.extend(parser.push(piece));
    }
    assert_eq!(extracted.len(), 2);
    assert_eq!(extracted[0].as_ref(), raw1);
    assert_eq!(extracted[1].as_ref(), raw2);
}

#[test]
fn linear_resampler_preserves_continuity_across_chunks() {
    let mut rs = LinearResampler::new(44_100, 48_000, 2).expect("resampler");
    let input = generate_sine(44_100, 44_100, 440.0, 2, 0.5);
    let mut out = Vec::new();
    for chunk in input.chunks(256 * 2) {
        rs.process(chunk, &mut out);
    }
    let out_frames = out.len() / 2;
    assert!((47_900..=48_100).contains(&out_frames));
    assert!(out.iter().all(|s| s.is_finite()));
}

// =========================================================================
// End-to-End Synthetic Multi-Track Capture + AudioEncoder + Engine Tests
// =========================================================================

#[test]
fn synthetic_capture_and_audio_encoder_roundtrip() {
    let clock = SharedMediaClock::now();
    let mut capture =
        SyntheticAudioCaptureBackend::new(AudioTrackKind::Microphone, clock).with_paced(false);
    let settings = AudioTrackSettings {
        enabled: true,
        noise_suppression: true,
        gain_db: 0.0,
        muted: false,
        ..AudioTrackSettings::default()
    };

    capture
        .start(48_000, 2, &settings)
        .expect("start synthetic capture");
    assert!(capture.is_running());

    let mut encoder = create_audio_encoder(AudioCodec::Aac).expect("create audio encoder");
    encoder
        .init(capture.track_id(), capture.track_kind(), 48_000, 2, 192)
        .expect("init audio encoder");

    let mut packets = Vec::new();
    let mut received_frames = 0usize;
    while received_frames < 20 {
        if let Some(frame) = capture
            .next_frame(Duration::from_millis(200))
            .expect("next_frame")
        {
            assert_eq!(frame.track_id, 2);
            assert_eq!(frame.kind, AudioTrackKind::Microphone);
            assert_eq!(frame.sample_rate, 48_000);
            assert_eq!(frame.channels, 2);
            received_frames += 1;
            packets.extend(encoder.encode(&frame).expect("encode"));
        }
    }

    capture.stop().expect("stop capture");
    assert!(!capture.is_running());
    packets.extend(encoder.flush().expect("flush encoder"));

    assert!(
        !packets.is_empty(),
        "expected encoded packets from synthetic audio capture"
    );

    if find_ffmpeg().is_some() && !cfg!(windows) {
        assert_eq!(encoder.codec(), AudioCodec::Aac);
        assert_eq!(
            encoder.audio_specific_config().as_deref(),
            Some(&[0x11u8, 0x90][..])
        );
    }

    let mut prev_pts: Option<i64> = None;
    for pkt in &packets {
        assert_eq!(pkt.track_id, 2);
        assert_eq!(pkt.kind, AudioTrackKind::Microphone);
        assert_eq!(pkt.sample_rate, 48_000);
        assert_eq!(pkt.channels, 2);
        assert!(!pkt.data.is_empty());
        if pkt.codec == AudioCodec::Aac {
            assert_eq!(
                pkt.audio_specific_config.as_deref(),
                Some(&[0x11u8, 0x90][..])
            );
            // Must be raw ADTS-stripped AAC access unit.
            assert_eq!(strip_adts_header(&pkt.data), pkt.data.as_ref());
        }
        if let Some(prev) = prev_pts {
            assert!(
                pkt.pts_us > prev,
                "PTS must be strictly monotonic: {prev} -> {}",
                pkt.pts_us
            );
        }
        prev_pts = Some(pkt.pts_us);
    }
}

#[test]
fn pcm_audio_encoder_preserves_monotonic_pts_and_flushes_remainder() {
    let mut enc = PcmAudioEncoder::new();
    enc.init(1, AudioTrackKind::GameSystem, 48_000, 2, 192)
        .expect("init PCM encoder");

    let mut all = Vec::new();
    // Feed 5 chunks of 480 stereo frames (= 2400 frames -> 2 full 1024-sample packets + 352 remainder).
    for i in 0..5 {
        let frame = AudioPcmFrame {
            track_id: 1,
            kind: AudioTrackKind::GameSystem,
            pts_us: 10_000 + i * 10_000,
            sample_rate: 48_000,
            channels: 2,
            samples: generate_sine(480, 48_000, 220.0, 2, 0.2),
        };
        all.extend(enc.encode(&frame).expect("encode"));
    }
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].data.len(), AAC_FRAME_SAMPLES * 2 * 2);
    assert_eq!(all[0].pts_us, 10_000);
    assert_eq!(
        all[1].pts_us,
        10_000 + samples_to_us(AAC_FRAME_SAMPLES as u64, 48_000) as i64
    );

    let flushed = enc.flush().expect("flush");
    assert_eq!(flushed.len(), 1);
    assert_eq!(flushed[0].data.len(), 352 * 2 * 2);
    assert!(flushed[0].pts_us > all[1].pts_us);
}

#[test]
fn multi_track_audio_engine_syncs_three_tracks_on_shared_clock() {
    let clock = SharedMediaClock::now();
    let mut cfg = AudioConfig::default();
    cfg.game_system.enabled = true;
    cfg.microphone.enabled = true;
    cfg.microphone.noise_suppression = true;
    cfg.voice_chat.enabled = true;

    let mut opts = AudioEngineOptions::new(cfg, clock.clone());
    opts.force_synthetic = true;

    let collected: Arc<Mutex<Vec<EncodedAudioPacket>>> = Arc::new(Mutex::new(Vec::new()));
    let collector = Arc::clone(&collected);

    let mut engine = MultiTrackAudioEngine::start_with_options(
        opts,
        Some(Arc::new(move |pkt| {
            collector.lock().push(pkt);
        })),
    )
    .expect("start 3-track MultiTrackAudioEngine");

    assert!(engine.is_running());
    assert_eq!(
        engine.active_tracks(),
        vec![
            AudioTrackKind::GameSystem,
            AudioTrackKind::Microphone,
            AudioTrackKind::VoiceChat,
        ]
    );

    // Exercise live runtime controls (mic mute & gain) while streaming.
    thread::sleep(Duration::from_millis(120));
    engine.set_track_muted(AudioTrackKind::Microphone, true);
    assert!(
        engine
            .track_settings(AudioTrackKind::Microphone)
            .unwrap()
            .muted
    );
    engine.set_track_gain_db(AudioTrackKind::VoiceChat, -3.0);
    thread::sleep(Duration::from_millis(120));
    engine.set_track_muted(AudioTrackKind::Microphone, false);
    thread::sleep(Duration::from_millis(120));

    engine.stop().expect("stop MultiTrackAudioEngine");
    assert!(!engine.is_running());

    let packets = collected.lock();
    assert!(
        !packets.is_empty(),
        "expected encoded audio packets across 3 simultaneous tracks"
    );

    let mut by_track: HashMap<u8, Vec<&EncodedAudioPacket>> = HashMap::new();
    for pkt in packets.iter() {
        by_track.entry(pkt.track_id).or_default().push(pkt);
    }

    // Verify all 3 distinct track IDs (1 = GameSystem, 2 = Microphone, 3 = VoiceChat).
    for (expected_id, expected_kind) in [
        (1u8, AudioTrackKind::GameSystem),
        (2u8, AudioTrackKind::Microphone),
        (3u8, AudioTrackKind::VoiceChat),
    ] {
        let track_pkts = by_track.get(&expected_id).unwrap_or_else(|| {
            panic!("missing packets for track_id={expected_id} ({expected_kind})")
        });
        assert!(
            track_pkts.len() >= 3,
            "expected >= 3 packets for track {expected_id}, got {}",
            track_pkts.len()
        );

        let mut prev_pts: Option<i64> = None;
        for pkt in track_pkts {
            assert_eq!(pkt.kind, expected_kind);
            assert_eq!(pkt.sample_rate, 48_000);
            assert_eq!(pkt.channels, 2);
            assert!(!pkt.data.is_empty());
            if pkt.codec == AudioCodec::Aac {
                assert_eq!(
                    pkt.audio_specific_config.as_deref(),
                    Some(&[0x11u8, 0x90][..])
                );
            }
            if let Some(prev) = prev_pts {
                assert!(
                    pkt.pts_us > prev,
                    "track {expected_id} PTS not strictly monotonic: {prev} -> {}",
                    pkt.pts_us
                );
            }
            prev_pts = Some(pkt.pts_us);
        }
    }

    // Verify tight cross-track synchronization on the shared monotonic clock:
    // the first packet PTS across all 3 tracks should be within 100 ms of one another.
    let first_pts: Vec<i64> = [1u8, 2, 3]
        .iter()
        .map(|id| by_track[id][0].pts_us)
        .collect();
    let min_pts = *first_pts.iter().min().unwrap();
    let max_pts = *first_pts.iter().max().unwrap();
    assert!(
        max_pts - min_pts < 100_000,
        "tracks drifted apart at startup: first_pts={first_pts:?}"
    );
    assert!(min_pts >= 0);

    let stats = engine.stats();
    assert_eq!(stats.packets_emitted_total as usize, packets.len());
    assert_eq!(stats.packets_by_track.len(), 3);
}

#[test]
fn multi_track_engine_channel_mode_and_device_enumeration_work() {
    let devices = enumerate_audio_devices().expect("enumerate_audio_devices");
    if !devices.render_devices.is_empty() {
        assert!(devices.default_render().is_some());
    }
    if !devices.capture_devices.is_empty() {
        assert!(devices.default_capture().is_some());
    }

    let clock = SharedMediaClock::now();
    let mut cfg = AudioConfig {
        codec: AudioCodec::Pcm,
        ..AudioConfig::default()
    };
    cfg.voice_chat.enabled = true;

    let mut opts = AudioEngineOptions::new(cfg, clock);
    opts.force_synthetic = true;

    let mut engine = MultiTrackAudioEngine::start_with_options(opts, None)
        .expect("start channel-mode MultiTrackAudioEngine");
    let rx = engine
        .receiver()
        .expect("receiver present when no callback provided")
        .clone();

    thread::sleep(Duration::from_millis(120));
    engine.stop().expect("stop");

    let mut seen_tracks = std::collections::HashSet::new();
    while let Ok(pkt) = rx.try_recv() {
        assert_eq!(pkt.codec, AudioCodec::Pcm);
        seen_tracks.insert(pkt.track_id);
    }
    assert_eq!(seen_tracks.len(), 3, "expected packets from tracks 1, 2, 3");

    // Verify initialized encoder factory handles valid and unsupported codecs cleanly.
    let enc = create_initialized_audio_encoder(
        AudioCodec::Pcm,
        1,
        AudioTrackKind::GameSystem,
        48_000,
        2,
        192,
    )
    .expect("init PCM via factory");
    assert_eq!(enc.codec(), AudioCodec::Pcm);
    let opus_enc = create_audio_encoder(AudioCodec::Opus).expect("create Opus encoder via factory");
    assert_eq!(opus_enc.codec(), AudioCodec::Opus);
    assert_eq!(opus_enc.name(), "ffmpeg-opus");
}

// =========================================================================
// Planar Float32 (ScreenCaptureKit), Silence Backend, & Platform Selection
// =========================================================================

#[test]
fn planar_f32_to_interleaved_conversion_matches_sck_layout_and_sanitizes() {
    let left = [0.1_f32, -0.25, f32::NAN, 0.75, 0.9];
    let right = [-0.5_f32, 0.5, 0.25, f32::INFINITY];

    let mut out = Vec::new();
    let frames = interleave_planar_f32(&[&left[..], &right[..]], &mut out);
    assert_eq!(frames, 4, "must clamp to shortest plane");
    assert_eq!(
        out,
        vec![0.1, -0.5, -0.25, 0.5, 0.0, 0.25, 0.75, 0.0],
        "planar L/R must interleave cleanly with NaN/Inf sanitized"
    );

    // 3-channel planar test.
    let c0 = [1.0_f32, -1.0];
    let c1 = [0.5_f32, -0.5];
    let c2 = [0.25_f32, f32::NEG_INFINITY];
    let mut tri = Vec::new();
    assert_eq!(interleave_planar_f32(&[&c0, &c1, &c2], &mut tri), 2);
    assert_eq!(tri, vec![1.0, 0.5, 0.25, -1.0, -0.5, 0.0]);

    // Empty plane slice produces 0 frames cleanly.
    let mut empty = Vec::new();
    assert_eq!(interleave_planar_f32(&[], &mut empty), 0);
    assert!(empty.is_empty());
}

#[cfg(target_os = "macos")]
#[test]
fn macos_sck_c_bridge_interleave_planar_f32_matches_exact_channels() {
    let frames = 480usize;
    let mut left = Vec::with_capacity(frames);
    let mut right = Vec::with_capacity(frames);
    for i in 0..frames {
        left.push(((i as f32) * TAU * 440.0 / 48_000.0).sin() * 0.5);
        right.push(((i as f32) * TAU * 880.0 / 48_000.0).cos() * 0.3);
    }
    left[17] = f32::NAN;
    right[42] = f32::INFINITY;

    let planes: [*const f32; 2] = [left.as_ptr(), right.as_ptr()];
    let mut out = vec![-99.0_f32; frames * 2];

    // SAFETY: `planes` holds 2 valid pointers of `frames` floats and `out` has `frames * 2` floats.
    unsafe {
        crate::macos::cliprs_sck_interleave_planar_f32(
            planes.as_ptr(),
            2,
            frames,
            out.as_mut_ptr(),
        );
    }

    for i in 0..frames {
        let expected_l = if i == 17 { 0.0 } else { left[i] };
        let expected_r = if i == 42 { 0.0 } else { right[i] };
        assert!(
            (out[i * 2] - expected_l).abs() < 1e-6,
            "left mismatch at frame {i}: got {}, expected {expected_l}",
            out[i * 2]
        );
        assert!(
            (out[i * 2 + 1] - expected_r).abs() < 1e-6,
            "right mismatch at frame {i}: got {}, expected {expected_r}",
            out[i * 2 + 1]
        );
    }
}

#[test]
fn silence_capture_backend_outputs_exact_zeros_and_monotonic_pts() {
    let clock = SharedMediaClock::now();
    let mut backend =
        SilenceAudioCaptureBackend::new(AudioTrackKind::GameSystem, clock).with_paced(false);
    let settings = AudioTrackSettings::default();
    backend
        .start(48_000, 2, &settings)
        .expect("start silence backend");
    assert!(backend.is_running());

    let mut prev_pts: Option<i64> = None;
    let mut received = 0usize;
    while received < 10 {
        if let Some(frame) = backend
            .next_frame(Duration::from_millis(200))
            .expect("next_frame")
        {
            assert_eq!(frame.track_id, 1);
            assert_eq!(frame.kind, AudioTrackKind::GameSystem);
            assert_eq!(frame.sample_rate, 48_000);
            assert_eq!(frame.channels, 2);
            assert_eq!(frame.samples.len(), 480 * 2);
            assert!(
                frame.samples.iter().all(|&s| s == 0.0),
                "SilenceAudioCaptureBackend must emit exact 0.0 samples (no synthetic tone)"
            );
            if let Some(prev) = prev_pts {
                let delta = frame.pts_us - prev;
                assert!(
                    delta > 0 && delta % 10_000 == 0,
                    "silence PTS must advance in exact 10 ms multiples: {prev} -> {} (delta={delta})",
                    frame.pts_us
                );
            }
            prev_pts = Some(frame.pts_us);
            received += 1;
        }
    }

    backend.stop().expect("stop silence backend");
    assert!(!backend.is_running());
}

#[test]
fn platform_backend_never_uses_synthetic_sine_unless_forced() {
    let cfg = AudioConfig::default();
    let clock = SharedMediaClock::now();

    for kind in [
        AudioTrackKind::GameSystem,
        AudioTrackKind::Microphone,
        AudioTrackKind::VoiceChat,
    ] {
        let real_backend = create_platform_capture_backend(kind, &cfg, None, clock.clone(), false);
        assert!(
            !real_backend.name().starts_with("synthetic-"),
            "real recording backend for {kind:?} must NEVER be synthetic, got '{}'",
            real_backend.name()
        );

        let forced_backend = create_platform_capture_backend(kind, &cfg, None, clock.clone(), true);
        assert!(
            forced_backend.name().starts_with("synthetic-"),
            "force_synthetic=true must select synthetic backend for {kind:?}, got '{}'",
            forced_backend.name()
        );
    }

    #[cfg(target_os = "macos")]
    {
        assert_eq!(
            create_platform_capture_backend(
                AudioTrackKind::GameSystem,
                &cfg,
                None,
                clock.clone(),
                false
            )
            .name(),
            "macos-sck-system-audio"
        );
        assert_eq!(
            create_platform_capture_backend(
                AudioTrackKind::Microphone,
                &cfg,
                None,
                clock.clone(),
                false
            )
            .name(),
            "macos-coreaudio-mic"
        );
        assert_eq!(
            create_platform_capture_backend(AudioTrackKind::VoiceChat, &cfg, None, clock, false)
                .name(),
            "silence-voice-chat"
        );
    }
}

#[test]
fn linear_resampler_has_no_boundary_clicks_across_arbitrary_rates() {
    for &(in_rate, out_rate) in &[(44_100u32, 48_000u32), (96_000, 48_000), (48_000, 44_100)] {
        let mut rs = LinearResampler::new(in_rate, out_rate, 2).expect("resampler");
        let input = generate_sine(in_rate as usize / 2, in_rate, 440.0, 2, 0.5);
        let mut out = Vec::new();
        for chunk in input.chunks(173 * 2) {
            rs.process(chunk, &mut out);
        }

        let frames = out.len() / 2;
        assert!(frames > 10_000);
        let max_theoretical_step = 0.5 * TAU * 440.0 / (out_rate as f32);
        let mut max_measured_step = 0.0_f32;
        for i in 1..frames {
            let dl = (out[i * 2] - out[(i - 1) * 2]).abs();
            let dr = (out[i * 2 + 1] - out[(i - 1) * 2 + 1]).abs();
            max_measured_step = max_measured_step.max(dl).max(dr);
        }
        assert!(
            max_measured_step <= max_theoretical_step * 1.15 + 1e-4,
            "resampler discontinuity for {in_rate}->{out_rate}: measured={max_measured_step:.5}, max={max_theoretical_step:.5}"
        );
    }
}

// =========================================================================
// FfmpegAacEncoder Clean Waveform Round-Trip & Gap Continuity Test
// =========================================================================

fn wrap_raw_aac_in_adts_48k_stereo(raw_aac: &[u8], out: &mut Vec<u8>) {
    let frame_len = 7 + raw_aac.len();
    let header = [
        0xFFu8,
        0xF1,                                      // MPEG-4, Layer 0, no CRC
        0x4C, // AAC-LC (profile=1), 48 kHz (freq_idx=3), private=0, ch_cfg high bit=0
        0x80 | (((frame_len >> 11) & 0x03) as u8), // ch_cfg=2 (stereo), length bits 12..11
        ((frame_len >> 3) & 0xFF) as u8,
        (((frame_len & 0x07) << 5) as u8) | 0x1F,
        0xFC,
    ];
    out.extend_from_slice(&header);
    out.extend_from_slice(raw_aac);
}

#[test]
fn ffmpeg_aac_encoder_clean_sine_roundtrip_has_high_snr_and_exact_pacing() {
    let Some(ffmpeg_path) = find_ffmpeg() else {
        return;
    };

    let sample_rate = 48_000u32;
    let channels = 2u16;
    let freq_hz = 440.0_f32;
    let amp = 0.5_f32;
    let total_frames = sample_rate as usize; // 1.0 second

    let mut enc = FfmpegAacEncoder::with_ffmpeg_path(ffmpeg_path.clone());
    enc.init(1, AudioTrackKind::GameSystem, sample_rate, channels, 192)
        .expect("init FfmpegAacEncoder");

    let sine = generate_sine(total_frames, sample_rate, freq_hz, channels, amp);
    let base_pts = 123_456_i64;
    let chunk_frames = 480usize; // 10 ms chunks
    let mut packets = Vec::new();
    let mut fed_frames = 0usize;

    for chunk in sine.chunks(chunk_frames * usize::from(channels)) {
        let frames_in_chunk = chunk.len() / usize::from(channels);
        let frame = AudioPcmFrame {
            track_id: 1,
            kind: AudioTrackKind::GameSystem,
            pts_us: base_pts + samples_to_us(fed_frames as u64, sample_rate) as i64,
            sample_rate,
            channels,
            samples: chunk.to_vec(),
        };
        packets.extend(enc.encode(&frame).expect("encode sine chunk"));
        fed_frames += frames_in_chunk;
    }
    packets.extend(enc.flush().expect("flush FfmpegAacEncoder"));

    assert!(
        packets.len() >= 46,
        "expected >= 46 AAC frames for 1s @ 48 kHz, got {}",
        packets.len()
    );
    assert_eq!(packets[0].pts_us, base_pts);

    // Verify exact contiguous 1024-sample PTS pacing with zero gaps or drift.
    let mut adts_stream = Vec::new();
    for (idx, pkt) in packets.iter().enumerate() {
        let expected_pts =
            base_pts + samples_to_us((idx as u64) * (AAC_FRAME_SAMPLES as u64), sample_rate) as i64;
        assert_eq!(pkt.pts_us, expected_pts, "PTS drift at packet {idx}");
        if idx + 1 < packets.len() {
            assert_eq!(
                pkt.pts_us + pkt.duration_us as i64,
                packets[idx + 1].pts_us,
                "packet {idx} duration must tile seamlessly into packet {}",
                idx + 1
            );
        }
        assert_eq!(strip_adts_header(&pkt.data), pkt.data.as_ref());
        wrap_raw_aac_in_adts_48k_stereo(&pkt.data, &mut adts_stream);
    }

    // Decode the ADTS stream back to raw f32le PCM via ffmpeg and inspect waveform quality.
    use std::io::Write;
    use std::process::{Command, Stdio};

    let mut dec = Command::new(&ffmpeg_path)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "aac",
            "-i",
            "pipe:0",
            "-f",
            "f32le",
            "-ar",
            "48000",
            "-ac",
            "2",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ffmpeg AAC decoder");

    dec.stdin
        .take()
        .expect("decoder stdin")
        .write_all(&adts_stream)
        .expect("write ADTS to decoder");
    let output = dec.wait_with_output().expect("wait on ffmpeg decoder");
    assert!(
        output.status.success(),
        "ffmpeg AAC decode failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let mut decoded_interleaved = Vec::new();
    f32_le_bytes_to_f32(&output.stdout, &mut decoded_interleaved);
    let decoded_left: Vec<f32> = decoded_interleaved.iter().step_by(2).copied().collect();
    assert!(
        decoded_left.len() >= total_frames,
        "decoded only {} frames from 1s AAC stream",
        decoded_left.len()
    );

    // Inspect the steady-state middle 0.5 s (well past 1024-sample AAC priming delay).
    let mid = &decoded_left[12_000..36_000];
    let theoretical_max_step = amp * TAU * freq_hz / (sample_rate as f32);
    let max_step = mid
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0_f32, f32::max);
    assert!(
        max_step < theoretical_max_step * 1.15,
        "AAC round-trip discontinuity/click detected: max_step={max_step:.5} vs theoretical {theoretical_max_step:.5}"
    );

    let measured_rms = rms(mid);
    let expected_rms = amp / std::f32::consts::SQRT_2;
    assert!(
        (measured_rms - expected_rms).abs() < 0.015,
        "AAC round-trip RMS mismatch: measured={measured_rms:.4}, expected={expected_rms:.4}"
    );

    // Compute exact phase-aligned SNR against a pure 440 Hz tone (least-squares sin/cos fit).
    let omega = f64::from(TAU) * f64::from(freq_hz) / f64::from(sample_rate);
    let mut sum_sin = 0.0_f64;
    let mut sum_cos = 0.0_f64;
    let n = mid.len() as f64;
    for (i, &s) in mid.iter().enumerate() {
        let theta = omega * (i as f64);
        sum_sin += f64::from(s) * theta.sin();
        sum_cos += f64::from(s) * theta.cos();
    }
    let a_sin = 2.0 * sum_sin / n;
    let a_cos = 2.0 * sum_cos / n;

    let mut sig_pow = 0.0_f64;
    let mut err_pow = 0.0_f64;
    for (i, &s) in mid.iter().enumerate() {
        let theta = omega * (i as f64);
        let fitted = a_sin * theta.sin() + a_cos * theta.cos();
        let err = f64::from(s) - fitted;
        sig_pow += fitted * fitted;
        err_pow += err * err;
    }
    let snr_db = 10.0 * (sig_pow / err_pow.max(1e-18)).log10();
    assert!(
        snr_db > 35.0,
        "expected clean AAC round-trip SNR > 35 dB, got {snr_db:.2} dB"
    );
}

#[test]
fn ffmpeg_aac_encoder_bridges_large_pts_gap_with_silence() {
    let Some(ffmpeg_path) = find_ffmpeg() else {
        return;
    };

    let mut enc = FfmpegAacEncoder::with_ffmpeg_path(ffmpeg_path);
    enc.init(1, AudioTrackKind::GameSystem, 48_000, 2, 128)
        .expect("init FfmpegAacEncoder");

    // Feed 50 ms at t=0, then simulate a 250 ms capture pause (next frame at t=300 ms).
    let first = AudioPcmFrame {
        track_id: 1,
        kind: AudioTrackKind::GameSystem,
        pts_us: 0,
        sample_rate: 48_000,
        channels: 2,
        samples: generate_sine(2_400, 48_000, 440.0, 2, 0.25),
    };
    let second = AudioPcmFrame {
        track_id: 1,
        kind: AudioTrackKind::GameSystem,
        pts_us: 300_000,
        sample_rate: 48_000,
        channels: 2,
        samples: generate_sine(2_400, 48_000, 440.0, 2, 0.25),
    };

    let mut packets = enc.encode(&first).expect("encode first");
    packets.extend(enc.encode(&second).expect("encode after gap"));
    packets.extend(enc.flush().expect("flush"));

    // Total timeline spans 350 ms (~16.4 AAC frames @ 21.333 ms/frame).
    let last = packets.last().expect("at least one packet");
    let end_us = last.pts_us + last.duration_us as i64;
    assert!(
        end_us >= 340_000,
        "expected silence bridge to preserve 350 ms timeline, got end_us={end_us} ({} pkts)",
        packets.len()
    );
}

// =========================================================================
// Live macOS CoreAudio Enumeration & Native SCK/Mic Backend Verification
// =========================================================================

#[cfg(target_os = "macos")]
#[test]
fn macos_coreaudio_enumeration_returns_real_devices_without_synthetic_labels() {
    let list = enumerate_audio_devices().expect("enumerate macOS CoreAudio devices");
    assert!(
        !list.render_devices.is_empty(),
        "expected at least one real macOS CoreAudio output device"
    );
    assert!(
        list.default_render().is_some(),
        "expected a default macOS CoreAudio output device"
    );
    if !list.capture_devices.is_empty() {
        assert!(list.default_capture().is_some());
    }
    for dev in list
        .render_devices
        .iter()
        .chain(list.capture_devices.iter())
    {
        assert!(!dev.id.trim().is_empty());
        assert!(
            dev.id.starts_with("coreaudio:"),
            "expected real CoreAudio DeviceId, got {:?}",
            dev.id
        );
        assert!(!dev.name.trim().is_empty());
        assert!(
            !dev.name.contains("Synthetic"),
            "macOS audio device list must not contain synthetic placeholders: {:?}",
            dev
        );
    }
    eprintln!(
        "[live-macos-audio] render_devices={:?}, capture_devices={:?}",
        list.render_devices, list.capture_devices
    );
}

#[cfg(target_os = "macos")]
#[test]
fn macos_sck_and_mic_backends_start_stream_and_stop_cleanly() {
    let clock = SharedMediaClock::now();
    let settings = AudioTrackSettings::default();

    // 1. Track 1: ScreenCaptureKit system audio (falls back cleanly to zeros if TCC denied).
    let mut sck = crate::MacOsSckAudioBackend::new(AudioTrackKind::GameSystem, clock.clone());
    sck.start(48_000, 2, &settings)
        .expect("MacOsSckAudioBackend::start must succeed or fall back to silence");
    assert!(sck.is_running());

    let mut sck_frames = 0usize;
    let mut prev_pts: Option<i64> = None;
    let deadline = Instant::now() + Duration::from_millis(350);
    while Instant::now() < deadline && sck_frames < 5 {
        if let Some(frame) = sck
            .next_frame(Duration::from_millis(50))
            .expect("sck next_frame")
        {
            assert_eq!(frame.track_id, 1);
            assert_eq!(frame.sample_rate, 48_000);
            assert_eq!(frame.channels, 2);
            assert!(frame.samples.iter().all(|s| s.is_finite()));
            if let Some(prev) = prev_pts {
                assert!(
                    frame.pts_us > prev,
                    "SCK PTS must be strictly monotonic: {prev} -> {}",
                    frame.pts_us
                );
            }
            prev_pts = Some(frame.pts_us);
            sck_frames += 1;
        }
    }
    eprintln!(
        "[live-macos-audio] SCK live={} frames_from_sck={} polled_frames={} fallback_reason={:?}",
        sck.is_live_sck(),
        sck.frames_captured(),
        sck_frames,
        sck.fallback_reason()
    );
    assert!(
        sck_frames > 0,
        "expected >= 1 PCM frame from SCK or silence fallback"
    );
    sck.stop().expect("stop SCK");
    assert!(!sck.is_running());

    // 2. Track 2: CoreAudio microphone capture via cpal (falls back cleanly to zeros if denied).
    let mut mic = crate::MacOsMicAudioBackend::new(None, clock);
    mic.start(48_000, 2, &settings)
        .expect("MacOsMicAudioBackend::start must succeed or fall back to silence");
    assert!(mic.is_running());

    let mut mic_frames = 0usize;
    let mut prev_mic_pts: Option<i64> = None;
    let mic_deadline = Instant::now() + Duration::from_millis(350);
    while Instant::now() < mic_deadline && mic_frames < 5 {
        if let Some(frame) = mic
            .next_frame(Duration::from_millis(50))
            .expect("mic next_frame")
        {
            assert_eq!(frame.track_id, 2);
            assert_eq!(frame.sample_rate, 48_000);
            assert_eq!(frame.channels, 2);
            assert!(frame.samples.iter().all(|s| s.is_finite()));
            if let Some(prev) = prev_mic_pts {
                assert!(
                    frame.pts_us > prev,
                    "Mic PTS must be strictly monotonic: {prev} -> {}",
                    frame.pts_us
                );
            }
            prev_mic_pts = Some(frame.pts_us);
            mic_frames += 1;
        }
    }
    eprintln!(
        "[live-macos-audio] Mic live={} device={:?} frames_from_mic={} polled_frames={} fallback_reason={:?}",
        mic.is_live_mic(),
        mic.active_device_info(),
        mic.frames_captured(),
        mic_frames,
        mic.fallback_reason()
    );
    assert!(
        mic_frames > 0,
        "expected >= 1 PCM frame from CoreAudio mic or silence fallback"
    );
    mic.stop().expect("stop mic");
    assert!(!mic.is_running());
}

#[cfg(target_os = "macos")]
#[test]
fn macos_sck_cmsamplebuffer_handles_both_planar_and_interleaved_float32() {
    let frames = 960usize; // Standard 20 ms @ 48 kHz ScreenCaptureKit audio packet
    let mut left = Vec::with_capacity(frames);
    let mut right = Vec::with_capacity(frames);
    let mut interleaved = Vec::with_capacity(frames * 2);
    for i in 0..frames {
        let l = ((i as f32) * TAU * 440.0 / 48_000.0).sin() * 0.45;
        let r = ((i as f32) * TAU * 660.0 / 48_000.0).cos() * 0.35;
        left.push(l);
        right.push(r);
        interleaved.push(l);
        interleaved.push(r);
    }

    // 1. Planar float32 (mNumberBuffers == 2, ScreenCaptureKit's native format).
    let mut planar_out = vec![0.0_f32; frames * 2];
    let got_planar = unsafe {
        crate::macos::cliprs_sck_test_extract_cmsamplebuffer(
            left.as_ptr(),
            right.as_ptr(),
            frames,
            48_000,
            1,
            planar_out.as_mut_ptr(),
            planar_out.len(),
        )
    };
    assert_eq!(got_planar, frames, "planar CMSampleBuffer extraction count");
    for i in 0..frames {
        assert!(
            (planar_out[i * 2] - left[i]).abs() < 1e-6,
            "planar L mismatch at {i}"
        );
        assert!(
            (planar_out[i * 2 + 1] - right[i]).abs() < 1e-6,
            "planar R mismatch at {i}"
        );
    }

    // 2. Interleaved float32 (mNumberBuffers == 1, mNumberChannels == 2).
    let mut interleaved_out = vec![0.0_f32; frames * 2];
    let got_interleaved = unsafe {
        crate::macos::cliprs_sck_test_extract_cmsamplebuffer(
            interleaved.as_ptr(),
            std::ptr::null(),
            frames,
            48_000,
            0,
            interleaved_out.as_mut_ptr(),
            interleaved_out.len(),
        )
    };
    assert_eq!(
        got_interleaved, frames,
        "interleaved CMSampleBuffer extraction count"
    );
    assert_eq!(interleaved_out, interleaved);
}

#[cfg(target_os = "macos")]
#[test]
fn macos_real_mode_multitrack_engine_never_records_synthetic_sine_hum() {
    let Some(ffmpeg_path) = find_ffmpeg() else {
        return;
    };

    let clock = SharedMediaClock::now();
    let mut cfg = AudioConfig::default();
    cfg.game_system.enabled = true;
    cfg.microphone.enabled = true;
    cfg.microphone.noise_suppression = true;
    cfg.voice_chat.enabled = true;

    // REAL recording mode (`force_synthetic == false`): NEVER synthetic 220/440/660 Hz tones!
    let opts = AudioEngineOptions::new(cfg, clock);
    assert!(!opts.force_synthetic);

    let collected: Arc<Mutex<Vec<EncodedAudioPacket>>> = Arc::new(Mutex::new(Vec::new()));
    let collector = Arc::clone(&collected);

    let mut engine = MultiTrackAudioEngine::start_with_options(
        opts,
        Some(Arc::new(move |pkt| {
            collector.lock().push(pkt);
        })),
    )
    .expect("start real-mode macOS MultiTrackAudioEngine");

    thread::sleep(Duration::from_millis(350));
    engine.stop().expect("stop real-mode MultiTrackAudioEngine");

    let packets = collected.lock();
    let mut by_track: HashMap<u8, Vec<&EncodedAudioPacket>> = HashMap::new();
    for pkt in packets.iter() {
        by_track.entry(pkt.track_id).or_default().push(pkt);
    }

    // All 3 tracks must emit clean AAC-LC packets with monotonic PTS.
    for track_id in [1u8, 2, 3] {
        let track_pkts = by_track
            .get(&track_id)
            .unwrap_or_else(|| panic!("missing real-mode AAC packets for track {track_id}"));
        assert!(
            track_pkts.len() >= 3,
            "expected >= 3 packets for track {track_id}, got {}",
            track_pkts.len()
        );
        let mut prev_pts: Option<i64> = None;
        for pkt in track_pkts {
            assert_eq!(pkt.codec, AudioCodec::Aac);
            assert_eq!(
                pkt.audio_specific_config.as_deref(),
                Some(&[0x11u8, 0x90][..])
            );
            if let Some(prev) = prev_pts {
                assert!(pkt.pts_us > prev);
            }
            prev_pts = Some(pkt.pts_us);
        }
    }

    // Decode Track 3 (VoiceChat = silence on macOS) via ffmpeg and verify exact silence (no 660 Hz beep!).
    use std::io::Write;
    use std::process::{Command, Stdio};

    let mut adts_t3 = Vec::new();
    for pkt in &by_track[&3] {
        wrap_raw_aac_in_adts_48k_stereo(&pkt.data, &mut adts_t3);
    }
    let mut dec = Command::new(&ffmpeg_path)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "aac",
            "-i",
            "pipe:0",
            "-f",
            "f32le",
            "-ar",
            "48000",
            "-ac",
            "2",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ffmpeg decoder");
    dec.stdin
        .take()
        .unwrap()
        .write_all(&adts_t3)
        .expect("write Track 3 ADTS");
    let out = dec.wait_with_output().expect("wait decoder");
    assert!(out.status.success());

    let mut samples_t3 = Vec::new();
    f32_le_bytes_to_f32(&out.stdout, &mut samples_t3);
    let t3_rms = rms(&samples_t3);
    assert!(
        t3_rms < 1e-3,
        "Track 3 on macOS must be silent (no 660 Hz synthetic tone), got RMS {t3_rms}"
    );
}

#[test]
fn best_effort_tracks_isolate_single_track_failure_and_error_when_all_fail() {
    use crate::AudioTrackSpec;

    struct FailingCaptureBackend {
        kind: AudioTrackKind,
    }

    impl AudioCaptureBackend for FailingCaptureBackend {
        fn name(&self) -> &str {
            "failing-test-capture"
        }
        fn track_id(&self) -> u8 {
            self.kind.default_track_id()
        }
        fn track_kind(&self) -> AudioTrackKind {
            self.kind
        }
        fn start(
            &mut self,
            _sr: u32,
            _ch: u16,
            _s: &AudioTrackSettings,
        ) -> cliprs_common::Result<()> {
            Err(cliprs_common::ClipError::Audio(
                "simulated missing microphone".to_string(),
            ))
        }
        fn next_frame(
            &mut self,
            _timeout: Duration,
        ) -> cliprs_common::Result<Option<AudioPcmFrame>> {
            Ok(None)
        }
        fn is_running(&self) -> bool {
            false
        }
        fn stop(&mut self) -> cliprs_common::Result<()> {
            Ok(())
        }
    }

    let cfg = AudioConfig {
        codec: AudioCodec::Pcm,
        ..AudioConfig::default()
    };
    let clock = SharedMediaClock::now();

    // One healthy GameSystem track + one failing Microphone track -> GameSystem stays alive!
    let healthy_spec = AudioTrackSpec {
        capture: Box::new(SyntheticAudioCaptureBackend::new(
            AudioTrackKind::GameSystem,
            clock.clone(),
        )),
        encoder: create_initialized_audio_encoder(
            AudioCodec::Pcm,
            1,
            AudioTrackKind::GameSystem,
            cfg.sample_rate,
            cfg.channels,
            cfg.bitrate_kbps,
        )
        .expect("pcm encoder"),
        settings: AudioTrackSettings::default(),
    };
    let failing_spec = AudioTrackSpec {
        capture: Box::new(FailingCaptureBackend {
            kind: AudioTrackKind::Microphone,
        }),
        encoder: create_initialized_audio_encoder(
            AudioCodec::Pcm,
            2,
            AudioTrackKind::Microphone,
            cfg.sample_rate,
            cfg.channels,
            cfg.bitrate_kbps,
        )
        .expect("pcm encoder"),
        settings: AudioTrackSettings::default(),
    };

    let mut engine = MultiTrackAudioEngine::start_with_tracks_with_policy(
        &cfg,
        clock.clone(),
        vec![healthy_spec, failing_spec],
        64,
        None,
        true,
    )
    .expect("best_effort should keep healthy GameSystem track running");
    let rx = engine.receiver().expect("receiver");
    let pkt = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("healthy track should emit packets");
    assert_eq!(pkt.track_id, 1);
    engine.stop().expect("stop engine");

    // If ALL requested tracks fail, start_with_tracks_with_policy still returns Err.
    let only_failing = AudioTrackSpec {
        capture: Box::new(FailingCaptureBackend {
            kind: AudioTrackKind::Microphone,
        }),
        encoder: create_initialized_audio_encoder(
            AudioCodec::Pcm,
            2,
            AudioTrackKind::Microphone,
            cfg.sample_rate,
            cfg.channels,
            cfg.bitrate_kbps,
        )
        .expect("pcm encoder"),
        settings: AudioTrackSettings::default(),
    };
    let res = MultiTrackAudioEngine::start_with_tracks_with_policy(
        &cfg,
        clock,
        vec![only_failing],
        64,
        None,
        true,
    );
    assert!(
        res.is_err(),
        "must return Err when every requested track fails"
    );
}

#[test]
fn pulse_device_resolver_and_pactl_parser_work_cleanly() {
    use crate::devices::{parse_pactl_devices, resolve_pulse_device};

    assert_eq!(
        resolve_pulse_device(AudioTrackKind::GameSystem, None),
        "@DEFAULT_MONITOR@"
    );
    assert_eq!(
        resolve_pulse_device(AudioTrackKind::GameSystem, Some("default-render")),
        "@DEFAULT_MONITOR@"
    );
    assert_eq!(
        resolve_pulse_device(AudioTrackKind::GameSystem, Some("alsa_output.pci.stereo")),
        "alsa_output.pci.stereo.monitor"
    );
    assert_eq!(
        resolve_pulse_device(
            AudioTrackKind::GameSystem,
            Some("alsa_output.pci.stereo.monitor")
        ),
        "alsa_output.pci.stereo.monitor"
    );
    assert_eq!(
        resolve_pulse_device(AudioTrackKind::Microphone, Some("default-capture")),
        "@DEFAULT_SOURCE@"
    );
    assert_eq!(
        resolve_pulse_device(AudioTrackKind::Microphone, Some("alsa_input.usb_mic")),
        "alsa_input.usb_mic"
    );

    let sinks = "\
42\talsa_output.pci-0000_00_1f.3.analog-stereo\tPipeWire\ts32le 2ch 48000Hz\tRUNNING
43\talsa_output.usb-headset.analog-stereo\tPipeWire\ts16le 2ch 48000Hz\tIDLE
";
    let sources = "\
42\talsa_output.pci-0000_00_1f.3.analog-stereo.monitor\tPipeWire\ts32le 2ch 48000Hz\tRUNNING
43\talsa_output.usb-headset.analog-stereo.monitor\tPipeWire\ts16le 2ch 48000Hz\tIDLE
44\talsa_input.usb-mic.mono-fallback\tPipeWire\ts16le 1ch 48000Hz\tIDLE
";
    let parsed = parse_pactl_devices(
        sinks,
        sources,
        Some("alsa_output.usb-headset.analog-stereo\n"),
        Some("alsa_input.usb-mic.mono-fallback\n"),
    );
    assert_eq!(parsed.render_devices.len(), 2);
    assert_eq!(
        parsed.default_render().map(|d| d.id.as_str()),
        Some("alsa_output.usb-headset.analog-stereo")
    );
    assert_eq!(parsed.capture_devices.len(), 1);
    assert_eq!(
        parsed.default_capture().map(|d| d.id.as_str()),
        Some("alsa_input.usb-mic.mono-fallback")
    );
}
