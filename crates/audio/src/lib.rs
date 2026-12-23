//! Multi-track audio capture, pure-Rust RNNoise (`nnnoiseless`) microphone denoising,
//! shared media clock synchronization, and AAC-LC / PCM encoding for `cliprs`.
//!
//! # Architecture
//! - [`clock`]: Cloneable monotonic [`SharedMediaClock`] (`AudioClock`) shared between video
//!   capture and all 3 audio tracks (`GameSystem` = track 1, `Microphone` = track 2,
//!   `VoiceChat` = track 3).
//! - [`dsp`]: Pure-Rust [`RnnoiseProcessor`] (`nnnoiseless = "0.5.2"`), stateful linear
//!   resampling, channel adaptation, gain / soft clipping / mute, PCM conversion, and
//!   ISO 14496-3 AAC-LC `AudioSpecificConfig` / ADTS framing utilities.
//! - [`devices`]: Cross-platform active audio endpoint enumeration (`IMMDeviceEnumerator` on
//!   Windows, CoreAudio via `cpal` on macOS) and Win32 Toolhelp32 process lookup
//!   (`find_process_id_by_name`).
//! - [`windows`] (`#[cfg(target_os = "windows")]`): Native WASAPI loopback, Windows 10/11
//!   Process Loopback (`ActivateAudioInterfaceAsync`), WASAPI microphone capture, and
//!   Media Foundation `IMFTransform` AAC-LC encoding.
//! - [`macos`] (`#[cfg(target_os = "macos")]`): Native ScreenCaptureKit system audio capture
//!   (`SCStream`), CoreAudio microphone capture (`cpal`), and CoreAudio device enumeration.
//! - [`synthetic`] & [`aac_fallback`]: Paced silence fallback, synthetic test-pattern capture,
//!   and cross-platform `ffmpeg` AAC-LC / pure-Rust PCM encoders.
//! - [`engine`]: [`MultiTrackAudioEngine`] coordinating all enabled tracks on lightweight
//!   background threads.

pub mod aac_fallback;
pub mod clock;
pub mod devices;
pub mod dsp;
pub mod engine;
#[cfg(target_os = "linux")]
mod linux;
pub mod opus_encoder;
pub mod synthetic;

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(target_os = "windows")]
pub mod windows;

pub use aac_fallback::{
    create_audio_encoder, create_initialized_audio_encoder, find_ffmpeg, FfmpegAacEncoder,
    PcmAudioEncoder,
};
pub use cliprs_common::{
    AudioCaptureBackend, AudioCodec, AudioConfig, AudioEncoder, AudioPcmFrame, AudioTrackKind,
    AudioTrackSettings, EncodedAudioPacket, Result,
};
pub use clock::{samples_to_us, AudioClock, SharedMediaClock};
pub use devices::{
    enumerate_audio_devices, find_first_matching_process_id, find_process_id_by_name,
    AudioDeviceFlow, AudioDeviceInfo, AudioDeviceList,
};
pub use dsp::{
    aac_lc_audio_specific_config, adapt_channels, apply_track_gain, extract_asc_from_mf_user_data,
    f32_le_bytes_to_f32, f32_to_i16_le_bytes, f32_to_i16_pcm, f32_to_i16_sample,
    i16_le_bytes_to_f32, i16_to_f32_sample, i24_le_bytes_to_f32, i32_le_bytes_to_f32,
    interleave_planar_f32, sanitize_sample, soft_clip_sample, strip_adts_header, AdtsFrameParser,
    LinearResampler, RnnoiseProcessor, AAC_FRAME_SAMPLES, RNNOISE_FRAME_SIZE, RNNOISE_SAMPLE_RATE,
};
pub use engine::{
    create_platform_capture_backend, AudioEngineOptions, AudioEngineStats, AudioPacketCallback,
    AudioTrackSpec, MultiTrackAudioEngine,
};
pub use opus_encoder::{opus_packet_samples, FfmpegOpusEncoder, OggPacketParser, OPUS_SAMPLE_RATE};
pub use synthetic::{
    default_frequency_for_track, SilenceAudioCaptureBackend, SyntheticAudioCaptureBackend,
};

#[cfg(target_os = "macos")]
pub use crate::macos::{MacOsMicAudioBackend, MacOsSckAudioBackend};

#[cfg(target_os = "windows")]
pub use crate::windows::{MfAacEncoder, WasapiCaptureBackend, WasapiCaptureMode};

#[cfg(test)]
mod tests;
