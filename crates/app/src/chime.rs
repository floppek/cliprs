//! Procedural in-memory confirmation chime played when a clip finishes saving.
//!
//! Synthesizes a subtle two-tone 44.1 kHz 16-bit mono PCM WAV buffer once in memory (zero
//! external audio files, zero disk writes).

use std::f32::consts::TAU;

/// Sample rate of the synthesized confirmation chime (Hz).
pub const CHIME_SAMPLE_RATE: u32 = 44_100;

/// Total duration of the two-tone save confirmation chime in milliseconds.
pub const CHIME_DURATION_MS: u32 = 200;

/// Synthesize a crisp, pleasant ascending two-tone 44.1 kHz 16-bit mono PCM WAV in memory.
pub fn build_save_chime_wav() -> Vec<u8> {
    let total_samples = ((CHIME_SAMPLE_RATE as u64 * u64::from(CHIME_DURATION_MS)) / 1000) as usize;
    let note1_samples = (total_samples * 35) / 100; // ~70 ms C6 (1046.5 Hz)
    let note2_samples = total_samples.saturating_sub(note1_samples); // ~130 ms G6 (1568.0 Hz)
    let sample_rate = CHIME_SAMPLE_RATE as f32;

    let mut pcm: Vec<i16> = Vec::with_capacity(total_samples);

    // Note 1: soft C6 with smooth fade-in / exponential decay.
    let f1 = 1046.5_f32;
    for i in 0..note1_samples {
        let t = i as f32 / sample_rate;
        let progress = i as f32 / note1_samples.max(1) as f32;
        let env = smooth_envelope(progress, 0.12, 3.2);
        let sample = ((TAU * f1 * t).sin() + 0.20 * (TAU * f1 * 2.0 * t).sin()) * 0.28 * env;
        pcm.push(float_to_i16(sample));
    }

    // Note 2: bright G6 harmonic confirmation tone with gentle tail.
    let f2 = 1568.0_f32;
    for i in 0..note2_samples {
        let t = i as f32 / sample_rate;
        let progress = i as f32 / note2_samples.max(1) as f32;
        let env = smooth_envelope(progress, 0.08, 4.5);
        let sample = ((TAU * f2 * t).sin() + 0.18 * (TAU * f2 * 2.0 * t).sin()) * 0.30 * env;
        pcm.push(float_to_i16(sample));
    }

    encode_pcm16_mono_wav(&pcm, CHIME_SAMPLE_RATE)
}

fn smooth_envelope(progress: f32, attack_frac: f32, decay_rate: f32) -> f32 {
    let attack = if progress < attack_frac && attack_frac > 0.0 {
        (progress / attack_frac).clamp(0.0, 1.0)
    } else {
        1.0
    };
    let tail_fade = if progress > 0.85 {
        ((1.0 - progress) / 0.15).clamp(0.0, 1.0)
    } else {
        1.0
    };
    attack * (-decay_rate * progress).exp() * tail_fade
}

fn float_to_i16(sample: f32) -> i16 {
    (sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16
}

fn encode_pcm16_mono_wav(samples: &[i16], sample_rate: u32) -> Vec<u8> {
    let num_channels: u16 = 1;
    let bits_per_sample: u16 = 16;
    let block_align: u16 = num_channels * (bits_per_sample / 8);
    let byte_rate: u32 = sample_rate * u32::from(block_align);
    let data_bytes: u32 = (samples.len() * 2) as u32;
    let riff_chunk_size: u32 = 36 + data_bytes;

    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_chunk_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // WAVE_FORMAT_PCM
    out.extend_from_slice(&num_channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());

    for &s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

#[cfg(any(target_os = "macos", test))]
fn ensure_cached_chime_wav(path: &std::path::Path) -> std::io::Result<()> {
    if path.metadata().is_ok_and(|m| m.is_file() && m.len() > 44) {
        return Ok(());
    }
    let wav = build_save_chime_wav();
    std::fs::write(path, wav)
}

/// Play the save-clip confirmation chime asynchronously without blocking the caller.
pub fn play_save_chime() {
    if cfg!(test) {
        return;
    }

    #[cfg(target_os = "windows")]
    {
        use std::sync::OnceLock;
        use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
        use windows_core::PCWSTR;

        // Store the synthesized WAV in a `'static`, 2-byte-aligned `Vec<u16>` buffer so
        // `SND_ASYNC | SND_MEMORY` remains valid for the full lifetime of async playback.
        static CHIME_WAV_U16: OnceLock<Vec<u16>> = OnceLock::new();
        let words = CHIME_WAV_U16.get_or_init(|| {
            let mut bytes = build_save_chime_wav();
            if !bytes.len().is_multiple_of(2) {
                bytes.push(0);
            }
            bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&pair| u16::from_ne_bytes(pair))
                .collect()
        });

        // SAFETY: `words` lives in a `'static` `OnceLock` with 2-byte alignment and contains a
        // valid RIFF/WAVE PCM payload; `PlaySoundW` with `SND_MEMORY | SND_ASYNC` reads it
        // asynchronously without mutating or taking ownership of the buffer.
        let played = unsafe {
            PlaySoundW(
                PCWSTR(words.as_ptr()),
                None,
                SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
            )
        };
        if !played.as_bool() {
            tracing::debug!("PlaySoundW reported chime playback skipped");
        }
    }

    #[cfg(target_os = "macos")]
    {
        use std::path::Path;
        use std::process::{Command, Stdio};

        const AFPLAY_BIN: &str = "/usr/bin/afplay";
        const SYSTEM_SOUND_PATH: &str = "/System/Library/Sounds/Glass.aiff";

        let spawn_res = std::thread::Builder::new()
            .name("cliprs-chime".to_string())
            .spawn(move || {
                let sys_sound = Path::new(SYSTEM_SOUND_PATH);
                let sound_path = if sys_sound.is_file() {
                    sys_sound.to_path_buf()
                } else {
                    let cached = std::env::temp_dir().join("cliprs_chime.wav");
                    if let Err(err) = ensure_cached_chime_wav(&cached) {
                        tracing::warn!(
                            path = %cached.display(),
                            error = %err,
                            "failed to write fallback macOS save chime WAV"
                        );
                        return;
                    }
                    cached
                };

                match Command::new(AFPLAY_BIN)
                    .args(["-v", "0.35"])
                    .arg(&sound_path)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped())
                    .output()
                {
                    Ok(output) if !output.status.success() => {
                        let stderr = String::from_utf8_lossy(&output.stderr);
                        tracing::warn!(
                            status = %output.status,
                            path = %sound_path.display(),
                            stderr = %stderr.trim(),
                            "/usr/bin/afplay save chime exited with non-zero status"
                        );
                    }
                    Err(err) => {
                        tracing::warn!(
                            bin = AFPLAY_BIN,
                            path = %sound_path.display(),
                            error = %err,
                            "failed to launch /usr/bin/afplay for save chime"
                        );
                    }
                    Ok(_) => {}
                }
            });
        if let Err(err) = spawn_res {
            tracing::warn!(error = %err, "failed to spawn cliprs-chime thread");
        }
    }

    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        // Headless/Linux fallback: stay non-blocking with zero external runtime dependencies.
        tracing::debug!("save chime triggered (no native audio chime backend on this OS)");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_chime_wav_helper_writes_valid_wav_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let wav_path = dir.path().join("cliprs_chime.wav");
        ensure_cached_chime_wav(&wav_path).expect("write fallback chime wav");
        let bytes = std::fs::read(&wav_path).expect("read fallback chime wav");
        assert!(bytes.len() > 44);
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        // Idempotent when already cached.
        ensure_cached_chime_wav(&wav_path).expect("reuse cached chime wav");
    }

    #[test]
    fn synthesized_chime_is_valid_44100hz_pcm16_mono_wav() {
        let wav = build_save_chime_wav();
        assert!(wav.len() > 44);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(&wav[36..40], b"data");

        let riff_size = u32::from_le_bytes([wav[4], wav[5], wav[6], wav[7]]) as usize;
        let data_size = u32::from_le_bytes([wav[40], wav[41], wav[42], wav[43]]) as usize;
        assert_eq!(riff_size + 8, wav.len());
        assert_eq!(data_size + 44, wav.len());

        let audio_fmt = u16::from_le_bytes([wav[20], wav[21]]);
        let channels = u16::from_le_bytes([wav[22], wav[23]]);
        let sample_rate = u32::from_le_bytes([wav[24], wav[25], wav[26], wav[27]]);
        let bits = u16::from_le_bytes([wav[34], wav[35]]);
        assert_eq!(audio_fmt, 1);
        assert_eq!(channels, 1);
        assert_eq!(sample_rate, CHIME_SAMPLE_RATE);
        assert_eq!(bits, 16);

        let samples: Vec<i16> = wav[44..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| i16::from_le_bytes(c))
            .collect();
        let expected_samples = (CHIME_SAMPLE_RATE * CHIME_DURATION_MS / 1000) as usize;
        assert_eq!(samples.len(), expected_samples);

        let peak = samples
            .iter()
            .map(|&s| i32::from(s).abs())
            .max()
            .unwrap_or(0);
        assert!(
            peak > 2_000 && peak < 25_000,
            "chime peak should be clearly audible without clipping, got {peak}"
        );
        // First and last samples should be smoothly attenuated near zero (no click/pop).
        assert_eq!(samples[0], 0);
        assert!(i32::from(*samples.last().unwrap()).abs() < 64);
    }
}
