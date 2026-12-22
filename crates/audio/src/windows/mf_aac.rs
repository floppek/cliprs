//! Windows Media Foundation `IMFTransform` AAC-LC audio encoder (`MFAudioFormat_AAC`).
//!
//! Uses Microsoft's built-in Media Foundation AAC encoder MFT (`MFT_CATEGORY_AUDIO_ENCODER`)
//! with zero external DLL dependencies:
//! - Accepts interleaved `f32` PCM frames, buffering into exact 1024-sample `i16` frames.
//! - Configures `MF_MT_AAC_PAYLOAD_TYPE = 0` (raw AAC-LC access units without ADTS header).
//! - Extracts the ISO 14496-3 `AudioSpecificConfig` from `MF_MT_USER_DATA` (trailing bytes
//!   after the 12-byte `HEAACWAVEINFO` header), falling back to synthesized 2-byte ASC.
//! - Preserves exact monotonic `pts_us` and drains cleanly in `flush()`.

use std::mem::ManuallyDrop;
use std::ptr;

use bytes::Bytes;
use cliprs_common::{
    AudioCodec, AudioEncoder, AudioPcmFrame, AudioTrackKind, ClipError, EncodedAudioPacket, Result,
};
use tracing::{debug, warn};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFMediaType, IMFSample, IMFTransform, MFAudioFormat_AAC, MFAudioFormat_PCM,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Audio, MFTEnumEx,
    MFT_CATEGORY_AUDIO_ENCODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_INFO,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MF_E_NOTACCEPTING,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, MF_MT_AAC_PAYLOAD_TYPE,
    MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_MT_USER_DATA,
};
use windows::Win32::System::Com::CoTaskMemFree;

use crate::clock::samples_to_us;
use crate::dsp::{
    aac_lc_audio_specific_config, adapt_channels, extract_asc_from_mf_user_data,
    f32_to_i16_le_bytes, strip_adts_header, LinearResampler, AAC_FRAME_SAMPLES,
};

use super::{hns_to_us, us_to_hns, MfSessionGuard, MtaUsageGuard};

/// Discrete byte rates supported by Microsoft's built-in Media Foundation AAC Encoder MFT
/// (`96`, `128`, `160`, and `192` kbps).
const MF_AAC_SUPPORTED_BYTES_PER_SEC: [u32; 4] = [12_000, 16_000, 20_000, 24_000];

/// Forward timestamp gap threshold (80 ms) above which silent intervals (e.g. WASAPI loopback
/// pausing during silent loading screens) are bridged with digital zero samples so AAC PTS
/// stays locked to video.
const AUDIO_GAP_PAD_THRESHOLD_US: i64 = 80_000;

/// Maximum silence bridge duration inserted for a single timestamp jump (5 seconds).
const MAX_GAP_PAD_US: i64 = 5_000_000;

struct ActivateGuard(Option<IMFActivate>);

impl ActivateGuard {
    fn new(activate: IMFActivate) -> Self {
        Self(Some(activate))
    }

    fn into_inner(mut self) -> IMFActivate {
        self.0.take().expect("activate still present")
    }
}

impl Drop for ActivateGuard {
    fn drop(&mut self) {
        if let Some(activate) = self.0.take() {
            // SAFETY: Cleanly shut down an activated MFT if initialization aborts early.
            let _ = unsafe { activate.ShutdownObject() };
        }
    }
}

struct MfAacRuntime {
    transform: IMFTransform,
    activate: Option<IMFActivate>,
    input_stream_id: u32,
    output_stream_id: u32,
    output_stream_info: MFT_OUTPUT_STREAM_INFO,
    track_id: u8,
    kind: AudioTrackKind,
    sample_rate: u32,
    channels: u16,
    asc: Bytes,
    pending_f32: Vec<f32>,
    resampler: Option<LinearResampler>,
    first_pts_us: Option<i64>,
    fed_frames: u64,
    emitted_packets: u64,
    last_emitted_pts_us: Option<i64>,
    drained: bool,
    // Always drop MF / MTA guards LAST so `transform` and `activate` release before shutdown.
    // `MtaUsageGuard` uses `CoIncrementMTAUsage`/`CoDecrementMTAUsage` (thread-agnostic, safe to
    // move across threads inside `Send` `MfAacEncoder`).
    _mf: MfSessionGuard,
    _mta: MtaUsageGuard,
}

impl Drop for MfAacRuntime {
    fn drop(&mut self) {
        if let Some(activate) = self.activate.take() {
            // SAFETY: Paired with `IMFActivate::ActivateObject` during encoder init.
            let _ = unsafe { activate.ShutdownObject() };
        }
    }
}

/// Native Windows Media Foundation AAC-LC [`AudioEncoder`] backed by `IMFTransform`.
pub struct MfAacEncoder {
    runtime: Option<MfAacRuntime>,
}

// SAFETY: `MfAacEncoder` exclusively owns its Media Foundation `IMFTransform` and all
// mutable operations require `&mut self`, never sharing COM interfaces across threads
// concurrently.
unsafe impl Send for MfAacEncoder {}

impl Default for MfAacEncoder {
    fn default() -> Self {
        Self::new()
    }
}

impl MfAacEncoder {
    /// Construct an uninitialized Windows Media Foundation AAC-LC encoder.
    pub fn new() -> Self {
        Self { runtime: None }
    }

    fn encode_1024_frame(
        rt: &mut MfAacRuntime,
        frame_samples: &[f32],
    ) -> Result<Vec<EncodedAudioPacket>> {
        let mut pcm_bytes = Vec::with_capacity(frame_samples.len() * 2);
        f32_to_i16_le_bytes(frame_samples, &mut pcm_bytes);

        let base_pts = rt.first_pts_us.unwrap_or(0);
        let pts_us = base_pts.saturating_add(samples_to_us(rt.fed_frames, rt.sample_rate) as i64);
        let duration_us = samples_to_us(AAC_FRAME_SAMPLES as u64, rt.sample_rate);
        rt.fed_frames = rt.fed_frames.saturating_add(AAC_FRAME_SAMPLES as u64);

        let sample = create_pcm_sample(&pcm_bytes, pts_us, duration_us as i64)?;

        let mut packets = Vec::new();
        // Feed `ProcessInput`, draining outputs first if the MFT signals `MF_E_NOTACCEPTING`.
        for attempt in 0..4 {
            // SAFETY: Valid `IMFTransform` and initialized `IMFSample`.
            match unsafe { rt.transform.ProcessInput(rt.input_stream_id, &sample, 0) } {
                Ok(()) => break,
                Err(err) if err.code() == MF_E_NOTACCEPTING && attempt < 3 => {
                    drain_mft_outputs(rt, &mut packets)?;
                }
                Err(err) => {
                    return Err(ClipError::Encoder(format!(
                        "MF AAC IMFTransform::ProcessInput failed: {err}"
                    )));
                }
            }
        }

        drain_mft_outputs(rt, &mut packets)?;
        Ok(packets)
    }
}

impl AudioEncoder for MfAacEncoder {
    fn name(&self) -> &str {
        "mf-aac-lc"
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
        self.runtime = None;

        if !matches!(sample_rate, 44_100 | 48_000) {
            return Err(ClipError::InvalidArgument(format!(
                "MF AAC encoder requires 44100 or 48000 Hz sample rate, got {sample_rate}"
            )));
        }
        if !matches!(channels, 1 | 2) {
            return Err(ClipError::InvalidArgument(format!(
                "MF AAC encoder requires 1 or 2 channels, got {channels}"
            )));
        }

        let mta = MtaUsageGuard::new()?;
        let mf = MfSessionGuard::new()?;

        let (activate, transform) = activate_aac_mft()?;
        let activate_guard = ActivateGuard::new(activate);

        // Query stream IDs (most audio MFTs return E_NOTIMPL and use stream 0 / 0).
        let (input_stream_id, output_stream_id) = query_stream_ids(&transform);

        // 1. Configure output AAC-LC media type first (required by Microsoft's AAC Encoder MFT).
        configure_output_aac_type(
            &transform,
            output_stream_id,
            sample_rate,
            channels,
            bitrate_kbps,
        )?;

        // 2. Configure 16-bit interleaved PCM input media type.
        configure_input_pcm_type(&transform, input_stream_id, sample_rate, channels)?;

        // 3. Extract `AudioSpecificConfig` from `MF_MT_USER_DATA` (or synthesize standard 2-byte ASC).
        let asc = extract_output_asc(&transform, output_stream_id, sample_rate, channels)?;

        // 4. Query output buffer allocation requirements and start streaming.
        // SAFETY: Output and input types are configured on `transform`.
        let output_stream_info = unsafe { transform.GetOutputStreamInfo(output_stream_id) }
            .map_err(|e| ClipError::Encoder(format!("MF AAC GetOutputStreamInfo failed: {e}")))?;

        unsafe {
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|e| {
                    ClipError::Encoder(format!(
                        "MF AAC MFT_MESSAGE_NOTIFY_BEGIN_STREAMING failed: {e}"
                    ))
                })?;
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }

        debug!(
            track_id,
            ?kind,
            sample_rate,
            channels,
            bitrate_kbps,
            asc_len = asc.len(),
            "initialized Windows Media Foundation AAC-LC encoder MFT"
        );

        self.runtime = Some(MfAacRuntime {
            transform,
            activate: Some(activate_guard.into_inner()),
            input_stream_id,
            output_stream_id,
            output_stream_info,
            track_id,
            kind,
            sample_rate,
            channels,
            asc,
            pending_f32: Vec::with_capacity(AAC_FRAME_SAMPLES * usize::from(channels) * 4),
            resampler: None,
            first_pts_us: None,
            fed_frames: 0,
            emitted_packets: 0,
            last_emitted_pts_us: None,
            drained: false,
            _mf: mf,
            _mta: mta,
        });

        Ok(())
    }

    fn encode(&mut self, frame: &AudioPcmFrame) -> Result<Vec<EncodedAudioPacket>> {
        let rt = self.runtime.as_mut().ok_or_else(|| {
            ClipError::Encoder("MfAacEncoder::encode called before init()".to_string())
        })?;
        if rt.drained {
            return Err(ClipError::Encoder(
                "MfAacEncoder::encode called after flush()".to_string(),
            ));
        }

        if frame.samples.is_empty() {
            return Ok(Vec::new());
        }

        let base_pts_us = *rt.first_pts_us.get_or_insert(frame.pts_us);
        let ch = usize::from(rt.channels);
        let pending_frames = (rt.pending_f32.len() / ch) as u64;
        let total_input_frames = rt.fed_frames.saturating_add(pending_frames);
        if total_input_frames > 0 {
            let expected_pts_us = base_pts_us
                .saturating_add(samples_to_us(total_input_frames, rt.sample_rate) as i64);
            let gap_us = frame.pts_us.saturating_sub(expected_pts_us);
            if gap_us > AUDIO_GAP_PAD_THRESHOLD_US {
                let capped_us = gap_us.min(MAX_GAP_PAD_US) as u128;
                let gap_frames =
                    ((capped_us * u128::from(rt.sample_rate)) / 1_000_000u128) as usize;
                if gap_frames > 0 {
                    let extra_samples = gap_frames.saturating_mul(ch);
                    rt.pending_f32
                        .resize(rt.pending_f32.len().saturating_add(extra_samples), 0.0);
                }
            }
        }

        let adapted = if frame.channels != rt.channels {
            adapt_channels(&frame.samples, frame.channels, rt.channels)?
        } else {
            frame.samples.clone()
        };

        if frame.sample_rate != rt.sample_rate {
            let needs_new = rt.resampler.as_ref().is_none_or(|r| {
                r.in_rate() != frame.sample_rate
                    || r.out_rate() != rt.sample_rate
                    || r.channels() != rt.channels
            });
            if needs_new {
                rt.resampler = Some(LinearResampler::new(
                    frame.sample_rate,
                    rt.sample_rate,
                    rt.channels,
                )?);
            }
            if let Some(resampler) = rt.resampler.as_mut() {
                resampler.process(&adapted, &mut rt.pending_f32);
            }
        } else {
            rt.pending_f32.extend_from_slice(&adapted);
        }

        let frame_samples = AAC_FRAME_SAMPLES * usize::from(rt.channels);
        let mut out = Vec::new();
        while rt.pending_f32.len() >= frame_samples {
            let chunk: Vec<f32> = rt.pending_f32.drain(..frame_samples).collect();
            let encoded = Self::encode_1024_frame(rt, &chunk)?;
            out.extend(encoded);
        }

        Ok(out)
    }

    fn flush(&mut self) -> Result<Vec<EncodedAudioPacket>> {
        let Some(rt) = self.runtime.as_mut() else {
            return Ok(Vec::new());
        };
        if rt.drained {
            return Ok(Vec::new());
        }
        rt.drained = true;

        let mut out = Vec::new();

        // Zero-pad any remaining partial PCM (< 1024 frames) so trailing audio is not lost.
        let frame_samples = AAC_FRAME_SAMPLES * usize::from(rt.channels);
        if !rt.pending_f32.is_empty() {
            let mut padded = std::mem::take(&mut rt.pending_f32);
            padded.resize(frame_samples, 0.0);
            let encoded = Self::encode_1024_frame(rt, &padded)?;
            out.extend(encoded);
        }

        // Notify end of stream and drain all buffered AAC frames from the MFT.
        // SAFETY: Valid `IMFTransform` entering drain phase.
        unsafe {
            let _ = rt
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = rt.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }
        drain_mft_outputs(rt, &mut out)?;

        Ok(out)
    }

    fn audio_specific_config(&self) -> Option<Bytes> {
        self.runtime.as_ref().map(|rt| rt.asc.clone())
    }
}

fn activate_aac_mft() -> Result<(IMFActivate, IMFTransform)> {
    let output_type = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Audio,
        guidSubtype: MFAudioFormat_AAC,
    };

    // Microsoft's built-in AAC encoder MFT is synchronous; exclude `MFT_ENUM_FLAG_ASYNCMFT`
    // since this encoder drives `ProcessInput`/`ProcessOutput` synchronously without
    // `MF_TRANSFORM_ASYNC_UNLOCK` or `IMFMediaEventGenerator`.
    let flags = MFT_ENUM_FLAG(
        MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_LOCALMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0,
    );

    let mut activates_ptr: *mut Option<IMFActivate> = ptr::null_mut();
    let mut count: u32 = 0;

    // SAFETY: `MFTEnumEx` allocates an array of `IMFActivate` pointers freed via `CoTaskMemFree`.
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_AUDIO_ENCODER,
            flags,
            None,
            Some(&output_type),
            &mut activates_ptr,
            &mut count,
        )
    }
    .map_err(|e| ClipError::Encoder(format!("MFTEnumEx(AAC audio encoder) failed: {e}")))?;

    if activates_ptr.is_null() || count == 0 {
        if !activates_ptr.is_null() {
            // SAFETY: Non-null COM task memory returned by `MFTEnumEx`.
            unsafe { CoTaskMemFree(Some(activates_ptr.cast())) };
        }
        return Err(ClipError::Encoder(
            "no Media Foundation AAC audio encoder MFT found".to_string(),
        ));
    }

    let mut activates: Vec<IMFActivate> = Vec::with_capacity(count as usize);
    // SAFETY: Taking ownership of all `count` slots before freeing the raw array.
    unsafe {
        let slice = std::slice::from_raw_parts_mut(activates_ptr, count as usize);
        for slot in slice.iter_mut() {
            if let Some(act) = slot.take() {
                activates.push(act);
            }
        }
        CoTaskMemFree(Some(activates_ptr.cast()));
    }

    let mut last_err: Option<String> = None;
    for activate in activates {
        // SAFETY: Valid `IMFActivate` returned by `MFTEnumEx`.
        match unsafe { activate.ActivateObject::<IMFTransform>() } {
            Ok(transform) => return Ok((activate, transform)),
            Err(err) => {
                warn!(error = %err, "failed to activate candidate MF AAC MFT; trying next");
                last_err = Some(err.to_string());
            }
        }
    }

    Err(ClipError::Encoder(format!(
        "all Media Foundation AAC encoder MFTs failed to activate (last error: {})",
        last_err.unwrap_or_else(|| "unknown".to_string())
    )))
}

fn query_stream_ids(transform: &IMFTransform) -> (u32, u32) {
    let mut in_ids = [0u32; 1];
    let mut out_ids = [0u32; 1];
    // SAFETY: Querying single input/output stream IDs; falls back to `(0, 0)` on `E_NOTIMPL`.
    if unsafe { transform.GetStreamIDs(&mut in_ids, &mut out_ids) }.is_ok() {
        (in_ids[0], out_ids[0])
    } else {
        (0, 0)
    }
}

fn nearest_mf_aac_bytes_per_sec(requested_kbps: u32) -> u32 {
    let target_bps = requested_kbps.saturating_mul(1000) / 8;
    MF_AAC_SUPPORTED_BYTES_PER_SEC
        .iter()
        .copied()
        .min_by_key(|&candidate| candidate.abs_diff(target_bps))
        .unwrap_or(24_000)
}

fn configure_output_aac_type(
    transform: &IMFTransform,
    output_stream_id: u32,
    sample_rate: u32,
    channels: u16,
    bitrate_kbps: u32,
) -> Result<()> {
    let requested_bytes_per_sec = bitrate_kbps.saturating_mul(1000) / 8;
    let snapped_bytes_per_sec = nearest_mf_aac_bytes_per_sec(bitrate_kbps);

    let mut candidates = vec![requested_bytes_per_sec];
    if snapped_bytes_per_sec != requested_bytes_per_sec {
        candidates.push(snapped_bytes_per_sec);
    }
    for &rate in MF_AAC_SUPPORTED_BYTES_PER_SEC.iter().rev() {
        if !candidates.contains(&rate) {
            candidates.push(rate);
        }
    }

    let mut last_err = None;
    for avg_bytes_per_sec in candidates {
        // SAFETY: Creating and populating an `IMFMediaType` for raw AAC-LC output.
        let media_type: IMFMediaType = unsafe { MFCreateMediaType() }
            .map_err(|e| ClipError::Encoder(format!("MFCreateMediaType (AAC out) failed: {e}")))?;

        unsafe {
            media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            media_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
            media_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            media_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate)?;
            media_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(channels))?;
            media_type.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, avg_bytes_per_sec)?;
            // Payload type 0 = raw AAC-LC frames (no ADTS header).
            media_type.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
            // AAC-LC Level 2 profile indication (best-effort; some builds infer automatically).
            let _ = media_type.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29);
        }

        // SAFETY: Setting output AAC media type on the MFT.
        match unsafe { transform.SetOutputType(output_stream_id, &media_type, 0) } {
            Ok(()) => return Ok(()),
            Err(err) => {
                debug!(
                    avg_bytes_per_sec,
                    error = %err,
                    "MF AAC SetOutputType rejected byte rate; trying fallback"
                );
                last_err = Some(err);
            }
        }
    }

    Err(ClipError::Encoder(format!(
        "MF AAC IMFTransform::SetOutputType failed for {sample_rate}Hz {channels}ch: {}",
        last_err.map_or_else(|| "unknown error".to_string(), |e| e.to_string())
    )))
}

fn configure_input_pcm_type(
    transform: &IMFTransform,
    input_stream_id: u32,
    sample_rate: u32,
    channels: u16,
) -> Result<()> {
    // SAFETY: Creating and populating an `IMFMediaType` for 16-bit interleaved PCM input.
    let media_type: IMFMediaType = unsafe { MFCreateMediaType() }
        .map_err(|e| ClipError::Encoder(format!("MFCreateMediaType (PCM in) failed: {e}")))?;

    let block_align = u32::from(channels) * 2;
    let avg_bytes_per_sec = sample_rate.saturating_mul(block_align);

    unsafe {
        media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        media_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
        media_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        media_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate)?;
        media_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(channels))?;
        media_type.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, block_align)?;
        media_type.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, avg_bytes_per_sec)?;

        transform
            .SetInputType(input_stream_id, &media_type, 0)
            .map_err(|e| ClipError::Encoder(format!("MF AAC SetInputType(PCM) failed: {e}")))?;
    }

    Ok(())
}

fn extract_output_asc(
    transform: &IMFTransform,
    output_stream_id: u32,
    sample_rate: u32,
    channels: u16,
) -> Result<Bytes> {
    // SAFETY: Reading `MF_MT_USER_DATA` (`HEAACWAVEINFO` + trailing ASC) from the negotiated output type.
    if let Ok(current_type) = unsafe { transform.GetOutputCurrentType(output_stream_id) } {
        if let Ok(blob_len) = unsafe { current_type.GetBlobSize(&MF_MT_USER_DATA) } {
            if blob_len > 0 {
                let mut buf = vec![0u8; blob_len as usize];
                if unsafe { current_type.GetBlob(&MF_MT_USER_DATA, &mut buf, None) }.is_ok() {
                    return extract_asc_from_mf_user_data(&buf, sample_rate, channels);
                }
            }
        }
    }
    aac_lc_audio_specific_config(sample_rate, channels)
}

fn create_pcm_sample(pcm_bytes: &[u8], pts_us: i64, duration_us: i64) -> Result<IMFSample> {
    let len_u32 = u32::try_from(pcm_bytes.len())
        .map_err(|_| ClipError::Encoder("PCM buffer exceeds u32::MAX".to_string()))?;

    // SAFETY: Allocating MF sample and memory buffer, copying `pcm_bytes`, and unlocking cleanly.
    unsafe {
        let sample = MFCreateSample()
            .map_err(|e| ClipError::Encoder(format!("MFCreateSample failed: {e}")))?;
        let buffer = MFCreateMemoryBuffer(len_u32)
            .map_err(|e| ClipError::Encoder(format!("MFCreateMemoryBuffer failed: {e}")))?;

        let mut dst_ptr: *mut u8 = ptr::null_mut();
        buffer
            .Lock(&mut dst_ptr, None, None)
            .map_err(|e| ClipError::Encoder(format!("IMFMediaBuffer::Lock failed: {e}")))?;
        if dst_ptr.is_null() {
            let _ = buffer.Unlock();
            return Err(ClipError::Encoder(
                "IMFMediaBuffer::Lock returned null pointer".to_string(),
            ));
        }
        ptr::copy_nonoverlapping(pcm_bytes.as_ptr(), dst_ptr, pcm_bytes.len());
        let _ = buffer.Unlock();

        buffer.SetCurrentLength(len_u32)?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(us_to_hns(pts_us))?;
        sample.SetSampleDuration(us_to_hns(duration_us))?;
        Ok(sample)
    }
}

fn drain_mft_outputs(rt: &mut MfAacRuntime, out: &mut Vec<EncodedAudioPacket>) -> Result<()> {
    let mut stream_change_retries = 0u32;

    loop {
        let mft_provides_sample = (rt.output_stream_info.dwFlags
            & ((MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                as u32))
            != 0;

        let caller_sample = if mft_provides_sample {
            None
        } else {
            let alloc_size = rt.output_stream_info.cbSize.max(8192);
            // SAFETY: Allocating caller-supplied output sample + buffer when required by the MFT.
            let sample = unsafe { MFCreateSample() }?;
            let buffer = unsafe { MFCreateMemoryBuffer(alloc_size) }?;
            unsafe { sample.AddBuffer(&buffer)? };
            Some(sample)
        };

        let mut out_buf = MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: rt.output_stream_id,
            pSample: ManuallyDrop::new(caller_sample),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        };
        let mut status: u32 = 0;

        // SAFETY: Always take/drop `ManuallyDrop` fields on every exit path to prevent COM leaks.
        let proc_res = unsafe {
            rt.transform
                .ProcessOutput(0, std::slice::from_mut(&mut out_buf), &mut status)
        };
        let sample_opt = unsafe { ManuallyDrop::take(&mut out_buf.pSample) };
        let _events_opt = unsafe { ManuallyDrop::take(&mut out_buf.pEvents) };

        match proc_res {
            Ok(()) => {
                if let Some(sample) = sample_opt {
                    if let Some(pkt) = extract_encoded_packet(rt, &sample)? {
                        out.push(pkt);
                    }
                }
            }
            Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
            Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                stream_change_retries += 1;
                if stream_change_retries > 4 {
                    return Err(ClipError::Encoder(
                        "MF AAC MFT repeatedly signaled MF_E_TRANSFORM_STREAM_CHANGE".to_string(),
                    ));
                }
                // SAFETY: Renegotiating output type and refreshing stream info + ASC.
                unsafe {
                    let new_type = rt
                        .transform
                        .GetOutputAvailableType(rt.output_stream_id, 0)?;
                    rt.transform
                        .SetOutputType(rt.output_stream_id, &new_type, 0)?;
                    rt.output_stream_info =
                        rt.transform.GetOutputStreamInfo(rt.output_stream_id)?;
                }
                rt.asc = extract_output_asc(
                    &rt.transform,
                    rt.output_stream_id,
                    rt.sample_rate,
                    rt.channels,
                )?;
            }
            Err(err) => {
                return Err(ClipError::Encoder(format!(
                    "MF AAC IMFTransform::ProcessOutput failed: {err}"
                )));
            }
        }
    }

    Ok(())
}

fn extract_encoded_packet(
    rt: &mut MfAacRuntime,
    sample: &IMFSample,
) -> Result<Option<EncodedAudioPacket>> {
    // SAFETY: Locking contiguous output buffer and reading timestamps from valid `IMFSample`.
    let (raw_bytes, sample_time_hns, sample_dur_hns) = unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let mut ptr_buf: *mut u8 = ptr::null_mut();
        let mut cur_len: u32 = 0;
        buffer.Lock(&mut ptr_buf, None, Some(&mut cur_len))?;
        let bytes = if !ptr_buf.is_null() && cur_len > 0 {
            std::slice::from_raw_parts(ptr_buf, cur_len as usize).to_vec()
        } else {
            Vec::new()
        };
        let _ = buffer.Unlock();

        let time_hns = sample.GetSampleTime().ok();
        let dur_hns = sample.GetSampleDuration().ok();
        (bytes, time_hns, dur_hns)
    };

    let stripped = strip_adts_header(&raw_bytes);
    if stripped.is_empty() {
        return Ok(None);
    }

    let nominal_dur_us = samples_to_us(AAC_FRAME_SAMPLES as u64, rt.sample_rate);
    let duration_us = sample_dur_hns
        .filter(|&d| d > 0)
        .map_or(nominal_dur_us, |d| hns_to_us(d) as u64);

    let fallback_pts_us = rt.first_pts_us.unwrap_or(0).saturating_add(samples_to_us(
        rt.emitted_packets.saturating_mul(AAC_FRAME_SAMPLES as u64),
        rt.sample_rate,
    ) as i64);

    let raw_pts_us = sample_time_hns.map_or(fallback_pts_us, hns_to_us);
    let monotonic_pts_us = match rt.last_emitted_pts_us {
        Some(last) if raw_pts_us <= last => last.saturating_add(1),
        _ => raw_pts_us,
    };

    rt.emitted_packets = rt.emitted_packets.saturating_add(1);
    rt.last_emitted_pts_us = Some(monotonic_pts_us);

    Ok(Some(EncodedAudioPacket {
        track_id: rt.track_id,
        kind: rt.kind,
        pts_us: monotonic_pts_us,
        duration_us,
        sample_rate: rt.sample_rate,
        channels: rt.channels,
        codec: AudioCodec::Aac,
        data: Bytes::copy_from_slice(stripped),
        audio_specific_config: Some(rt.asc.clone()),
    }))
}
