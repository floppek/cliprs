//! Shared Windows Media Foundation & COM RAII utilities for hardware transcoding
//! and thumbnail/preview frame decoding without external FFmpeg binaries.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use cliprs_common::{ClipError, Result};
use std::sync::OnceLock;
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;

use windows::Win32::Media::MediaFoundation::{MFStartup, MFSTARTUP_NOSOCKET, MF_VERSION};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

/// Keep both decoder errors in the log and show a short, actionable message in the player.
pub(crate) fn preview_failure(
    codec: Option<cliprs_common::VideoCodec>,
    mf: ClipError,
    ffmpeg: ClipError,
) -> ClipError {
    tracing::warn!(?codec, windows = %mf, ffmpeg = %ffmpeg, "Both preview decoders failed");
    let name = codec.map_or("video", |codec| codec.display_label());
    let message = format!("Could not decode this {name} clip. See cliprs.log for details.");
    ClipError::Editor(message)
}

/// Process-lifetime Media Foundation initialization state.
///
/// Keeping Media Foundation initialized avoids cycling `RTWorkQ.dll` teardown across
/// consecutive hardware-accelerated `IMFSinkWriter` / `IMFSourceReader` sessions.
static MF_INITIALIZED: OnceLock<std::result::Result<(), String>> = OnceLock::new();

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

/// Guard ensuring Media Foundation is initialized for the process lifetime.
pub(crate) struct MfSessionGuard;

impl MfSessionGuard {
    pub(crate) fn new() -> Result<Self> {
        let res = MF_INITIALIZED.get_or_init(|| {
            // SAFETY: Called once per process so `RTWorkQ.dll` is never torn down while
            // async hardware MFT callbacks may still be in flight.
            unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }.map_err(|e| e.to_string())
        });
        if let Err(err) = res {
            return Err(ClipError::Editor(format!("MFStartup failed: {err}")));
        }
        Ok(Self)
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

/// Active display crop rectangle extracted from a Media Foundation video media type's
/// `MF_MT_MINIMUM_DISPLAY_APERTURE` (or `MF_MT_GEOMETRIC_APERTURE`), clamped safely within
/// `(coded_width, coded_height)` so H.264/HEVC macroblock padding rows (e.g. `640x368` for
/// `640x360`, or `1920x1088` for `1920x1080`) are never exposed in thumbnails or editor playback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MfVideoCrop {
    pub offset_x: u32,
    pub offset_y: u32,
    pub width: u32,
    pub height: u32,
}

impl MfVideoCrop {
    pub(crate) const fn full(coded_width: u32, coded_height: u32) -> Self {
        Self {
            offset_x: 0,
            offset_y: 0,
            width: coded_width,
            height: coded_height,
        }
    }
}

/// Query the active display rectangle for a decoded Media Foundation video `IMFMediaType`.
///
/// Falls back to the full `(coded_width, coded_height)` when no valid display aperture is set.
pub(crate) fn query_mf_video_crop(
    mt: &windows::Win32::Media::MediaFoundation::IMFMediaType,
    coded_width: u32,
    coded_height: u32,
) -> MfVideoCrop {
    use windows::Win32::Media::MediaFoundation::{
        MFVideoArea, MF_MT_GEOMETRIC_APERTURE, MF_MT_MINIMUM_DISPLAY_APERTURE,
    };

    for attr in [&MF_MT_MINIMUM_DISPLAY_APERTURE, &MF_MT_GEOMETRIC_APERTURE] {
        let mut area = MFVideoArea::default();
        let bytes = unsafe {
            std::slice::from_raw_parts_mut(
                (&mut area as *mut MFVideoArea).cast::<u8>(),
                std::mem::size_of::<MFVideoArea>(),
            )
        };
        let mut copied: u32 = 0;
        // SAFETY: `bytes` is a valid mutable slice over `MFVideoArea`.
        if unsafe { mt.GetBlob(attr, bytes, Some(&mut copied)) }.is_ok()
            && copied as usize == std::mem::size_of::<MFVideoArea>()
        {
            let ox = area.OffsetX.value.max(0) as u32;
            let oy = area.OffsetY.value.max(0) as u32;
            let aw = area.Area.cx;
            let ah = area.Area.cy;
            if aw >= 2
                && ah >= 2
                && ox.saturating_add(aw as u32) <= coded_width
                && oy.saturating_add(ah as u32) <= coded_height
            {
                return MfVideoCrop {
                    offset_x: ox,
                    offset_y: oy,
                    width: aw as u32,
                    height: ah as u32,
                };
            }
        }
    }

    MfVideoCrop::full(coded_width, coded_height)
}

/// Convert Media Foundation 100-nanosecond (HNS) units to seconds.
#[inline]
pub(crate) fn hns_to_secs(hns: i64) -> f64 {
    hns as f64 / 10_000_000.0
}
