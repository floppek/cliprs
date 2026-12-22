use bytes::Bytes;
use serde::{Deserialize, Serialize};

use crate::media::PixelFormat;

/// Thread-safe handle to a shared Direct3D 11 device used across WGC capture and
/// Media Foundation hardware MFT encoding for zero-copy GPU texture sharing.
#[cfg(target_os = "windows")]
#[derive(Clone, Debug)]
pub struct D3D11DeviceHandle {
    device: windows::Win32::Graphics::Direct3D11::ID3D11Device,
}

#[cfg(target_os = "windows")]
impl D3D11DeviceHandle {
    /// Wrap an initialized `ID3D11Device` (which must have multithread protection enabled
    /// on its immediate context before cross-thread use).
    pub fn new(device: windows::Win32::Graphics::Direct3D11::ID3D11Device) -> Self {
        Self { device }
    }

    pub fn device(&self) -> &windows::Win32::Graphics::Direct3D11::ID3D11Device {
        &self.device
    }

    pub fn into_inner(self) -> windows::Win32::Graphics::Direct3D11::ID3D11Device {
        self.device
    }
}

// SAFETY: `ID3D11Device` is thread-safe for concurrent resource creation and queries
// according to Direct3D 11 specifications, and COM reference counting (`AddRef`/`Release`)
// is atomic. Cross-thread immediate-context usage is synchronized via `ID3D11Multithread`.
#[cfg(target_os = "windows")]
unsafe impl Send for D3D11DeviceHandle {}
#[cfg(target_os = "windows")]
unsafe impl Sync for D3D11DeviceHandle {}

/// Thread-safe handle to a GPU-resident Direct3D 11 texture produced by Windows Graphics Capture.
#[cfg(target_os = "windows")]
#[derive(Clone, Debug)]
pub struct D3D11TextureHandle {
    texture: windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
}

#[cfg(target_os = "windows")]
impl D3D11TextureHandle {
    /// Wrap an `ID3D11Texture2D` captured on a multithread-protected D3D11 device.
    pub fn new(texture: windows::Win32::Graphics::Direct3D11::ID3D11Texture2D) -> Self {
        Self { texture }
    }

    pub fn texture(&self) -> &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D {
        &self.texture
    }

    pub fn into_inner(self) -> windows::Win32::Graphics::Direct3D11::ID3D11Texture2D {
        self.texture
    }
}

// SAFETY: `ID3D11Texture2D` is a free-threaded Direct3D 11 resource COM interface backed by
// a multithread-protected device. Ownership and shared references may cross capture/encoder
// thread boundaries safely.
#[cfg(target_os = "windows")]
unsafe impl Send for D3D11TextureHandle {}
#[cfg(target_os = "windows")]
unsafe impl Sync for D3D11TextureHandle {}

/// Backing memory payload for a [`CapturedFrame`].
#[derive(Clone, Debug)]
pub enum FramePayload {
    /// Zero-copy GPU-resident `ID3D11Texture2D` handle on Windows.
    #[cfg(target_os = "windows")]
    D3D11Texture(D3D11TextureHandle),

    /// Tightly or padded row-strided CPU BGRA8888 buffer (used for cross-platform
    /// backends, synthetic test patterns, and software fallbacks).
    CpuBgra {
        /// Row pitch in bytes (`>= width * 4`).
        stride: u32,
        /// Packed BGRA pixel bytes (`len >= stride * height`).
        data: Bytes,
    },
}

impl FramePayload {
    /// Pixel format represented by this payload.
    pub fn pixel_format(&self) -> PixelFormat {
        match self {
            #[cfg(target_os = "windows")]
            Self::D3D11Texture(_) => PixelFormat::Bgra8,
            Self::CpuBgra { .. } => PixelFormat::Bgra8,
        }
    }

    /// Returns `true` if the frame resides in GPU memory without CPU readback.
    pub fn is_gpu(&self) -> bool {
        match self {
            #[cfg(target_os = "windows")]
            Self::D3D11Texture(_) => true,
            Self::CpuBgra { .. } => false,
        }
    }
}

/// Raw video frame delivered by a [`crate::CaptureBackend`].
#[derive(Clone, Debug)]
pub struct CapturedFrame {
    /// Monotonic capture timestamp in microseconds.
    pub timestamp_us: i64,
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// GPU handle or CPU pixel buffer.
    pub payload: FramePayload,
}

impl CapturedFrame {
    /// Convenience constructor for CPU BGRA frames.
    pub fn from_cpu_bgra(
        timestamp_us: i64,
        width: u32,
        height: u32,
        stride: u32,
        data: Bytes,
    ) -> Self {
        Self {
            timestamp_us,
            width,
            height,
            payload: FramePayload::CpuBgra { stride, data },
        }
    }

    /// Pixel format of the frame payload.
    pub fn pixel_format(&self) -> PixelFormat {
        self.payload.pixel_format()
    }
}

/// Source target to capture video from.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum CaptureTarget {
    /// Automatically detect and attach to the active fullscreen/borderless game window.
    AutoGame,
    /// Capture a specific Win32 window handle (`HWND` cast as `isize`).
    WindowHwnd(isize),
    /// Capture the primary display monitor.
    PrimaryMonitor,
    /// Capture a specific zero-indexed monitor.
    MonitorIndex(usize),
    /// Deterministic synthetic animated test pattern for cross-platform E2E tests.
    TestPattern,
}
