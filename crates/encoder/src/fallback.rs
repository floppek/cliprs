//! Zero-dependency pure-Rust H.264 Constrained Baseline (`I_PCM`) fallback encoder.
//!
//! Generates ITU-T H.264 compliant Annex-B bitstreams (`SPS`, `PPS`, and `I_PCM` IDR /
//! non-IDR intra slices) directly from BGRA8 frames with zero external binaries or DLLs.
//! Used as an automatic fallback when `ffmpeg` is unavailable on non-Windows hosts or
//! in minimal CI environments, and provides CPU BGRA scaling / NV12 conversion helpers.

use bytes::{BufMut, Bytes, BytesMut};
use cliprs_common::{
    CapturedFrame, ClipError, EncodedVideoPacket, EncoderConfig, FramePayload, ResolutionPreset,
    Result, VideoCodec, VideoEncoder,
};

use crate::nal::ANNEX_B_START_CODE_4;

/// Pure-Rust H.264 Constrained Baseline `I_PCM` video encoder.
///
/// Emits decodable H.264 Annex-B packets with forced IDR keyframes every
/// `config.keyframe_interval_secs` seconds (and immediately on [`VideoEncoder::request_keyframe`]).
pub struct PureRustH264Encoder {
    initialized: bool,
    width: u32,
    height: u32,
    fps: u32,
    keyframe_interval_us: i64,
    frame_duration_us: u64,
    codec_config: Option<Bytes>,
    force_next_keyframe: bool,
    last_keyframe_pts_us: Option<i64>,
    last_emitted_pts_us: Option<i64>,
    idr_pic_id: u32,
    next_frame_num: u32,
}

impl PureRustH264Encoder {
    /// Construct an uninitialized pure-Rust H.264 fallback encoder.
    pub fn new() -> Self {
        Self {
            initialized: false,
            width: 0,
            height: 0,
            fps: 60,
            keyframe_interval_us: 2_000_000,
            frame_duration_us: 16_666,
            codec_config: None,
            force_next_keyframe: true,
            last_keyframe_pts_us: None,
            last_emitted_pts_us: None,
            idr_pic_id: 0,
            next_frame_num: 0,
        }
    }

    fn normalize_pts(&mut self, raw_pts_us: i64) -> i64 {
        let pts = match self.last_emitted_pts_us {
            Some(prev) if raw_pts_us <= prev => prev.saturating_add(1),
            _ => raw_pts_us,
        };
        self.last_emitted_pts_us = Some(pts);
        pts
    }
}

impl Default for PureRustH264Encoder {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoEncoder for PureRustH264Encoder {
    fn name(&self) -> &str {
        "pure-rust-h264"
    }

    fn codec(&self) -> VideoCodec {
        VideoCodec::H264
    }

    fn is_hardware(&self) -> bool {
        false
    }

    fn init(&mut self, width: u32, height: u32, fps: u32, config: &EncoderConfig) -> Result<()> {
        config.validate()?;
        if config.codec != VideoCodec::H264 {
            return Err(ClipError::Encoder(format!(
                "pure-rust-h264 fallback encoder only supports H.264, got {}",
                config.codec
            )));
        }
        if width < 2 || height < 2 {
            return Err(ClipError::InvalidArgument(format!(
                "encoder dimensions must be >= 2x2, got {width}x{height}"
            )));
        }
        if fps == 0 {
            return Err(ClipError::InvalidArgument("fps must be >= 1".to_string()));
        }

        let (even_w, even_h) = ResolutionPreset::Source.resolve(width, height);
        self.width = even_w;
        self.height = even_h;
        self.fps = fps;
        self.keyframe_interval_us = i64::from(config.keyframe_interval_secs) * 1_000_000;
        self.frame_duration_us = (1_000_000u64 / u64::from(fps)).max(1);

        let sps_nal = build_h264_sps_nal(even_w, even_h, fps);
        let pps_nal = build_h264_pps_nal();
        let mut cfg_buf = BytesMut::with_capacity(8 + sps_nal.len() + pps_nal.len());
        cfg_buf.put_slice(&ANNEX_B_START_CODE_4);
        cfg_buf.put_slice(&sps_nal);
        cfg_buf.put_slice(&ANNEX_B_START_CODE_4);
        cfg_buf.put_slice(&pps_nal);
        self.codec_config = Some(cfg_buf.freeze());

        self.force_next_keyframe = true;
        self.last_keyframe_pts_us = None;
        self.last_emitted_pts_us = None;
        self.idr_pic_id = 0;
        self.next_frame_num = 0;
        self.initialized = true;
        Ok(())
    }

    fn encode(&mut self, frame: &CapturedFrame) -> Result<Vec<EncodedVideoPacket>> {
        if !self.initialized {
            return Err(ClipError::Encoder(
                "pure-rust-h264 encoder used before init()".to_string(),
            ));
        }
        if frame.width == 0 || frame.height == 0 {
            return Err(ClipError::InvalidArgument(format!(
                "frame dimensions must be non-zero, got {}x{}",
                frame.width, frame.height
            )));
        }

        let (bgra_owned, stride) = match &frame.payload {
            FramePayload::CpuBgra { stride, data } => {
                let min_stride = frame.width.saturating_mul(4);
                if *stride < min_stride {
                    return Err(ClipError::InvalidArgument(format!(
                        "BGRA stride {stride} is smaller than width * 4 ({min_stride})"
                    )));
                }
                let required = (*stride as usize).saturating_mul(frame.height as usize);
                if data.len() < required {
                    return Err(ClipError::InvalidArgument(format!(
                        "BGRA buffer length {} is smaller than stride * height ({required})",
                        data.len()
                    )));
                }
                if frame.width == self.width && frame.height == self.height {
                    (None, *stride)
                } else {
                    let scaled = scale_bgra_nearest(
                        data,
                        *stride,
                        frame.width,
                        frame.height,
                        self.width,
                        self.height,
                    );
                    (Some(scaled), self.width * 4)
                }
            }
            #[cfg(target_os = "windows")]
            FramePayload::D3D11Texture(_) => {
                return Err(ClipError::Encoder(
                    "pure-rust-h264 fallback encoder requires CpuBgra frames".to_string(),
                ));
            }
        };

        let pixels: &[u8] = match (&bgra_owned, &frame.payload) {
            (Some(buf), _) => buf.as_slice(),
            (None, FramePayload::CpuBgra { data, .. }) => data.as_ref(),
            #[cfg(target_os = "windows")]
            (None, FramePayload::D3D11Texture(_)) => unreachable!(),
        };

        let pts_us = self.normalize_pts(frame.timestamp_us);
        let interval_elapsed = self
            .last_keyframe_pts_us
            .is_none_or(|last_kf| pts_us.saturating_sub(last_kf) >= self.keyframe_interval_us);
        let is_keyframe = self.force_next_keyframe || interval_elapsed;

        let slice_nal = if is_keyframe {
            let idr_id = self.idr_pic_id;
            self.idr_pic_id = (self.idr_pic_id + 1) & 1;
            self.next_frame_num = 1;
            self.force_next_keyframe = false;
            self.last_keyframe_pts_us = Some(pts_us);
            encode_ipcm_slice_nal(pixels, stride, self.width, self.height, true, 0, idr_id)
        } else {
            let fnum = self.next_frame_num & 0x0F;
            self.next_frame_num = (self.next_frame_num + 1) & 0x0F;
            encode_ipcm_slice_nal(pixels, stride, self.width, self.height, false, fnum, 0)
        };

        let codec_config = if is_keyframe {
            self.codec_config.clone()
        } else {
            None
        };

        let extra_len = codec_config.as_ref().map_or(0, Bytes::len);
        let mut packet_data = BytesMut::with_capacity(extra_len + 4 + slice_nal.len());
        if let Some(cfg) = &codec_config {
            packet_data.put_slice(cfg);
        }
        packet_data.put_slice(&ANNEX_B_START_CODE_4);
        packet_data.put_slice(&slice_nal);

        Ok(vec![EncodedVideoPacket {
            pts_us,
            dts_us: pts_us,
            duration_us: self.frame_duration_us,
            is_keyframe,
            codec: VideoCodec::H264,
            width: self.width,
            height: self.height,
            data: packet_data.freeze(),
            codec_config,
        }])
    }

    fn flush(&mut self) -> Result<Vec<EncodedVideoPacket>> {
        // Every frame is emitted synchronously with zero lookahead buffering.
        Ok(Vec::new())
    }

    fn request_keyframe(&mut self) -> Result<()> {
        self.force_next_keyframe = true;
        Ok(())
    }

    fn codec_config(&self) -> Option<Bytes> {
        self.codec_config.clone()
    }
}

/// Nearest-neighbor BGRA8888 resizer / tightly-packed row extractor.
///
/// Produces a tightly packed `dst_w * dst_h * 4` BGRA buffer.
pub fn scale_bgra_nearest(
    src: &[u8],
    src_stride: u32,
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Vec<u8> {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return Vec::new();
    }
    let dst_row_bytes = (dst_w as usize) * 4;
    let mut dst = vec![0u8; dst_row_bytes * (dst_h as usize)];
    let src_stride = src_stride as usize;

    if src_w == dst_w && src_h == dst_h {
        for y in 0..(dst_h as usize) {
            let src_off = y * src_stride;
            let dst_off = y * dst_row_bytes;
            dst[dst_off..dst_off + dst_row_bytes]
                .copy_from_slice(&src[src_off..src_off + dst_row_bytes]);
        }
        return dst;
    }

    for dy in 0..(dst_h as usize) {
        let sy = ((dy * (src_h as usize)) / (dst_h as usize)).min((src_h as usize) - 1);
        let src_row = sy * src_stride;
        let dst_row = dy * dst_row_bytes;
        for dx in 0..(dst_w as usize) {
            let sx = ((dx * (src_w as usize)) / (dst_w as usize)).min((src_w as usize) - 1);
            let s = src_row + sx * 4;
            let d = dst_row + dx * 4;
            dst[d..d + 4].copy_from_slice(&src[s..s + 4]);
        }
    }

    dst
}

/// Convert a BGRA8888 buffer into tightly packed NV12 (limited-range BT.709: Y plane + interleaved UV plane).
///
/// `width` and `height` must be even. Output length is `width * height * 3 / 2`.
pub fn bgra_to_nv12(bgra: &[u8], stride: u32, width: u32, height: u32) -> Vec<u8> {
    if width < 2 || height < 2 {
        return Vec::new();
    }
    let w = (width & !1) as usize;
    let h = (height & !1) as usize;
    let mut nv12 = vec![0u8; w * h * 3 / 2];
    bgra_to_nv12_into_slice(bgra, stride, width, height, &mut nv12);
    nv12
}

/// Single-pass BGRA8888 -> NV12 converter writing directly into a caller-supplied slice.
///
/// Reads each 2x2 BGRA pixel block **once** (computing 4 Y luma samples and 1 averaged Cb/Cr
/// chroma pair together), avoiding a second pass over uncached/write-combined GPU staging memory
/// and avoiding per-frame heap allocations.
pub fn bgra_to_nv12_into_slice(
    bgra: &[u8],
    stride: u32,
    width: u32,
    height: u32,
    dst_nv12: &mut [u8],
) {
    if width < 2 || height < 2 {
        return;
    }
    let w = (width & !1) as usize;
    let h = (height & !1) as usize;
    let stride = stride as usize;
    let y_plane_len = w * h;
    let required = y_plane_len + y_plane_len / 2;
    debug_assert!(dst_nv12.len() >= required);
    let (y_plane, uv_plane) = dst_nv12[..required].split_at_mut(y_plane_len);
    convert_bgra_block_rows_to_nv12(bgra, stride, w, 0, h / 2, y_plane, uv_plane);
}

fn convert_bgra_block_rows_to_nv12(
    bgra: &[u8],
    stride: usize,
    w: usize,
    by_start: usize,
    row_count: usize,
    y_plane: &mut [u8],
    uv_plane: &mut [u8],
) {
    for local_by in 0..row_count {
        let by = by_start + local_by;
        let sy0 = by * 2;
        let row0 = sy0 * stride;
        let row1 = row0 + stride;
        let y_row0 = local_by * 2 * w;
        let uv_row = local_by * w;

        let src_row0 = &bgra[row0..row0 + w * 4];
        let src_row1 = &bgra[row1..row1 + w * 4];
        let (dst_y0, dst_y1) = y_plane[y_row0..y_row0 + w * 2].split_at_mut(w);
        let dst_uv = &mut uv_plane[uv_row..uv_row + w];

        for bx in 0..(w / 2) {
            let sx = bx * 2;
            let p = sx * 4;

            let b00 = i32::from(src_row0[p]);
            let g00 = i32::from(src_row0[p + 1]);
            let r00 = i32::from(src_row0[p + 2]);
            let b01 = i32::from(src_row0[p + 4]);
            let g01 = i32::from(src_row0[p + 5]);
            let r01 = i32::from(src_row0[p + 6]);

            let b10 = i32::from(src_row1[p]);
            let g10 = i32::from(src_row1[p + 1]);
            let r10 = i32::from(src_row1[p + 2]);
            let b11 = i32::from(src_row1[p + 4]);
            let g11 = i32::from(src_row1[p + 5]);
            let r11 = i32::from(src_row1[p + 6]);

            dst_y0[sx] = rgb_to_y_bt709(r00, g00, b00);
            dst_y0[sx + 1] = rgb_to_y_bt709(r01, g01, b01);
            dst_y1[sx] = rgb_to_y_bt709(r10, g10, b10);
            dst_y1[sx + 1] = rgb_to_y_bt709(r11, g11, b11);

            let b = (b00 + b01 + b10 + b11 + 2) >> 2;
            let g = (g00 + g01 + g10 + g11 + 2) >> 2;
            let r = (r00 + r01 + r10 + r11 + 2) >> 2;
            let (cb, cr) = rgb_to_cbcr_bt709(r, g, b);
            dst_uv[sx] = cb;
            dst_uv[sx + 1] = cr;
        }
    }
}

/// Fused single-pass nearest-neighbor scale + BGRA8888 -> NV12 conversion writing directly into
/// `dst_nv12` with zero intermediate heap allocation.
pub fn bgra_scale_to_nv12_into_slice(
    bgra: &[u8],
    stride: u32,
    src_width: u32,
    src_height: u32,
    dst_width: u32,
    dst_height: u32,
    dst_nv12: &mut [u8],
) {
    if dst_width < 2 || dst_height < 2 || src_width == 0 || src_height == 0 {
        return;
    }
    let w = (dst_width & !1) as usize;
    let h = (dst_height & !1) as usize;
    let sw = src_width as usize;
    let sh = src_height as usize;
    let stride = stride as usize;
    let y_plane_len = w * h;
    let required = y_plane_len + y_plane_len / 2;
    debug_assert!(dst_nv12.len() >= required);
    let (y_plane, uv_plane) = dst_nv12[..required].split_at_mut(y_plane_len);

    // Precompute horizontal source pixel byte offsets (saves per-pixel integer division).
    let x_map: Vec<usize> = (0..w).map(|x| ((x * sw) / w) * 4).collect();

    for by in 0..(h / 2) {
        let dy0 = by * 2;
        let dy1 = dy0 + 1;
        let row0 = ((dy0 * sh) / h) * stride;
        let row1 = ((dy1 * sh) / h) * stride;
        let y_row0 = dy0 * w;
        let uv_row = by * w;

        let src_row0 = &bgra[row0..row0 + sw * 4];
        let src_row1 = &bgra[row1..row1 + sw * 4];
        let (dst_y0, dst_y1) = y_plane[y_row0..y_row0 + w * 2].split_at_mut(w);
        let dst_uv = &mut uv_plane[uv_row..uv_row + w];

        for bx in 0..(w / 2) {
            let sx = bx * 2;
            let px0 = x_map[sx];
            let px1 = x_map[sx + 1];

            let b00 = i32::from(src_row0[px0]);
            let g00 = i32::from(src_row0[px0 + 1]);
            let r00 = i32::from(src_row0[px0 + 2]);
            let b01 = i32::from(src_row0[px1]);
            let g01 = i32::from(src_row0[px1 + 1]);
            let r01 = i32::from(src_row0[px1 + 2]);

            let b10 = i32::from(src_row1[px0]);
            let g10 = i32::from(src_row1[px0 + 1]);
            let r10 = i32::from(src_row1[px0 + 2]);
            let b11 = i32::from(src_row1[px1]);
            let g11 = i32::from(src_row1[px1 + 1]);
            let r11 = i32::from(src_row1[px1 + 2]);

            dst_y0[sx] = rgb_to_y_bt709(r00, g00, b00);
            dst_y0[sx + 1] = rgb_to_y_bt709(r01, g01, b01);
            dst_y1[sx] = rgb_to_y_bt709(r10, g10, b10);
            dst_y1[sx + 1] = rgb_to_y_bt709(r11, g11, b11);

            let b = (b00 + b01 + b10 + b11 + 2) >> 2;
            let g = (g00 + g01 + g10 + g11 + 2) >> 2;
            let r = (r00 + r01 + r10 + r11 + 2) >> 2;
            let (cb, cr) = rgb_to_cbcr_bt709(r, g, b);
            dst_uv[sx] = cb;
            dst_uv[sx + 1] = cr;
        }
    }
}

#[inline]
fn rgb_to_y_bt709(r: i32, g: i32, b: i32) -> u8 {
    let y = ((47 * r + 157 * g + 16 * b + 128) >> 8) + 16;
    y.clamp(16, 235) as u8
}

#[inline]
fn rgb_to_cbcr_bt709(r: i32, g: i32, b: i32) -> (u8, u8) {
    // Exact zero-sum BT.709 limited-range chroma coefficients (-26 - 86 + 112 = 0, 112 - 102 - 10 = 0).
    let cb = ((-26 * r - 86 * g + 112 * b + 128) >> 8) + 128;
    let cr = ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
    (cb.clamp(16, 240) as u8, cr.clamp(16, 240) as u8)
}

/// MSB-first H.264 RBSP bit writer.
struct BitWriter {
    buf: Vec<u8>,
    cur_byte: u8,
    bit_pos: u8,
}

impl BitWriter {
    fn with_capacity(bytes: usize) -> Self {
        Self {
            buf: Vec::with_capacity(bytes),
            cur_byte: 0,
            bit_pos: 0,
        }
    }

    #[inline]
    fn write_bit(&mut self, bit: u8) {
        self.cur_byte = (self.cur_byte << 1) | (bit & 1);
        self.bit_pos += 1;
        if self.bit_pos == 8 {
            self.buf.push(self.cur_byte);
            self.cur_byte = 0;
            self.bit_pos = 0;
        }
    }

    #[inline]
    fn write_bits(&mut self, value: u32, count: u8) {
        for shift in (0..count).rev() {
            self.write_bit(((value >> shift) & 1) as u8);
        }
    }

    #[inline]
    fn write_ue(&mut self, value: u32) {
        let code = value.saturating_add(1);
        let bits = (32 - code.leading_zeros()) as u8;
        for _ in 0..(bits - 1) {
            self.write_bit(0);
        }
        self.write_bits(code, bits);
    }

    #[inline]
    fn write_se(&mut self, value: i32) {
        let mapped = if value <= 0 {
            value.unsigned_abs().saturating_mul(2)
        } else {
            (value as u32).saturating_mul(2).saturating_sub(1)
        };
        self.write_ue(mapped);
    }

    #[inline]
    fn align_zero(&mut self) {
        while self.bit_pos != 0 {
            self.write_bit(0);
        }
    }

    #[inline]
    fn write_aligned_bytes(&mut self, bytes: &[u8]) {
        debug_assert_eq!(self.bit_pos, 0);
        self.buf.extend_from_slice(bytes);
    }

    fn finish_rbsp(mut self) -> Vec<u8> {
        // rbsp_trailing_bits(): rbsp_stop_one_bit followed by alignment zeros.
        self.write_bit(1);
        self.align_zero();
        self.buf
    }
}

/// Apply ITU-T H.264 emulation prevention (`00 00 00..=03` -> `00 00 03 00..=03`)
/// after prepending the 1-byte NAL header.
fn rbsp_to_nal(nal_header: u8, rbsp: &[u8]) -> Vec<u8> {
    let mut nal = Vec::with_capacity(1 + rbsp.len() + rbsp.len() / 64);
    nal.push(nal_header);

    let mut zero_count = 0u8;
    for &byte in rbsp {
        if zero_count == 2 && byte <= 0x03 {
            nal.push(0x03);
            zero_count = 0;
        }
        nal.push(byte);
        if byte == 0x00 {
            zero_count = zero_count.saturating_add(1).min(2);
        } else {
            zero_count = 0;
        }
    }

    nal
}

/// Build an ITU-T H.264 Constrained Baseline SPS NAL unit (without start code).
fn build_h264_sps_nal(width: u32, height: u32, fps: u32) -> Vec<u8> {
    let mb_w = width.div_ceil(16);
    let mb_h = height.div_ceil(16);
    let mbs = mb_w * mb_h;
    let level_idc: u32 = if mbs <= 1_620 {
        30
    } else if mbs <= 3_600 {
        31
    } else if mbs <= 8_192 {
        42
    } else {
        51
    };

    let mut w = BitWriter::with_capacity(64);
    w.write_bits(66, 8); // profile_idc = Constrained Baseline (66)
    w.write_bits(0xC0, 8); // constraint_set0_flag=1, constraint_set1_flag=1
    w.write_bits(level_idc, 8); // level_idc
    w.write_ue(0); // seq_parameter_set_id
    w.write_ue(0); // log2_max_frame_num_minus4 => MaxFrameNum = 16
    w.write_ue(2); // pic_order_cnt_type = 2
    w.write_ue(1); // max_num_ref_frames = 1
    w.write_bit(0); // gaps_in_frame_num_value_allowed_flag
    w.write_ue(mb_w - 1); // pic_width_in_mbs_minus1
    w.write_ue(mb_h - 1); // pic_height_in_map_units_minus1
    w.write_bit(1); // frame_mbs_only_flag
    w.write_bit(0); // direct_8x8_inference_flag

    let crop_right = (mb_w * 16) - width;
    let crop_bottom = (mb_h * 16) - height;
    if crop_right > 0 || crop_bottom > 0 {
        w.write_bit(1); // frame_cropping_flag
        w.write_ue(0); // left
        w.write_ue(crop_right / 2); // right (CropUnitX = 2 for 4:2:0)
        w.write_ue(0); // top
        w.write_ue(crop_bottom / 2); // bottom (CropUnitY = 2 for 4:2:0)
    } else {
        w.write_bit(0);
    }

    // Minimal VUI with BT.709 colorimetry and timing info.
    w.write_bit(1); // vui_parameters_present_flag
    w.write_bit(0); // aspect_ratio_info_present_flag
    w.write_bit(0); // overscan_info_present_flag
    w.write_bit(1); // video_signal_type_present_flag
    w.write_bits(5, 3); // video_format = unspecified
    w.write_bit(0); // video_full_range_flag = limited range
    w.write_bit(1); // colour_description_present_flag
    w.write_bits(1, 8); // colour_primaries = BT.709
    w.write_bits(1, 8); // transfer_characteristics = BT.709
    w.write_bits(1, 8); // matrix_coefficients = BT.709
    w.write_bit(0); // chroma_loc_info_present_flag
    w.write_bit(1); // timing_info_present_flag
    w.write_bits(1, 32); // num_units_in_tick
    w.write_bits(fps.saturating_mul(2), 32); // time_scale = 2 * fps
    w.write_bit(1); // fixed_frame_rate_flag
    w.write_bit(0); // nal_hrd_parameters_present_flag
    w.write_bit(0); // vcl_hrd_parameters_present_flag
    w.write_bit(0); // pic_struct_present_flag
    w.write_bit(0); // bitstream_restriction_flag

    let rbsp = w.finish_rbsp();
    rbsp_to_nal(0x67, &rbsp)
}

/// Build an ITU-T H.264 Constrained Baseline PPS NAL unit (without start code).
fn build_h264_pps_nal() -> Vec<u8> {
    let mut w = BitWriter::with_capacity(16);
    w.write_ue(0); // pic_parameter_set_id
    w.write_ue(0); // seq_parameter_set_id
    w.write_bit(0); // entropy_coding_mode_flag = CAVLC
    w.write_bit(0); // bottom_field_pic_order_in_frame_present_flag
    w.write_ue(0); // num_slice_groups_minus1
    w.write_ue(0); // num_ref_idx_l0_default_active_minus1
    w.write_ue(0); // num_ref_idx_l1_default_active_minus1
    w.write_bit(0); // weighted_pred_flag
    w.write_bits(0, 2); // weighted_bipred_idc
    w.write_se(0); // pic_init_qp_minus26
    w.write_se(0); // pic_init_qs_minus26
    w.write_se(0); // chroma_qp_index_offset
    w.write_bit(0); // deblocking_filter_control_present_flag
    w.write_bit(0); // constrained_intra_pred_flag
    w.write_bit(0); // redundant_pic_cnt_present_flag

    let rbsp = w.finish_rbsp();
    rbsp_to_nal(0x68, &rbsp)
}

/// Encode a full BGRA8888 frame as an H.264 `I_PCM` intra slice NAL unit (without start code).
fn encode_ipcm_slice_nal(
    bgra: &[u8],
    stride: u32,
    width: u32,
    height: u32,
    is_idr: bool,
    frame_num: u32,
    idr_pic_id: u32,
) -> Vec<u8> {
    let mb_w = width.div_ceil(16) as usize;
    let mb_h = height.div_ceil(16) as usize;
    let stride = stride as usize;
    let w_max = (width as usize) - 1;
    let h_max = (height as usize) - 1;

    // Each I_PCM macroblock uses ~386 bytes (256 Y + 64 Cb + 64 Cr + ~2 bytes header/align).
    let mut w = BitWriter::with_capacity(mb_w * mb_h * 388 + 32);

    // Slice header (ITU-T H.264 7.3.3)
    w.write_ue(0); // first_mb_in_slice
    w.write_ue(7); // slice_type = I (all slices in picture are I)
    w.write_ue(0); // pic_parameter_set_id
    w.write_bits(frame_num & 0x0F, 4); // frame_num (log2_max_frame_num_minus4 = 0)
    if is_idr {
        w.write_ue(idr_pic_id); // idr_pic_id
                                // dec_ref_pic_marking() for IDR:
        w.write_bit(0); // no_output_of_prior_pics_flag
        w.write_bit(0); // long_term_reference_flag
    } else {
        // dec_ref_pic_marking() for non-IDR reference picture:
        w.write_bit(0); // adaptive_ref_pic_marking_mode_flag = sliding window
    }
    w.write_se(0); // slice_qp_delta

    let mut y_block = [0u8; 256];
    let mut cb_block = [0u8; 64];
    let mut cr_block = [0u8; 64];

    for mb_y in 0..mb_h {
        let base_y = mb_y * 16;
        for mb_x in 0..mb_w {
            let base_x = mb_x * 16;

            // mb_type = 25 (I_PCM in an I-slice)
            w.write_ue(25);
            // pcm_alignment_zero_bit
            w.align_zero();

            // Fill 16x16 luma block.
            for dy in 0..16 {
                let py = (base_y + dy).min(h_max);
                let row_off = py * stride;
                for dx in 0..16 {
                    let px = (base_x + dx).min(w_max);
                    let off = row_off + px * 4;
                    let b = i32::from(bgra[off]);
                    let g = i32::from(bgra[off + 1]);
                    let r = i32::from(bgra[off + 2]);
                    y_block[dy * 16 + dx] = rgb_to_y_bt709(r, g, b);
                }
            }

            // Fill 8x8 Cb and Cr blocks (2x2 box filter).
            for cy in 0..8 {
                let py0 = (base_y + cy * 2).min(h_max);
                let py1 = (base_y + cy * 2 + 1).min(h_max);
                let row0 = py0 * stride;
                let row1 = py1 * stride;
                for cx in 0..8 {
                    let px0 = (base_x + cx * 2).min(w_max);
                    let px1 = (base_x + cx * 2 + 1).min(w_max);

                    let o00 = row0 + px0 * 4;
                    let o01 = row0 + px1 * 4;
                    let o10 = row1 + px0 * 4;
                    let o11 = row1 + px1 * 4;

                    let b = (i32::from(bgra[o00])
                        + i32::from(bgra[o01])
                        + i32::from(bgra[o10])
                        + i32::from(bgra[o11])
                        + 2)
                        >> 2;
                    let g = (i32::from(bgra[o00 + 1])
                        + i32::from(bgra[o01 + 1])
                        + i32::from(bgra[o10 + 1])
                        + i32::from(bgra[o11 + 1])
                        + 2)
                        >> 2;
                    let r = (i32::from(bgra[o00 + 2])
                        + i32::from(bgra[o01 + 2])
                        + i32::from(bgra[o10 + 2])
                        + i32::from(bgra[o11 + 2])
                        + 2)
                        >> 2;

                    let (cb, cr) = rgb_to_cbcr_bt709(r, g, b);
                    let idx = cy * 8 + cx;
                    cb_block[idx] = cb;
                    cr_block[idx] = cr;
                }
            }

            w.write_aligned_bytes(&y_block);
            w.write_aligned_bytes(&cb_block);
            w.write_aligned_bytes(&cr_block);
        }
    }

    let rbsp = w.finish_rbsp();
    let nal_header = if is_idr { 0x65 } else { 0x41 };
    rbsp_to_nal(nal_header, &rbsp)
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::process::{Command, Stdio};

    use super::*;
    use crate::ffmpeg_pipe::find_ffmpeg;
    use crate::nal::{contains_keyframe, extract_parameter_sets, iter_annex_b_nals};

    fn make_pattern_frame(index: u32, width: u32, height: u32, fps: u32) -> CapturedFrame {
        let stride = width * 4;
        let mut data = vec![0u8; (stride * height) as usize];
        for y in 0..height {
            for x in 0..width {
                let off = ((y * width + x) * 4) as usize;
                data[off] = ((x + index * 7) & 0xFF) as u8; // B
                data[off + 1] = ((y * 3 + index * 3) & 0xFF) as u8; // G
                data[off + 2] = (((x ^ y) + index * 11) & 0xFF) as u8; // R
                data[off + 3] = 255; // A
            }
        }
        let timestamp_us = i64::from(index) * (1_000_000 / i64::from(fps));
        CapturedFrame::from_cpu_bgra(timestamp_us, width, height, stride, Bytes::from(data))
    }

    #[test]
    fn encodes_valid_h264_annex_b_with_periodic_keyframes_and_cropping() {
        // Non-multiple-of-16 dimensions (100x68) exercise SPS frame cropping too!
        let width = 100;
        let height = 68;
        let fps = 10;
        let cfg = EncoderConfig {
            codec: VideoCodec::H264,
            keyframe_interval_secs: 1,
            ..EncoderConfig::default()
        };

        let mut enc = PureRustH264Encoder::new();
        enc.init(width, height, fps, &cfg).expect("init encoder");
        let codec_cfg = enc.codec_config().expect("SPS+PPS available after init");
        assert!(extract_parameter_sets(VideoCodec::H264, &codec_cfg).is_some());

        let mut raw_stream = Vec::new();
        let mut keyframes = 0usize;
        let mut prev_pts = -1i64;

        // Encode 25 frames (2.5 seconds @ 10 fps => frames 0, 10, 20 are IDR, plus wraparound > 16)
        for i in 0..25u32 {
            let frame = make_pattern_frame(i, width, height, fps);
            let packets = enc.encode(&frame).expect("encode frame");
            assert_eq!(packets.len(), 1);
            let pkt = &packets[0];

            assert!(pkt.pts_us > prev_pts, "PTS must be strictly monotonic");
            assert_eq!(pkt.pts_us, pkt.dts_us);
            assert_eq!(pkt.width, width);
            assert_eq!(pkt.height, height);
            prev_pts = pkt.pts_us;

            // Every NAL in pkt.data must have a 4-byte Annex-B start code.
            for nal in iter_annex_b_nals(&pkt.data) {
                assert_eq!(nal.start_code_len, 4);
            }

            assert_eq!(
                pkt.is_keyframe,
                contains_keyframe(VideoCodec::H264, &pkt.data)
            );
            if pkt.is_keyframe {
                keyframes += 1;
                assert!(pkt.codec_config.is_some());
            } else {
                assert!(pkt.codec_config.is_none());
            }

            raw_stream.extend_from_slice(&pkt.data);
        }

        assert_eq!(keyframes, 3, "expected IDR at t=0s, t=1s, t=2s");
        assert!(enc.flush().expect("flush").is_empty());

        // If ffmpeg is available on the host, decode the entire raw H.264 bitstream strictly!
        if let Some(ffmpeg_path) = find_ffmpeg() {
            let mut child = Command::new(ffmpeg_path)
                .args([
                    "-hide_banner",
                    "-v",
                    "error",
                    "-f",
                    "h264",
                    "-i",
                    "pipe:0",
                    "-f",
                    "null",
                    "-",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn ffmpeg decode verification");

            child
                .stdin
                .as_mut()
                .expect("stdin")
                .write_all(&raw_stream)
                .expect("write h264 stream");
            drop(child.stdin.take());

            let output = child.wait_with_output().expect("wait ffmpeg");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && stderr.trim().is_empty(),
                "ffmpeg failed to decode PureRustH264Encoder bitstream cleanly: status={:?}, stderr={stderr}",
                output.status
            );
        }
    }

    #[test]
    fn request_keyframe_forces_immediate_idr() {
        let cfg = EncoderConfig {
            keyframe_interval_secs: 5,
            ..EncoderConfig::default()
        };
        let mut enc = PureRustH264Encoder::new();
        enc.init(64, 64, 30, &cfg).expect("init");

        let p0 = enc.encode(&make_pattern_frame(0, 64, 64, 30)).expect("f0");
        assert!(p0[0].is_keyframe);

        let p1 = enc.encode(&make_pattern_frame(1, 64, 64, 30)).expect("f1");
        assert!(!p1[0].is_keyframe);

        enc.request_keyframe().expect("request_keyframe");
        let p2 = enc.encode(&make_pattern_frame(2, 64, 64, 30)).expect("f2");
        assert!(p2[0].is_keyframe);
    }

    #[test]
    fn bgra_to_nv12_produces_expected_plane_size_and_values() {
        // Pure white 4x4 BGRA frame => Y=235, Cb=128, Cr=128.
        let bgra = vec![255u8; 4 * 4 * 4];
        let nv12 = bgra_to_nv12(&bgra, 16, 4, 4);
        assert_eq!(nv12.len(), 4 * 4 * 3 / 2);
        assert!(nv12[..16].iter().all(|&y| y == 235));
        for uv in nv12[16..].as_chunks::<2>().0 {
            assert_eq!(uv[0], 128);
            assert_eq!(uv[1], 128);
        }
    }

    #[test]
    fn bgra_to_nv12_into_slice_matches_allocating_helper_at_720p() {
        let w = 1280u32;
        let h = 720u32;
        let stride = w * 4;
        let mut bgra = vec![0u8; (stride * h) as usize];
        for (i, b) in bgra.iter_mut().enumerate() {
            *b = ((i * 37) % 256) as u8;
        }

        let mut in_place = vec![0u8; (w * h * 3 / 2) as usize];
        bgra_to_nv12_into_slice(&bgra, stride, w, h, &mut in_place);
        let allocated = bgra_to_nv12(&bgra, stride, w, h);

        assert_eq!(in_place, allocated);
    }
}
