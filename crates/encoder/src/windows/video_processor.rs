//! Direct3D 11 GPU Video Processor converting BGRA8 textures to NV12 with hardware scaling.
//!
//! Keeps the entire WGC capture -> color-space conversion -> scaling -> MF MFT pipeline
//! resident in GPU VRAM with zero CPU pixel readback.

use std::mem::ManuallyDrop;

use cliprs_common::{CapturedFrame, ClipError, FramePayload, ResolutionPreset, Result};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D, ID3D11VideoContext,
    ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows_core::{Interface, BOOL};

/// Number of NV12 GPU output textures rotated in a ring so pipelined async hardware MFTs
/// (which routinely hold 3–5 input DXGI surfaces in flight before releasing the earliest
/// `IMFSample`) never have an active surface overwritten by `VideoProcessorBlt`.
const NV12_POOL_SIZE: usize = 8;

struct Nv12SurfaceSlot {
    texture: ID3D11Texture2D,
    output_view: ID3D11VideoProcessorOutputView,
}

/// Zero-copy GPU BGRA8 -> NV12 color-space converter and hardware scaler backed by
/// Direct3D 11 `ID3D11VideoProcessor`.
pub struct GpuVideoProcessor {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    input_width: u32,
    input_height: u32,
    output_width: u32,
    output_height: u32,
    fps: u32,
    nv12_pool: Vec<Nv12SurfaceSlot>,
    next_slot: usize,
    /// Lazily allocated GPU BGRA staging target used only when CPU BGRA test frames are fed.
    cpu_upload_texture: Option<(u32, u32, ID3D11Texture2D)>,
}

impl GpuVideoProcessor {
    /// Resolve target NV12 dimensions from a [`ResolutionPreset`] and source capture size.
    pub fn resolve_output_dimensions(
        preset: ResolutionPreset,
        src_width: u32,
        src_height: u32,
    ) -> (u32, u32) {
        preset.resolve(src_width, src_height)
    }

    /// Create a D3D11 GPU video processor converting `input_width x input_height` BGRA8
    /// textures into `output_width x output_height` NV12 GPU textures.
    pub fn new(
        device: &ID3D11Device,
        input_width: u32,
        input_height: u32,
        output_width: u32,
        output_height: u32,
        fps: u32,
    ) -> Result<Self> {
        // SAFETY: `device` is a valid initialized `ID3D11Device`.
        let context = unsafe { device.GetImmediateContext() }.map_err(|e| {
            ClipError::Encoder(format!("ID3D11Device::GetImmediateContext failed: {e}"))
        })?;
        let video_device: ID3D11VideoDevice = device.cast().map_err(|e| {
            ClipError::Encoder(format!(
                "D3D11 device does not support ID3D11VideoDevice (video processing): {e}"
            ))
        })?;
        let video_context: ID3D11VideoContext = context.cast().map_err(|e| {
            ClipError::Encoder(format!(
                "D3D11 device context does not support ID3D11VideoContext: {e}"
            ))
        })?;

        let (enumerator, processor) = create_processor(
            &video_device,
            &video_context,
            input_width,
            input_height,
            output_width,
            output_height,
            fps,
        )?;
        let nv12_pool = create_nv12_pool(
            device,
            &video_device,
            &enumerator,
            output_width,
            output_height,
        )?;

        Ok(Self {
            device: device.clone(),
            context,
            video_device,
            video_context,
            enumerator,
            processor,
            input_width,
            input_height,
            output_width,
            output_height,
            fps,
            nv12_pool,
            next_slot: 0,
            cpu_upload_texture: None,
        })
    }

    /// Output NV12 width in pixels.
    pub fn output_width(&self) -> u32 {
        self.output_width
    }

    /// Output NV12 height in pixels.
    pub fn output_height(&self) -> u32 {
        self.output_height
    }

    /// Convert a [`CapturedFrame`] (GPU `ID3D11Texture2D` BGRA8 or CPU BGRA8 fallback)
    /// into a GPU-resident NV12 `ID3D11Texture2D` scaled to `(output_width, output_height)`.
    pub fn convert_frame(&mut self, frame: &CapturedFrame) -> Result<ID3D11Texture2D> {
        let src_texture = match &frame.payload {
            FramePayload::D3D11Texture(tex_handle) => tex_handle.texture().clone(),
            FramePayload::CpuBgra { stride, data } => {
                self.upload_cpu_bgra(frame.width, frame.height, *stride, data)?
            }
        };

        // Read actual GPU texture dimensions & format in case WGC resized dynamically or
        // an HDR surface arrived unexpectedly.
        let mut tex_desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `src_texture` is a valid `ID3D11Texture2D`.
        unsafe { src_texture.GetDesc(&mut tex_desc) };
        if tex_desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            return Err(ClipError::Encoder(format!(
                "unsupported GPU input texture DXGI_FORMAT ({}); expected BGRA8 ({}) — try disabling HDR on the captured display if this persists",
                tex_desc.Format.0,
                DXGI_FORMAT_B8G8R8A8_UNORM.0
            )));
        }
        let src_w = tex_desc.Width.max(2);
        let src_h = tex_desc.Height.max(2);

        if src_w != self.input_width || src_h != self.input_height {
            self.reconfigure_input(src_w, src_h)?;
        }

        let input_resource: ID3D11Resource = src_texture.cast().map_err(|e| {
            ClipError::Encoder(format!("cast input texture to ID3D11Resource failed: {e}"))
        })?;

        let input_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };

        let mut input_view: Option<ID3D11VideoProcessorInputView> = None;
        // SAFETY: Creating a transient input view over a valid GPU texture on the same D3D11 device.
        unsafe {
            self.video_device.CreateVideoProcessorInputView(
                &input_resource,
                &self.enumerator,
                &input_view_desc,
                Some(&mut input_view),
            )
        }
        .map_err(|e| ClipError::Encoder(format!("CreateVideoProcessorInputView failed: {e}")))?;
        let input_view = input_view.ok_or_else(|| {
            ClipError::Encoder("CreateVideoProcessorInputView returned null view".to_string())
        })?;

        let slot_idx = self.next_slot % self.nv12_pool.len();
        self.next_slot = self.next_slot.wrapping_add(1);
        let slot = &self.nv12_pool[slot_idx];

        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: BOOL(1),
            OutputIndex: 0,
            InputFrameOrField: 0,
            PastFrames: 0,
            FutureFrames: 0,
            ppPastSurfaces: std::ptr::null_mut(),
            pInputSurface: ManuallyDrop::new(Some(input_view)),
            ppFutureSurfaces: std::ptr::null_mut(),
            ppPastSurfacesRight: std::ptr::null_mut(),
            pInputSurfaceRight: ManuallyDrop::new(None),
            ppFutureSurfacesRight: std::ptr::null_mut(),
        };

        // SAFETY: `processor`, `output_view`, and `stream.pInputSurface` are valid COM interfaces
        // owned by this D3D11 device. We drop `stream.pInputSurface` immediately after the blt.
        let blt_res = unsafe {
            let res = self.video_context.VideoProcessorBlt(
                &self.processor,
                &slot.output_view,
                0,
                std::slice::from_ref(&stream),
            );
            ManuallyDrop::drop(&mut stream.pInputSurface);
            res
        };
        blt_res.map_err(|e| ClipError::Encoder(format!("VideoProcessorBlt failed: {e}")))?;

        Ok(slot.texture.clone())
    }

    fn reconfigure_input(&mut self, new_w: u32, new_h: u32) -> Result<()> {
        let (enumerator, processor) = create_processor(
            &self.video_device,
            &self.video_context,
            new_w,
            new_h,
            self.output_width,
            self.output_height,
            self.fps,
        )?;
        // Recreate output views bound to the new video processor enumerator.
        let nv12_pool = create_nv12_pool(
            &self.device,
            &self.video_device,
            &enumerator,
            self.output_width,
            self.output_height,
        )?;
        self.enumerator = enumerator;
        self.processor = processor;
        self.nv12_pool = nv12_pool;
        self.input_width = new_w;
        self.input_height = new_h;
        Ok(())
    }

    fn upload_cpu_bgra(
        &mut self,
        width: u32,
        height: u32,
        stride: u32,
        data: &[u8],
    ) -> Result<ID3D11Texture2D> {
        let min_stride = width.saturating_mul(4);
        if stride < min_stride {
            return Err(ClipError::InvalidArgument(format!(
                "BGRA stride {stride} < width * 4 ({min_stride})"
            )));
        }
        let required = (stride as usize).saturating_mul(height as usize);
        if data.len() < required {
            return Err(ClipError::InvalidArgument(format!(
                "BGRA buffer length {} < stride * height ({required})",
                data.len()
            )));
        }

        let need_alloc = match &self.cpu_upload_texture {
            Some((w, h, _)) => *w != width || *h != height,
            None => true,
        };
        if need_alloc {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex: Option<ID3D11Texture2D> = None;
            // SAFETY: Creating a default GPU texture on our D3D11 device.
            unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex)) }.map_err(|e| {
                ClipError::Encoder(format!("CreateTexture2D (BGRA upload) failed: {e}"))
            })?;
            let tex = tex.ok_or_else(|| {
                ClipError::Encoder("CreateTexture2D returned null BGRA upload texture".to_string())
            })?;
            self.cpu_upload_texture = Some((width, height, tex));
        }

        let (_, _, tex) = self.cpu_upload_texture.as_ref().expect("allocated above");
        let res: ID3D11Resource = tex.cast().map_err(|e| {
            ClipError::Encoder(format!("cast upload texture to ID3D11Resource failed: {e}"))
        })?;
        // SAFETY: `data` has been bounds-checked for `stride * height` bytes.
        unsafe {
            self.context
                .UpdateSubresource(&res, 0, None, data.as_ptr().cast(), stride, 0);
        }
        Ok(tex.clone())
    }
}

fn create_processor(
    video_device: &ID3D11VideoDevice,
    video_context: &ID3D11VideoContext,
    input_width: u32,
    input_height: u32,
    output_width: u32,
    output_height: u32,
    fps: u32,
) -> Result<(ID3D11VideoProcessorEnumerator, ID3D11VideoProcessor)> {
    let rate = DXGI_RATIONAL {
        Numerator: fps.max(1),
        Denominator: 1,
    };
    let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
        InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
        InputFrameRate: rate,
        InputWidth: input_width,
        InputHeight: input_height,
        OutputFrameRate: rate,
        OutputWidth: output_width,
        OutputHeight: output_height,
        Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    };

    // SAFETY: Creating video processor enumerator and processor for progressive BGRA->NV12 scaling.
    let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&content_desc) }
        .map_err(|e| ClipError::Encoder(format!("CreateVideoProcessorEnumerator failed: {e}")))?;
    let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }
        .map_err(|e| ClipError::Encoder(format!("CreateVideoProcessor failed: {e}")))?;

    let src_rect = RECT {
        left: 0,
        top: 0,
        right: input_width as i32,
        bottom: input_height as i32,
    };
    let dst_rect = RECT {
        left: 0,
        top: 0,
        right: output_width as i32,
        bottom: output_height as i32,
    };

    // Input BGRA8 is full-range sRGB (RGB_Range=0 => full 0..255, Usage=0 => playback).
    let input_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
    // Output NV12 is studio-range BT.709: YCbCr_Matrix=1 (bit 2 -> BT.709), Nominal_Range=1 (bit 4 -> 16..235).
    let output_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
        _bitfield: (1 << 2) | (1 << 4),
    };

    // SAFETY: Configuring valid stream/output rects and color spaces on the new video processor.
    unsafe {
        video_context.VideoProcessorSetStreamFrameFormat(
            &processor,
            0,
            D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
        );
        video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &input_cs);
        video_context.VideoProcessorSetOutputColorSpace(&processor, &output_cs);
        video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&src_rect));
        video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dst_rect));
        video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&dst_rect));
    }

    Ok((enumerator, processor))
}

fn create_nv12_pool(
    device: &ID3D11Device,
    video_device: &ID3D11VideoDevice,
    enumerator: &ID3D11VideoProcessorEnumerator,
    width: u32,
    height: u32,
) -> Result<Vec<Nv12SurfaceSlot>> {
    let tex_desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };

    let output_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
        ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
        },
    };

    let mut pool = Vec::with_capacity(NV12_POOL_SIZE);
    for _ in 0..NV12_POOL_SIZE {
        let mut tex: Option<ID3D11Texture2D> = None;
        // SAFETY: Creating GPU-only NV12 output texture for zero-copy MFT encoding.
        unsafe { device.CreateTexture2D(&tex_desc, None, Some(&mut tex)) }
            .map_err(|e| ClipError::Encoder(format!("CreateTexture2D (NV12) failed: {e}")))?;
        let texture = tex.ok_or_else(|| {
            ClipError::Encoder("CreateTexture2D returned null NV12 texture".to_string())
        })?;

        let resource: ID3D11Resource = texture.cast().map_err(|e| {
            ClipError::Encoder(format!("cast NV12 texture to ID3D11Resource failed: {e}"))
        })?;
        let mut output_view: Option<ID3D11VideoProcessorOutputView> = None;
        // SAFETY: Creating video processor output view bound to the NV12 GPU texture.
        unsafe {
            video_device.CreateVideoProcessorOutputView(
                &resource,
                enumerator,
                &output_view_desc,
                Some(&mut output_view),
            )
        }
        .map_err(|e| ClipError::Encoder(format!("CreateVideoProcessorOutputView failed: {e}")))?;
        let output_view = output_view.ok_or_else(|| {
            ClipError::Encoder("CreateVideoProcessorOutputView returned null view".to_string())
        })?;

        pool.push(Nv12SurfaceSlot {
            texture,
            output_view,
        });
    }

    Ok(pool)
}
