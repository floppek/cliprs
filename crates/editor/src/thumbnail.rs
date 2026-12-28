//! Thumbnail PNG generation and scrubbable RGBA preview frame extraction for `egui`.
//!
//! - On Windows (`#[cfg(target_os = "windows")]`): native Media Foundation `IMFSourceReader`
//!   seeking to `MFVideoFormat_RGB32` with BGRX -> RGBA conversion and `image` scaling/PNG
//!   encoding (zero FFmpeg dependency).
//! - On macOS/Linux: single-frame `ffmpeg` seek decode piped into `image` RGBA/PNG.

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use cliprs_common::{ClipError, Result};
use image::{ImageFormat, RgbaImage};

use crate::demux::probe_clip;

/// Decoded RGBA8 preview frame ready to upload directly into an `egui::ColorImage` texture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewFrame {
    pub width: u32,
    pub height: u32,
    /// Tightly packed RGBA8 pixels (`rgba.len() == (width * height * 4) as usize`).
    pub rgba: Vec<u8>,
}

/// Atomically write an already-decoded [`PreviewFrame`] to `output_png` as a PNG image.
pub fn save_frame_png(frame: &PreviewFrame, output_png: &Path) -> Result<PathBuf> {
    if let Some(parent) = output_png.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let img =
        RgbaImage::from_raw(frame.width, frame.height, frame.rgba.clone()).ok_or_else(|| {
            ClipError::Editor(format!(
                "RGBA buffer length mismatch for {}x{} image",
                frame.width, frame.height
            ))
        })?;

    let part_path = temp_part_png_path(output_png);
    let write_res = (|| -> Result<()> {
        let file = File::create(&part_path)?;
        let mut writer = BufWriter::new(file);
        img.write_to(&mut writer, ImageFormat::Png)
            .map_err(|e| ClipError::Editor(format!("failed to encode PNG: {e}")))?;
        writer.flush()?;
        Ok(())
    })();

    match write_res {
        Ok(()) => {
            if let Err(err) = fs::rename(&part_path, output_png) {
                let _ = fs::remove_file(&part_path);
                return Err(err.into());
            }
            Ok(output_png.to_path_buf())
        }
        Err(err) => {
            let _ = fs::remove_file(&part_path);
            Err(err)
        }
    }
}

/// Extract a single video frame at `timestamp_secs` at the video's original display resolution
/// (no downscale) and save it atomically as a PNG screenshot at `output_png`.
pub fn save_screenshot_png(
    video_path: &Path,
    output_png: &Path,
    timestamp_secs: f64,
) -> Result<PathBuf> {
    let frame = extract_full_resolution_frame_rgba(video_path, timestamp_secs)?;
    save_frame_png(&frame, output_png)
}

/// Extract a single video frame at `timestamp_secs` at the video's exact original display
/// resolution (zero downscaling), suitable for full-resolution screenshots and clipboard copy.
///
/// Uses Windows Media Foundation -> built-in `rusty_h265` (for HEVC) -> FFmpeg on Windows,
/// and FFmpeg on macOS/Linux. Handles paused/near-EOF/final-frame timestamps accurately.
pub fn extract_full_resolution_frame_rgba(
    video_path: &Path,
    timestamp_secs: f64,
) -> Result<PreviewFrame> {
    extract_preview_frame_rgba_impl(video_path, timestamp_secs, None)
}

/// Extract a single video frame at `timestamp_secs` (scaled down to fit `max_width` if wider)
/// and save it atomically as a PNG thumbnail at `output_png`.
pub fn extract_thumbnail(
    video_path: &Path,
    output_png: &Path,
    timestamp_secs: f64,
    max_width: u32,
) -> Result<PathBuf> {
    let frame = extract_preview_frame_rgba(video_path, timestamp_secs, max_width)?;
    save_frame_png(&frame, output_png)
}

/// Decode a single video frame at `timestamp_secs` as tightly packed RGBA8 pixels,
/// scaled proportionally so `width <= max_width` (never upscaling).
pub fn extract_preview_frame_rgba(
    video_path: &Path,
    timestamp_secs: f64,
    max_width: u32,
) -> Result<PreviewFrame> {
    if max_width < 2 {
        return Err(ClipError::InvalidArgument(format!(
            "thumbnail max_width must be >= 2, got {max_width}"
        )));
    }
    extract_preview_frame_rgba_impl(video_path, timestamp_secs, Some(max_width))
}

fn extract_preview_frame_rgba_impl(
    video_path: &Path,
    timestamp_secs: f64,
    max_width: Option<u32>,
) -> Result<PreviewFrame> {
    if !timestamp_secs.is_finite() || timestamp_secs < 0.0 {
        return Err(ClipError::InvalidArgument(format!(
            "thumbnail timestamp_secs must be finite and >= 0.0, got {timestamp_secs}"
        )));
    }
    if !video_path.exists() {
        return Err(ClipError::Editor(format!(
            "video file '{}' does not exist",
            video_path.display()
        )));
    }

    // Clamp seek timestamp strictly to `duration_secs` (not `duration - 0.05`, which cut off the
    // final 1-3 frames on 30/60fps clips when taking screenshots or pausing at EOF).
    let probe = probe_clip(video_path);
    let seek_secs = match &probe {
        Ok(probe) if probe.duration_secs > 0.0 => timestamp_secs.min(probe.duration_secs),
        _ => timestamp_secs,
    };

    #[cfg(target_os = "windows")]
    {
        if crate::webm_probe::is_webm_path(video_path) {
            extract_preview_ffmpeg(video_path, seek_secs, max_width)
        } else {
            match extract_preview_windows_mf(video_path, seek_secs, max_width) {
                Ok(frame) => Ok(frame),
                Err(mf_err)
                    if probe
                        .as_ref()
                        .is_ok_and(|p| p.video_codec == cliprs_common::VideoCodec::Hevc) =>
                {
                    let hevc_max_w = max_width.unwrap_or(u32::MAX);
                    let builtin = (|| -> Result<PreviewFrame> {
                        let first = crate::hevc::HevcPreview::open(
                            video_path, seek_secs, hevc_max_w, 30.0,
                        )?
                        .next_frame()?;
                        let chosen = match first {
                            Some(frame) => Some(frame),
                            None if seek_secs > 0.0 => {
                                // Step back near EOF before ever falling back to 0.0.
                                let fallback_ts = (seek_secs - 0.5).max(0.0);
                                let step_back = crate::hevc::HevcPreview::open(
                                    video_path,
                                    fallback_ts,
                                    hevc_max_w,
                                    30.0,
                                )?
                                .next_frame()?;
                                if step_back.is_some() {
                                    step_back
                                } else {
                                    crate::hevc::HevcPreview::open(
                                        video_path, 0.0, hevc_max_w, 30.0,
                                    )?
                                    .next_frame()?
                                }
                            }
                            None => None,
                        };
                        chosen.map(|f| f.frame).ok_or_else(|| {
                            ClipError::Editor("No HEVC frame at this position".into())
                        })
                    })();
                    match builtin {
                        Ok(frame) => {
                            tracing::debug!(error = %mf_err, "Using built-in HEVC preview");
                            Ok(frame)
                        }
                        Err(hevc_err) => {
                            match extract_preview_ffmpeg(video_path, seek_secs, max_width) {
                                Ok(frame) => {
                                    tracing::warn!(
                                        path = %video_path.display(),
                                        mf_error = %mf_err,
                                        hevc_error = %hevc_err,
                                        "MF and built-in HEVC thumbnail decode failed; using FFmpeg fallback"
                                    );
                                    Ok(frame)
                                }
                                Err(ffmpeg_err) => Err(crate::windows_mf::preview_failure(
                                    Some(cliprs_common::VideoCodec::Hevc),
                                    ClipError::Editor(format!(
                                        "MF: {mf_err}; built-in HEVC: {hevc_err}"
                                    )),
                                    ffmpeg_err,
                                )),
                            }
                        }
                    }
                }
                Err(mf_err) => match extract_preview_ffmpeg(video_path, seek_secs, max_width) {
                    Ok(frame) => {
                        tracing::warn!(
                            path = %video_path.display(),
                            error = %mf_err,
                            "Windows Media Foundation thumbnail decode failed; using FFmpeg fallback"
                        );
                        Ok(frame)
                    }
                    Err(ffmpeg_err) => Err(crate::windows_mf::preview_failure(
                        probe.ok().map(|p| p.video_codec),
                        mf_err,
                        ffmpeg_err,
                    )),
                },
            }
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        extract_preview_ffmpeg(video_path, seek_secs, max_width)
    }
}

fn temp_part_png_path(output_png: &Path) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let stem = output_png
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "thumb".to_string());
    let name = format!(".{stem}.{}.{seq}.part.png", std::process::id());
    output_png.with_file_name(name)
}

/// Convert a BGRX/RGB32 frame buffer with arbitrary positive (top-down) or negative (bottom-up)
/// row stride into a tightly packed top-down RGBA8 buffer with opaque alpha (`255`).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn bgrx_to_rgba_top_down(
    src: &[u8],
    width: u32,
    height: u32,
    stride: i32,
) -> Result<Vec<u8>> {
    let w = width as usize;
    let h = height as usize;
    let row_bytes = w
        .checked_mul(4)
        .ok_or_else(|| ClipError::Editor("frame width overflow".to_string()))?;
    let abs_stride = stride.unsigned_abs() as usize;
    if abs_stride < row_bytes {
        return Err(ClipError::Editor(format!(
            "invalid RGB32 stride {stride} for width {width}"
        )));
    }
    let min_bytes = abs_stride
        .checked_mul(h)
        .ok_or_else(|| ClipError::Editor("frame buffer size overflow".to_string()))?;
    if src.len() < min_bytes {
        return Err(ClipError::Editor(format!(
            "RGB32 buffer too small ({} bytes, need at least {min_bytes})",
            src.len()
        )));
    }

    let mut rgba = vec![0u8; row_bytes * h];
    let bottom_up = stride < 0;

    for y in 0..h {
        let src_row_idx = if bottom_up { h - 1 - y } else { y };
        let src_row = &src[src_row_idx * abs_stride..src_row_idx * abs_stride + row_bytes];
        let dst_row = &mut rgba[y * row_bytes..(y + 1) * row_bytes];

        for (src_px, dst_px) in src_row
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
        {
            dst_px[0] = src_px[2]; // R
            dst_px[1] = src_px[1]; // G
            dst_px[2] = src_px[0]; // B
            dst_px[3] = 255; // Opaque A
        }
    }

    Ok(rgba)
}

// ============================================================================
// Windows Native Media Foundation Frame Extractor (Zero FFmpeg)
// ============================================================================

#[cfg(target_os = "windows")]
fn extract_preview_windows_mf(
    video_path: &Path,
    timestamp_secs: f64,
    max_width: Option<u32>,
) -> Result<PreviewFrame> {
    use image::imageops::{resize, FilterType};
    use windows::Win32::Media::MediaFoundation::{
        IMF2DBuffer, IMFAttributes, IMFMediaBuffer, IMFMediaType, IMFSample, IMFSourceReader,
        MFCreateAttributes, MFCreateMediaType, MFCreateSourceReaderFromURL, MFMediaType_Video,
        MFVideoFormat_RGB32, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE,
        MF_MT_SUBTYPE, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
        MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED, MF_SOURCE_READERF_ENDOFSTREAM,
        MF_SOURCE_READERF_ERROR, MF_SOURCE_READER_ALL_STREAMS,
        MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    };
    use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
    use windows_core::{Interface, GUID, PCWSTR};

    use crate::windows_mf::{
        path_to_wide_null, query_mf_video_crop, secs_to_hns, unpack_u64, ComGuard, MfSessionGuard,
        MfVideoCrop,
    };

    let _com = ComGuard::init_mta()?;
    let _mf = MfSessionGuard::new()?;

    let mut attrs: Option<IMFAttributes> = None;
    unsafe { MFCreateAttributes(&mut attrs, 2) }
        .map_err(|e| ClipError::Editor(format!("MFCreateAttributes failed: {e}")))?;
    let attrs =
        attrs.ok_or_else(|| ClipError::Editor("MFCreateAttributes returned null".to_string()))?;
    unsafe {
        attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
        attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
    }

    let wide = path_to_wide_null(video_path);
    let reader: IMFSourceReader =
        unsafe { MFCreateSourceReaderFromURL(PCWSTR::from_raw(wide.as_ptr()), &attrs) }.map_err(
            |e| {
                ClipError::Editor(format!(
                    "MFCreateSourceReaderFromURL('{}') failed: {e}",
                    video_path.display()
                ))
            },
        )?;

    let video_stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    unsafe {
        reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
        reader.SetStreamSelection(video_stream, true)?;
    }
    let rgb_type: IMFMediaType = unsafe { MFCreateMediaType() }?;
    unsafe {
        rgb_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        rgb_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
        reader.SetCurrentMediaType(video_stream, None, &rgb_type)?;
    }

    struct Lock2DGuard<'a>(&'a IMF2DBuffer);
    impl Drop for Lock2DGuard<'_> {
        fn drop(&mut self) {
            // SAFETY: Paired 1-to-1 with a successful `Lock2D`.
            let _ = unsafe { self.0.Unlock2D() };
        }
    }

    struct BufferLockGuard<'a>(&'a IMFMediaBuffer);
    impl Drop for BufferLockGuard<'_> {
        fn drop(&mut self) {
            // SAFETY: Paired 1-to-1 with a successful `Lock`.
            let _ = unsafe { self.0.Unlock() };
        }
    }

    let decode_sample_rgba = |sample: &IMFSample,
                              coded_w: u32,
                              coded_h: u32,
                              crop: MfVideoCrop,
                              default_stride: i32|
     -> Result<Vec<u8>> {
        if crop.width == 0 || crop.height == 0 || coded_w == 0 || coded_h == 0 {
            return Err(ClipError::Editor(format!(
                "decoded MF video frame has zero dimensions (coded {coded_w}x{coded_h}, crop {}x{})",
                crop.width, crop.height
            )));
        }
        let buffer: IMFMediaBuffer = unsafe { sample.ConvertToContiguousBuffer() }?;

        if let Ok(buf2d) = buffer.cast::<IMF2DBuffer>() {
            let mut scanline0: *mut u8 = std::ptr::null_mut();
            let mut pitch: i32 = 0;
            unsafe { buf2d.Lock2D(&mut scanline0, &mut pitch) }?;
            let _unlock = Lock2DGuard(&buf2d);

            if scanline0.is_null() {
                return Err(ClipError::Editor(
                    "IMF2DBuffer::Lock2D returned null scanline pointer".to_string(),
                ));
            }
            let min_coded_row_bytes = (coded_w as usize)
                .checked_mul(4)
                .ok_or_else(|| ClipError::Editor("frame width overflow".to_string()))?;
            if (pitch.unsigned_abs() as usize) < min_coded_row_bytes {
                return Err(ClipError::Editor(format!(
                    "IMF2DBuffer::Lock2D pitch {pitch} smaller than coded row width {min_coded_row_bytes}"
                )));
            }
            let w = crop.width as usize;
            let h = crop.height as usize;
            let row_bytes = w
                .checked_mul(4)
                .ok_or_else(|| ClipError::Editor("crop width overflow".to_string()))?;
            let x_byte_off = (crop.offset_x as usize)
                .checked_mul(4)
                .ok_or_else(|| ClipError::Editor("crop offset overflow".to_string()))?;

            let mut out = vec![0u8; row_bytes * h];
            for y in 0..h {
                // SAFETY: `IMF2DBuffer::Lock2D` succeeded, `scanline0` is non-null,
                // `|pitch| >= coded_w * 4`, and `crop` is clamped inside `(coded_w, coded_h)`.
                let row_ptr = unsafe {
                    scanline0
                        .offset(((crop.offset_y as usize + y) as isize) * (pitch as isize))
                        .add(x_byte_off)
                };
                let src_row = unsafe { std::slice::from_raw_parts(row_ptr, row_bytes) };
                let dst_row = &mut out[y * row_bytes..(y + 1) * row_bytes];
                for (s, d) in src_row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
                {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = 255;
                }
            }
            Ok(out)
        } else {
            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut current_len: u32 = 0;
            unsafe { buffer.Lock(&mut ptr, None, Some(&mut current_len)) }?;
            let _unlock = BufferLockGuard(&buffer);

            if ptr.is_null() {
                return Err(ClipError::Editor(
                    "IMFMediaBuffer::Lock returned null pointer".to_string(),
                ));
            }
            // SAFETY: `IMFMediaBuffer::Lock` succeeded with non-null `ptr` and `current_len` bytes.
            let slice = unsafe { std::slice::from_raw_parts(ptr, current_len as usize) };
            let full = bgrx_to_rgba_top_down(slice, coded_w, coded_h, default_stride)?;
            if crop.offset_x == 0
                && crop.offset_y == 0
                && crop.width == coded_w
                && crop.height == coded_h
            {
                return Ok(full);
            }
            let src_row_bytes = coded_w as usize * 4;
            let dst_row_bytes = crop.width as usize * 4;
            let x_off = crop.offset_x as usize * 4;
            let mut out = vec![0u8; dst_row_bytes * crop.height as usize];
            for y in 0..crop.height as usize {
                let src_start = (crop.offset_y as usize + y) * src_row_bytes + x_off;
                out[y * dst_row_bytes..(y + 1) * dst_row_bytes]
                    .copy_from_slice(&full[src_start..src_start + dst_row_bytes]);
            }
            Ok(out)
        }
    };

    let mf_ts_offset_hns = crate::demux::video_elst_media_start_hns(video_path);

    let decode_at = |seek_secs: f64| -> Result<Option<(u32, u32, Vec<u8>)>> {
        let target_hns = secs_to_hns(seek_secs);
        let mf_target_hns = target_hns.saturating_add(mf_ts_offset_hns);
        let seek_pos = PROPVARIANT::from(mf_target_hns);
        let _ = unsafe { reader.SetCurrentPosition(&GUID::zeroed(), &seek_pos) };

        let mut cur_type = unsafe { reader.GetCurrentMediaType(video_stream) }?;
        let (mut coded_w, mut coded_h) =
            unpack_u64(unsafe { cur_type.GetUINT64(&MF_MT_FRAME_SIZE) }?);
        let mut crop = query_mf_video_crop(&cur_type, coded_w, coded_h);
        let mut default_stride = unsafe { cur_type.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
            .map(|v| v as i32)
            .unwrap_or((coded_w * 4) as i32);

        // `SetCurrentPosition` snaps to the nearest preceding keyframe; advance within the
        // GOP until `timeline_ts_hns >= target_hns`. Keep a generous bound (1800 frames = 30s @ 60fps)
        // so long-GOP clips still land on the exact requested frame instead of stopping early.
        const MAX_GOP_ADVANCE_FRAMES: usize = 1800;
        // 0.5 µs rounding tolerance prevents IEEE-754 float timestamps from skipping an exact frame.
        const TS_EPSILON_HNS: i64 = 5;
        let mut chosen_sample: Option<IMFSample> = None;
        let mut eff_offset_hns = mf_ts_offset_hns;
        let mut checked_offset = eff_offset_hns == 0;

        for _ in 0..MAX_GOP_ADVANCE_FRAMES {
            let mut flags = 0u32;
            let mut sample_ts_hns = 0i64;
            let mut sample: Option<IMFSample> = None;
            unsafe {
                reader.ReadSample(
                    video_stream,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut sample_ts_hns),
                    Some(&mut sample),
                )
            }?;

            if (flags & MF_SOURCE_READERF_ERROR.0 as u32) != 0 {
                return Err(ClipError::Editor(
                    "IMFSourceReader reported a decode error while seeking frame".to_string(),
                ));
            }

            if (flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32) != 0 {
                cur_type = unsafe { reader.GetCurrentMediaType(video_stream) }?;
                let dims = unpack_u64(unsafe { cur_type.GetUINT64(&MF_MT_FRAME_SIZE) }?);
                coded_w = dims.0;
                coded_h = dims.1;
                crop = query_mf_video_crop(&cur_type, coded_w, coded_h);
                default_stride = unsafe { cur_type.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
                    .map(|v| v as i32)
                    .unwrap_or((coded_w * 4) as i32);
            }

            if let Some(s) = sample {
                if !checked_offset {
                    checked_offset = true;
                    if sample_ts_hns + TS_EPSILON_HNS < eff_offset_hns {
                        eff_offset_hns = 0;
                    }
                }
                let timeline_ts_hns = sample_ts_hns.saturating_sub(eff_offset_hns).max(0);
                chosen_sample = Some(s);
                if target_hns == 0 || timeline_ts_hns + TS_EPSILON_HNS >= target_hns {
                    break;
                }
            }

            if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
                break;
            }
        }

        match chosen_sample {
            Some(sample) => {
                let rgba = decode_sample_rgba(&sample, coded_w, coded_h, crop, default_stride)?;
                Ok(Some((crop.width, crop.height, rgba)))
            }
            None => Ok(None),
        }
    };

    let decoded = match decode_at(timestamp_secs)? {
        Some(frame) => frame,
        None if timestamp_secs > 0.0 => {
            // If `SetCurrentPosition` landed past the final frame near EOF, walk backward
            // incrementally so we return the actual final frame rather than jumping to 0.0.
            let mut found = None;
            for back in [0.10, 0.35, 1.0, 2.5] {
                let retry_ts = (timestamp_secs - back).max(0.0);
                if let Some(frame) = decode_at(retry_ts)? {
                    found = Some(frame);
                    break;
                }
                if retry_ts == 0.0 {
                    break;
                }
            }
            match found {
                Some(frame) => frame,
                None => decode_at(0.0)?.ok_or_else(|| {
                    ClipError::Editor(format!(
                        "no decodable video frames found in '{}'",
                        video_path.display()
                    ))
                })?,
            }
        }
        None => {
            return Err(ClipError::Editor(format!(
                "no decodable video frames found in '{}'",
                video_path.display()
            )));
        }
    };

    let (width, height, rgba) = decoded;
    let Some(max_width) = max_width else {
        return Ok(PreviewFrame {
            width,
            height,
            rgba,
        });
    };
    if width <= max_width {
        return Ok(PreviewFrame {
            width,
            height,
            rgba,
        });
    }

    let img = RgbaImage::from_raw(width, height, rgba).ok_or_else(|| {
        ClipError::Editor("failed to wrap decoded MF RGBA frame for resize".to_string())
    })?;
    let target_w = max_width.max(2) & !1;
    let target_h =
        (((f64::from(height) * f64::from(target_w)) / f64::from(width)).round() as u32).max(2) & !1;
    let resized = resize(&img, target_w, target_h, FilterType::Triangle);

    Ok(PreviewFrame {
        width: resized.width(),
        height: resized.height(),
        rgba: resized.into_raw(),
    })
}

// ============================================================================
// Single-Frame Seek Extractor (`ffmpeg` -> `image`; used on non-Windows & WebM)
// ============================================================================

fn extract_preview_ffmpeg(
    video_path: &Path,
    timestamp_secs: f64,
    max_width: Option<u32>,
) -> Result<PreviewFrame> {
    use std::process::Command;

    let ffmpeg = cliprs_common::find_ffmpeg().ok_or_else(|| {
        ClipError::Editor(
            "ffmpeg not found in CLIPRS_FFMPEG, app bundle, PATH, or Homebrew directories"
                .to_string(),
        )
    })?;

    let run_decode = |seek_secs: Option<f64>, sseof_secs: Option<f64>| -> Result<Vec<u8>> {
        let mut cmd = Command::new(&ffmpeg);
        cliprs_common::force_english_locale(&mut cmd);
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd.args(["-v", "error"]);
        if let Some(eof_back) = sseof_secs {
            cmd.arg("-sseof").arg(format!("-{eof_back:.6}"));
        } else if let Some(seek) = seek_secs {
            cmd.arg("-ss").arg(format!("{seek:.6}"));
        }
        cmd.arg("-i").arg(video_path);
        // When recovering a near-EOF seek via `-sseof`, `-update 1` concatenates every frame
        // into stdout pipes (so PNG decoders read the FIRST frame at `-sseof` instead of the
        // LAST). Reversing the short trailing slice and taking `-frames:v 1` emits the exact
        // final frame cleanly over `pipe:1` with zero temporary files.
        let vf = match (sseof_secs.is_some(), max_width) {
            (true, Some(max_w)) => Some(format!("reverse,scale='min({max_w},iw)':-2")),
            (true, None) => Some("reverse".to_string()),
            (false, Some(max_w)) => Some(format!("scale='min({max_w},iw)':-2")),
            (false, None) => None,
        };
        cmd.args(["-frames:v", "1"]);
        if let Some(filter) = vf {
            cmd.args(["-vf", &filter]);
        }
        let output = cmd
            .args(["-f", "image2pipe", "-vcodec", "png", "pipe:1"])
            .output()
            .map_err(|e| {
                ClipError::Editor(format!(
                    "failed to spawn ffmpeg for thumbnail extraction: {e}"
                ))
            })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(ClipError::Editor(format!(
                "ffmpeg thumbnail extraction failed ({}): {}",
                output.status,
                stderr.trim()
            )));
        }
        Ok(output.stdout)
    };

    let mut png_bytes = run_decode(Some(timestamp_secs), None)?;
    if png_bytes.is_empty() && timestamp_secs > 0.0 {
        // When seeking near or past the final frame timestamp, `-ss` yields 0 frames;
        // extract the actual final frame via `-sseof` instead of jumping back to frame 0.
        for back in [0.25, 1.0, 2.5] {
            png_bytes = run_decode(None, Some(back))?;
            if !png_bytes.is_empty() {
                break;
            }
        }
    }
    if png_bytes.is_empty() && timestamp_secs > 0.0 {
        png_bytes = run_decode(Some(0.0), None)?;
    }
    if png_bytes.is_empty() {
        return Err(ClipError::Editor(format!(
            "ffmpeg produced zero frame bytes when probing '{}'",
            video_path.display()
        )));
    }

    let rgba_img = image::load_from_memory_with_format(&png_bytes, ImageFormat::Png)
        .map_err(|e| ClipError::Editor(format!("failed to decode preview PNG bytes: {e}")))?
        .to_rgba8();

    Ok(PreviewFrame {
        width: rgba_img.width(),
        height: rgba_img.height(),
        rgba: rgba_img.into_raw(),
    })
}
