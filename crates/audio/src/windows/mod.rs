//! Windows 10/11 native audio subsystem:
//! - [`devices`]: WASAPI endpoint enumeration (`IMMDeviceEnumerator`) and Win32 Toolhelp32
//!   process lookup (`CreateToolhelp32Snapshot`) for game / voice-chat process loopback.
//! - [`wasapi`]: Multi-track WASAPI capture (system loopback, Windows 10 2004+ process
//!   loopback via `ActivateAudioInterfaceAsync`, and microphone capture with RNNoise).
//! - [`mf_aac`]: Windows Media Foundation `IMFTransform` AAC-LC encoder (zero external DLLs).

pub mod devices;
pub mod mf_aac;
pub mod wasapi;

use std::ffi::c_void;
use std::marker::PhantomData;
use std::thread::{self, ThreadId};

use cliprs_common::{ClipError, Result};
use windows::Win32::Foundation::{CloseHandle, HANDLE, RPC_E_CHANGED_MODE, S_FALSE, S_OK};
use windows::Win32::Media::MediaFoundation::{
    MFShutdown, MFStartup, MFSTARTUP_NOSOCKET, MF_VERSION,
};
use windows::Win32::System::Com::{
    CoDecrementMTAUsage, CoIncrementMTAUsage, CoInitializeEx, CoTaskMemFree, CoUninitialize,
    COINIT_MULTITHREADED, CO_MTA_USAGE_COOKIE,
};
use windows_core::PWSTR;

pub use devices::{enumerate_audio_devices, find_process_id_by_name};
pub use mf_aac::MfAacEncoder;
pub use wasapi::{WasapiCaptureBackend, WasapiCaptureMode};

/// Thread-affine RAII guard balancing `CoInitializeEx(COINIT_MULTITHREADED)` with
/// `CoUninitialize` strictly on the originating thread.
///
/// Tolerates `RPC_E_CHANGED_MODE` (when the thread was already initialized as STA by a UI
/// framework) without calling `CoUninitialize` on drop. Marked `!Send` / `!Sync` via
/// `PhantomData<*const ()>` so it can never migrate across threads.
pub(crate) struct ComGuard {
    should_uninit: bool,
    init_thread: ThreadId,
    _not_send_sync: PhantomData<*const ()>,
}

impl ComGuard {
    pub(crate) fn new() -> Result<Self> {
        let init_thread = thread::current().id();
        // SAFETY: Initializing COM multithreaded apartment on the calling thread.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr == S_OK || hr == S_FALSE {
            Ok(Self {
                should_uninit: true,
                init_thread,
                _not_send_sync: PhantomData,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                should_uninit: false,
                init_thread,
                _not_send_sync: PhantomData,
            })
        } else {
            Err(ClipError::Audio(format!(
                "CoInitializeEx(COINIT_MULTITHREADED) failed: {:?}",
                windows_core::Error::from_hresult(hr)
            )))
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit && thread::current().id() == self.init_thread {
            // SAFETY: Paired 1-to-1 with `CoInitializeEx` on the exact originating thread.
            unsafe { CoUninitialize() };
        }
    }
}

/// Process-wide, thread-agnostic COM MTA lifetime guard backed by `CoIncrementMTAUsage` /
/// `CoDecrementMTAUsage`.
///
/// Safe to store inside `Send` structs (such as [`MfAacEncoder`]) that may be initialized on
/// one thread and used or dropped on another thread, keeping the process MTA alive without
/// mismatched per-thread `CoUninitialize` calls.
pub(crate) struct MtaUsageGuard(CO_MTA_USAGE_COOKIE);

impl MtaUsageGuard {
    pub(crate) fn new() -> Result<Self> {
        // SAFETY: Increments process-wide MTA usage count; paired with `CoDecrementMTAUsage` on drop.
        let cookie = unsafe { CoIncrementMTAUsage() }
            .map_err(|e| ClipError::Encoder(format!("CoIncrementMTAUsage failed: {e}")))?;
        Ok(Self(cookie))
    }
}

impl Drop for MtaUsageGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `CoDecrementMTAUsage` is explicitly safe to invoke from any thread.
            let _ = unsafe { CoDecrementMTAUsage(self.0) };
        }
    }
}

// SAFETY: `CO_MTA_USAGE_COOKIE` is a process-wide opaque token explicitly documented by
// Microsoft as thread-agnostic for `CoDecrementMTAUsage`.
unsafe impl Send for MtaUsageGuard {}
unsafe impl Sync for MtaUsageGuard {}

/// RAII guard balancing `MFStartup` with `MFShutdown`.
///
/// Always place this as the *last* field in owning structs so all Media Foundation COM
/// interfaces release before `MFShutdown` executes.
pub(crate) struct MfSessionGuard;

impl MfSessionGuard {
    pub(crate) fn new() -> Result<Self> {
        // SAFETY: `MFStartup` is reference-counted per process and paired with `MFShutdown`.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }
            .map_err(|e| ClipError::Encoder(format!("MFStartup failed: {e}")))?;
        Ok(Self)
    }
}

impl Drop for MfSessionGuard {
    fn drop(&mut self) {
        // SAFETY: Paired 1-to-1 with `MFStartup` in `MfSessionGuard::new`.
        let _ = unsafe { MFShutdown() };
    }
}

/// RAII wrapper around a Win32 kernel `HANDLE` (events, Toolhelp32 snapshots, etc.).
pub(crate) struct OwnedHandle(HANDLE);

impl OwnedHandle {
    pub(crate) fn new(handle: HANDLE) -> Result<Self> {
        if handle.is_invalid() {
            return Err(ClipError::Audio(
                "attempted to wrap invalid Win32 HANDLE".to_string(),
            ));
        }
        Ok(Self(handle))
    }

    #[inline]
    pub(crate) fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: Handle is uniquely owned by this guard and valid.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

// SAFETY: Win32 kernel event/snapshot handles are thread-safe OS objects whose ownership
// may transfer across threads cleanly.
unsafe impl Send for OwnedHandle {}
unsafe impl Sync for OwnedHandle {}

/// RAII wrapper around COM task-allocated memory freed via `CoTaskMemFree`.
pub(crate) struct CoTaskMemPtr<T>(*mut T);

impl<T> CoTaskMemPtr<T> {
    pub(crate) fn new(ptr: *mut T) -> Self {
        Self(ptr)
    }

    #[inline]
    pub(crate) fn as_ptr(&self) -> *const T {
        self.0 as *const T
    }

    #[inline]
    pub(crate) fn is_null(&self) -> bool {
        self.0.is_null()
    }
}

impl<T> Drop for CoTaskMemPtr<T> {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Memory was allocated by COM task allocator (`CoTaskMemAlloc`).
            unsafe { CoTaskMemFree(Some(self.0.cast::<c_void>())) };
            self.0 = std::ptr::null_mut();
        }
    }
}

/// Read a COM task-allocated `PWSTR` into an owned Rust `String` and free it via `CoTaskMemFree`.
pub(crate) fn take_cotaskmem_pwstr(pwstr: PWSTR) -> String {
    if pwstr.is_null() {
        return String::new();
    }
    let guard = CoTaskMemPtr::new(pwstr.0);
    // SAFETY: `pwstr` is a valid NUL-terminated UTF-16 string allocated by COM task memory
    // and remains alive until `guard` drops below.
    let result = unsafe { pwstr.to_string() }.unwrap_or_default();
    drop(guard);
    result
}

/// Convert microseconds to Media Foundation / WASAPI 100-nanosecond (HNS) units.
#[inline]
pub(crate) const fn us_to_hns(us: i64) -> i64 {
    us.saturating_mul(10)
}

/// Convert Media Foundation / WASAPI 100-nanosecond (HNS) units to microseconds.
#[inline]
pub(crate) const fn hns_to_us(hns: i64) -> i64 {
    hns / 10
}
