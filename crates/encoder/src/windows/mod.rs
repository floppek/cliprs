//! Windows Media Foundation hardware H.264 / HEVC video encoder backend.
//!
//! Implements zero-copy GPU encoding from WGC `ID3D11Texture2D` (BGRA8) frames via:
//! 1. [`enumerate`]: `MFTEnumEx` discovery & vendor prioritization (NVENC -> AMF -> QuickSync -> SW).
//! 2. [`video_processor`]: D3D11 `ID3D11VideoProcessor` GPU BGRA8 -> NV12 conversion & scaling.
//! 3. [`mf_encoder`]: `IMFDXGIDeviceManager` + `IMFTransform` + `ICodecAPI` hardware MFT encoder.

pub mod enumerate;
pub mod mf_encoder;
pub mod video_processor;

use std::mem::ManuallyDrop;

use cliprs_common::{ClipError, Result, VideoCodec};
use windows::Win32::Foundation::{VARIANT_FALSE, VARIANT_TRUE};
use windows::Win32::Media::MediaFoundation::{
    MFShutdown, MFStartup, MFVideoFormat_H264, MFVideoFormat_HEVC, MFSTARTUP_NOSOCKET, MF_VERSION,
};
use windows::Win32::System::Variant::{
    VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_UI4,
};
use windows_core::GUID;

pub use enumerate::{available_hardware_encoders, HardwareEncoderInfo};
pub use mf_encoder::MfVideoEncoder;
pub use video_processor::GpuVideoProcessor;

/// RAII guard balancing `MFStartup` with `MFShutdown`.
///
/// Always place this as the *last* field in any owning struct so all Media Foundation
/// COM objects are released before `MFShutdown` executes.
pub(crate) struct MfSessionGuard;

impl MfSessionGuard {
    pub(crate) fn new() -> Result<Self> {
        // SAFETY: `MFStartup` is reference-counted per process and safe to call multiple times
        // as long as every successful `MFStartup` is paired with `MFShutdown`.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }
            .map_err(|e| ClipError::Encoder(format!("MFStartup failed: {e}")))?;
        Ok(Self)
    }
}

impl Drop for MfSessionGuard {
    fn drop(&mut self) {
        // SAFETY: Paired 1-to-1 with a successful `MFStartup` in `MfSessionGuard::new`.
        let _ = unsafe { MFShutdown() };
    }
}

/// Map `cliprs_common::VideoCodec` to its Media Foundation output subtype GUID.
#[inline]
pub(crate) fn codec_to_mf_subtype(codec: VideoCodec) -> GUID {
    match codec {
        VideoCodec::H264 => MFVideoFormat_H264,
        VideoCodec::Hevc => MFVideoFormat_HEVC,
    }
}

/// Pack two `u32` values into the Media Foundation `UINT64` attribute layout (`MFSetAttributeSize` /
/// `MFSetAttributeRatio`).
#[inline]
pub(crate) const fn pack_u64(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

/// Convert microseconds to Media Foundation 100-nanosecond (HNS) units.
#[inline]
pub(crate) const fn us_to_hns(us: i64) -> i64 {
    us.saturating_mul(10)
}

/// Convert Media Foundation 100-nanosecond (HNS) units to microseconds.
#[inline]
pub(crate) const fn hns_to_us(hns: i64) -> i64 {
    hns / 10
}

/// Construct a `VT_UI4` COM `VARIANT` for `ICodecAPI::SetValue`.
#[inline]
pub(crate) fn variant_u32(val: u32) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_UI4,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 { ulVal: val },
            }),
        },
    }
}

/// Construct a `VT_BOOL` COM `VARIANT` for `ICodecAPI::SetValue`.
#[inline]
pub(crate) fn variant_bool(val: bool) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_BOOL,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 {
                    boolVal: if val { VARIANT_TRUE } else { VARIANT_FALSE },
                },
            }),
        },
    }
}
