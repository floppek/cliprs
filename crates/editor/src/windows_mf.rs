//! Shared Windows Media Foundation & COM RAII utilities for hardware transcoding
//! and thumbnail/preview frame decoding without external FFmpeg binaries.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use cliprs_common::{ClipError, Result};
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::Media::MediaFoundation::{
    MFShutdown, MFStartup, MFSTARTUP_NOSOCKET, MF_VERSION,
};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

/// RAII guard balancing `CoInitializeEx` and `CoUninitialize` on the current thread.
///
/// If the thread already initialized COM in another apartment mode (`RPC_E_CHANGED_MODE`),
/// the guard safely proceeds without calling `CoUninitialize` on drop.
pub(crate) struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    pub(crate) fn init_mta() -> Result<Self> {
        // SAFETY: `CoInitializeEx` initializes COM for the calling thread.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(ClipError::Editor(format!(
                "CoInitializeEx failed: {:?}",
                hr
            )))
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: Paired 1-to-1 with a successful `CoInitializeEx` call on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

/// RAII guard balancing `MFStartup` and `MFShutdown`.
///
/// Always declare this BEFORE COM/MF objects that must be dropped prior to shutdown
/// (Rust drops local variables in reverse declaration order, so declare `ComGuard`,
/// then `MfSessionGuard`, then MF interfaces).
pub(crate) struct MfSessionGuard;

impl MfSessionGuard {
    pub(crate) fn new() -> Result<Self> {
        // SAFETY: `MFStartup` is reference-counted per process and paired with `MFShutdown`.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }
            .map_err(|e| ClipError::Editor(format!("MFStartup failed: {e}")))?;
        Ok(Self)
    }
}

impl Drop for MfSessionGuard {
    fn drop(&mut self) {
        // SAFETY: Paired 1-to-1 with `MFStartup` in `MfSessionGuard::new`.
        let _ = unsafe { MFShutdown() };
    }
}

/// Encode a filesystem path as a null-terminated UTF-16 buffer suitable for `PCWSTR`.
pub(crate) fn path_to_wide_null(path: &Path) -> Vec<u16> {
    os_str_to_wide_null(path.as_os_str())
}

fn os_str_to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// Pack two `u32` values into the Media Foundation `UINT64` attribute format
/// (`MFSetAttributeSize` / `MFSetAttributeRatio`).
#[inline]
pub(crate) const fn pack_u64(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

/// Unpack a Media Foundation `UINT64` attribute into `(hi, lo)` `u32` values.
#[inline]
pub(crate) const fn unpack_u64(packed: u64) -> (u32, u32) {
    ((packed >> 32) as u32, (packed & 0xFFFF_FFFF) as u32)
}

/// Convert seconds to Media Foundation 100-nanosecond (HNS) timestamp units.
#[inline]
pub(crate) fn secs_to_hns(secs: f64) -> i64 {
    if !secs.is_finite() || secs <= 0.0 {
        0
    } else {
        (secs * 10_000_000.0).round() as i64
    }
}

/// Convert Media Foundation 100-nanosecond (HNS) units to seconds.
#[inline]
pub(crate) fn hns_to_secs(hns: i64) -> f64 {
    hns as f64 / 10_000_000.0
}
