//! Direct3D 11 device creation and zero-copy GPU texture copy utilities for WGC.
//!
//! The created `ID3D11Device` enables `D3D11_CREATE_DEVICE_BGRA_SUPPORT` (and
//! `D3D11_CREATE_DEVICE_VIDEO_SUPPORT` when supported by the GPU driver) plus
//! `ID3D11Multithread::SetMultithreadProtected(true)` so `cliprs-capture` and
//! `cliprs-encoder` can share the exact same GPU device for zero-copy
//! `ID3D11Texture2D` encoding without CPU readback.

use std::sync::atomic::{AtomicBool, Ordering};

use cliprs_common::{ClipError, D3D11DeviceHandle, Result};
use parking_lot::Mutex;
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_FLAG, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11DeviceFromDXGIDevice;
use windows_core::Interface;

/// Number of GPU copy textures rotated in a ring so WGC captures reuse VRAM surfaces
/// instead of calling `CreateTexture2D` 60 times per second.
/// Sized to `FRAME_CHANNEL_CAPACITY` (3) + 1 active encode + 1 in-flight copy (−23.7 MiB @ 1080p vs 8).
const GPU_COPY_POOL_SIZE: usize = 5;

struct GpuTexturePool {
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    slots: Vec<ID3D11Texture2D>,
    next_slot: usize,
}

impl GpuTexturePool {
    fn new() -> Self {
        Self {
            width: 0,
            height: 0,
            format: DXGI_FORMAT_UNKNOWN,
            slots: Vec::with_capacity(GPU_COPY_POOL_SIZE),
            next_slot: 0,
        }
    }

    fn acquire(
        &mut self,
        device: &ID3D11Device,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) -> Result<ID3D11Texture2D> {
        if self.width != width || self.height != height || self.format != format {
            self.slots.clear();
            self.next_slot = 0;
            self.width = width;
            self.height = height;
            self.format = format;
        }

        if self.slots.len() < GPU_COPY_POOL_SIZE {
            let dst_desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };

            let mut dst_opt: Option<ID3D11Texture2D> = None;
            unsafe {
                device.CreateTexture2D(&dst_desc, None, Some(&mut dst_opt))?;
            }
            let dst = dst_opt.ok_or_else(|| {
                ClipError::Capture(
                    "D3D11 CreateTexture2D succeeded without returning texture".into(),
                )
            })?;
            self.slots.push(dst.clone());
            self.next_slot = self.slots.len() % GPU_COPY_POOL_SIZE;
            return Ok(dst);
        }

        let idx = self.next_slot % self.slots.len();
        self.next_slot = (idx + 1) % self.slots.len();
        Ok(self.slots[idx].clone())
    }
}

/// Multithread-protected Direct3D 11 device. Only the WGC worker needs WinRT.
pub struct D3D11CaptureDevice {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    texture_pool: Mutex<GpuTexturePool>,
    warned_unexpected_format: AtomicBool,
}

// SAFETY: `ID3D11Device` is thread-safe for concurrent resource creation, COM refcounting
// is atomic, `ID3D11Multithread::SetMultithreadProtected(true)` synchronizes immediate
// context operations across threads.
unsafe impl Send for D3D11CaptureDevice {}
unsafe impl Sync for D3D11CaptureDevice {}

impl D3D11CaptureDevice {
    /// Create a new hardware Direct3D 11 device suitable for WGC capture and shared
    /// Media Foundation hardware MFT encoding.
    pub fn new() -> Result<Self> {
        let (device, context, feature_level) = create_hardware_d3d11_device()?;
        tracing::info!(
            feature_level = format!("0x{:x}", feature_level.0),
            "created hardware D3D11 capture device"
        );
        Self::from_parts(device, context)
    }

    /// Wrap an existing shared [`D3D11DeviceHandle`], ensuring multithread protection
    /// is enabled.
    pub fn from_handle(handle: D3D11DeviceHandle) -> Result<Self> {
        let device = handle.into_inner();
        let context = unsafe { device.GetImmediateContext()? };
        Self::from_parts(device, context)
    }

    fn from_parts(device: ID3D11Device, context: ID3D11DeviceContext) -> Result<Self> {
        enable_multithread_protection(&device, &context)?;

        Ok(Self {
            device,
            context,
            texture_pool: Mutex::new(GpuTexturePool::new()),
            warned_unexpected_format: AtomicBool::new(false),
        })
    }

    /// Underlying Direct3D 11 device.
    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    /// Immediate device context (protected by `ID3D11Multithread`).
    pub fn context(&self) -> &ID3D11DeviceContext {
        &self.context
    }

    /// WinRT `IDirect3DDevice` wrapper passed to `Direct3D11CaptureFramePool`.
    pub fn winrt_device(&self) -> Result<IDirect3DDevice> {
        let dxgi_device: IDXGIDevice = self.device.cast()?;
        let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)? };
        Ok(inspectable.cast()?)
    }

    /// Clone a thread-safe [`D3D11DeviceHandle`] to share this exact GPU device with
    /// `cliprs-encoder` for zero-copy hardware encoding.
    pub fn handle(&self) -> D3D11DeviceHandle {
        D3D11DeviceHandle::new(self.device.clone())
    }

    /// Copy a WGC surface texture into a dedicated GPU-only `ID3D11Texture2D`
    /// (`D3D11_USAGE_DEFAULT`, `D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET`,
    /// zero CPU access / zero staging readback) so the WGC frame pool buffer can be
    /// released immediately without stalling capture.
    pub fn copy_surface_to_gpu_texture(
        &self,
        src: &ID3D11Texture2D,
    ) -> Result<(ID3D11Texture2D, u32, u32)> {
        self.copy_region(src, None)
    }

    pub(super) fn copy_region(
        &self,
        src: &ID3D11Texture2D,
        region: Option<windows::Win32::Graphics::Direct3D11::D3D11_BOX>,
    ) -> Result<(ID3D11Texture2D, u32, u32)> {
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            src.GetDesc(&mut src_desc);
        }

        if src_desc.Width == 0 || src_desc.Height == 0 {
            return Err(ClipError::Capture(format!(
                "invalid WGC texture dimensions: {}x{}",
                src_desc.Width, src_desc.Height
            )));
        }

        let format = if src_desc.Format == DXGI_FORMAT_UNKNOWN {
            DXGI_FORMAT_B8G8R8A8_UNORM
        } else {
            src_desc.Format
        };

        if format != DXGI_FORMAT_B8G8R8A8_UNORM
            && !self.warned_unexpected_format.swap(true, Ordering::Relaxed)
        {
            tracing::warn!(
                dxgi_format = format.0,
                width = src_desc.Width,
                height = src_desc.Height,
                "WGC returned a non-BGRA8 surface (possible HDR display/game); GPU video conversion may fail if the driver does not accept this format"
            );
        }

        if let Some(b) = region {
            if b.right > src_desc.Width
                || b.bottom > src_desc.Height
                || b.left >= b.right
                || b.top >= b.bottom
            {
                return Err(ClipError::Capture("window outside desktop texture".into()));
            }
            src_desc.Width = b.right - b.left;
            src_desc.Height = b.bottom - b.top;
        }
        let dst = self.texture_pool.lock().acquire(
            &self.device,
            src_desc.Width,
            src_desc.Height,
            format,
        )?;

        // GPU-to-GPU copy on the multithread-protected immediate context.
        unsafe {
            if let Some(b) = region {
                self.context
                    .CopySubresourceRegion(&dst, 0, 0, 0, 0, src, 0, Some(&b));
            } else {
                self.context.CopyResource(&dst, src);
            }
        }

        Ok((dst, src_desc.Width, src_desc.Height))
    }
}

fn create_hardware_d3d11_device() -> Result<(ID3D11Device, ID3D11DeviceContext, D3D_FEATURE_LEVEL)>
{
    const LEVELS_11_1: [D3D_FEATURE_LEVEL; 4] = [
        D3D_FEATURE_LEVEL_11_1,
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0,
    ];
    const LEVELS_11_0: [D3D_FEATURE_LEVEL; 3] = [
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0,
    ];

    let attempts: [(D3D11_CREATE_DEVICE_FLAG, &[D3D_FEATURE_LEVEL]); 3] = [
        (
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            &LEVELS_11_1,
        ),
        (D3D11_CREATE_DEVICE_BGRA_SUPPORT, &LEVELS_11_1),
        (D3D11_CREATE_DEVICE_BGRA_SUPPORT, &LEVELS_11_0),
    ];

    let mut last_err = None;
    for (flags, levels) in attempts {
        let mut device_opt: Option<ID3D11Device> = None;
        let mut context_opt: Option<ID3D11DeviceContext> = None;
        let mut achieved = D3D_FEATURE_LEVEL_11_0;

        let res = unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                flags,
                Some(levels),
                D3D11_SDK_VERSION,
                Some(&mut device_opt),
                Some(&mut achieved),
                Some(&mut context_opt),
            )
        };

        match res {
            Ok(()) => {
                if let (Some(device), Some(context)) = (device_opt, context_opt) {
                    return Ok((device, context, achieved));
                }
            }
            Err(err) => {
                tracing::debug!(
                    flags = flags.0,
                    error = %err,
                    "D3D11CreateDevice attempt failed, trying fallback flags/levels"
                );
                last_err = Some(err);
            }
        }
    }

    match last_err {
        Some(err) => Err(err.into()),
        None => Err(ClipError::Capture(
            "failed to create hardware D3D11 device".to_string(),
        )),
    }
}

fn enable_multithread_protection(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
) -> Result<()> {
    let multithread: ID3D11Multithread = match device.cast::<ID3D11Multithread>() {
        Ok(mt) => mt,
        Err(_) => context.cast::<ID3D11Multithread>()?,
    };
    unsafe {
        let _ = multithread.SetMultithreadProtected(true);
    }
    Ok(())
}
