//! In-process Linux video encoder backed by `ffmpeg-next` (`libavcodec` + `libswscale`).
//!
//! Enabled on Linux with `--features ffmpeg-next` (requires system `libavcodec-dev`,
//! `libavutil-dev`, `libavformat-dev`, `libswscale-dev`, `pkg-config`, and `clang`/`libclang`).
//! Supports H.264, HEVC, and AV1 without spawning an external `ffmpeg` subprocess pipe.

use std::sync::OnceLock;

use bytes::Bytes;
use cliprs_common::{
    CapturedFrame, ClipError, EncodedVideoPacket, EncoderConfig, EncoderPreference, FramePayload,
    ResolutionPreset, Result, VideoCodec, VideoEncoder,
};
use ff::codec::{encoder, Id};
use ff::format::Pixel;
use ff::software::scaling::{context::Context as SwsContext, flag::Flags};
use ff::util::frame::video::Video as VideoFrame;
use ff::{Dictionary, Packet, Rational};
use ffmpeg_next as ff;

use crate::nal::ParameterSetCache;
use crate::{classify_encoder_vendor, EncoderDescriptor, EncoderVendor};

static FF_INIT: OnceLock<std::result::Result<(), String>> = OnceLock::new();

fn ensure_ffmpeg_init() -> Result<()> {
    let res = FF_INIT.get_or_init(|| ff::init().map_err(|e| e.to_string()));
    if let Err(err) = res {
        return Err(ClipError::Encoder(format!(
            "ffmpeg-next init failed: {err}"
        )));
    }
    Ok(())
}

fn candidate_encoder_names(codec: VideoCodec, preference: EncoderPreference) -> Vec<&'static str> {
    let all: Vec<(&'static str, bool, EncoderPreference)> = match codec {
        VideoCodec::H264 => vec![
            ("h264_nvenc", true, EncoderPreference::Nvenc),
            ("h264_qsv", true, EncoderPreference::QuickSync),
            ("libx264", false, EncoderPreference::Software),
        ],
        VideoCodec::Hevc => vec![
            ("hevc_nvenc", true, EncoderPreference::Nvenc),
            ("hevc_qsv", true, EncoderPreference::QuickSync),
            ("libx265", false, EncoderPreference::Software),
        ],
        VideoCodec::Av1 => vec![
            ("av1_nvenc", true, EncoderPreference::Nvenc),
            ("av1_qsv", true, EncoderPreference::QuickSync),
            ("libsvtav1", false, EncoderPreference::Software),
            ("libaom-av1", false, EncoderPreference::Software),
        ],
    };

    all.into_iter()
        .filter(|(_, is_hw, pref)| match preference {
            EncoderPreference::Auto => true,
            EncoderPreference::Software => !*is_hw,
            specific => *pref == specific,
        })
        .map(|(name, _, _)| name)
        .collect()
}

/// Enumerate available `ffmpeg-next` encoders for `codec` on Linux.
pub fn available_ffmpeg_next_encoders(codec: VideoCodec) -> Vec<EncoderDescriptor> {
    if ensure_ffmpeg_init().is_err() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for name in candidate_encoder_names(codec, EncoderPreference::Auto) {
        if let Some(c) = ff::encoder::find_by_name(name) {
            let is_hw = name.contains("nvenc") || name.contains("qsv") || name.contains("vaapi");
            let (vendor, preference, _) = classify_encoder_vendor(name, is_hw);
            out.push(EncoderDescriptor {
                id: format!("ffmpeg-next-{name}"),
                name: format!("{} (ffmpeg-next)", c.description()),
                codec,
                vendor,
                preference,
                is_hardware: is_hw,
            });
        }
    }
    out
}

struct ActiveEncoder {
    encoder: encoder::Video,
    scaler: SwsContext,
    yuv_frame: VideoFrame,
    bgra_frame: VideoFrame,
    input_w: u32,
    input_h: u32,
    out_w: u32,
    out_h: u32,
    frame_index: i64,
    frame_duration_us: u64,
}

/// Native Linux in-process `ffmpeg-next` video encoder supporting H.264, HEVC, and AV1.
pub struct FfmpegNextEncoder {
    id: String,
    codec: VideoCodec,
    is_hardware: bool,
    encoder_name: String,
    resolution_preset: ResolutionPreset,
    param_cache: ParameterSetCache,
    force_next_keyframe: bool,
    active: Option<ActiveEncoder>,
}

// SAFETY: `FfmpegNextEncoder` holds exclusive ownership of its libavcodec/libswscale contexts
// and all `VideoEncoder` methods require `&mut self`.
unsafe impl Send for FfmpegNextEncoder {}

impl FfmpegNextEncoder {
    /// Construct a new `ffmpeg-next` encoder for `config`.
    pub fn new(config: &EncoderConfig) -> Result<Self> {
        Self::with_resolution_preset(config, ResolutionPreset::Source)
    }

    /// Construct a new `ffmpeg-next` encoder with an optional scaling [`ResolutionPreset`].
    pub fn with_resolution_preset(
        config: &EncoderConfig,
        resolution_preset: ResolutionPreset,
    ) -> Result<Self> {
        ensure_ffmpeg_init()?;
        let mut chosen = None;
        for name in candidate_encoder_names(config.codec, config.preference) {
            if ff::encoder::find_by_name(name).is_some() {
                chosen = Some(name);
                break;
            }
        }
        let Some(name) = chosen else {
            return Err(ClipError::Encoder(format!(
                "no ffmpeg-next encoder found for codec={} preference={}",
                config.codec, config.preference
            )));
        };
        let is_hardware = name.contains("nvenc") || name.contains("qsv") || name.contains("vaapi");
        Ok(Self {
            id: format!("ffmpeg-next-{name}"),
            codec: config.codec,
            is_hardware,
            encoder_name: name.to_string(),
            resolution_preset,
            param_cache: ParameterSetCache::new(config.codec),
            force_next_keyframe: true,
            active: None,
        })
    }

    fn drain_packets(
        codec: VideoCodec,
        out_w: u32,
        out_h: u32,
        frame_duration_us: u64,
        param_cache: &mut ParameterSetCache,
        enc: &mut encoder::Video,
        out: &mut Vec<EncodedVideoPacket>,
    ) -> Result<()> {
        let mut pkt = Packet::empty();
        loop {
            match enc.receive_packet(&mut pkt) {
                Ok(()) => {
                    let Some(raw) = pkt.data() else {
                        continue;
                    };
                    if raw.is_empty() {
                        continue;
                    }
                    let data = Bytes::copy_from_slice(raw);
                    if codec != VideoCodec::Av1 {
                        let _ = param_cache.ingest(&data);
                    }
                    let is_keyframe = pkt.is_key() || crate::nal::contains_keyframe(codec, &data);
                    let pts_us = pkt
                        .pts()
                        .unwrap_or(0)
                        .saturating_mul(frame_duration_us as i64);
                    let codec_config = if is_keyframe {
                        param_cache.codec_config()
                    } else {
                        None
                    };
                    out.push(EncodedVideoPacket {
                        pts_us,
                        dts_us: pts_us,
                        duration_us: frame_duration_us,
                        is_keyframe,
                        codec,
                        width: out_w,
                        height: out_h,
                        data,
                        codec_config,
                    });
                }
                Err(ff::Error::Other { errno }) if errno == ff::error::EAGAIN => break,
                Err(ff::Error::Eof) => break,
                Err(err) => {
                    return Err(ClipError::Encoder(format!(
                        "ffmpeg-next receive_packet failed: {err}"
                    )));
                }
            }
        }
        Ok(())
    }
}

impl VideoEncoder for FfmpegNextEncoder {
    fn name(&self) -> &str {
        &self.id
    }

    fn codec(&self) -> VideoCodec {
        self.codec
    }

    fn is_hardware(&self) -> bool {
        self.is_hardware
    }

    fn init(&mut self, width: u32, height: u32, fps: u32, config: &EncoderConfig) -> Result<()> {
        config.validate()?;
        ensure_ffmpeg_init()?;

        let (out_w, out_h) = self.resolution_preset.resolve(width, height);
        let ff_codec = ff::encoder::find_by_name(&self.encoder_name).ok_or_else(|| {
            ClipError::Encoder(format!(
                "ffmpeg-next encoder '{}' is no longer available",
                self.encoder_name
            ))
        })?;
        let mut ctx = ff::codec::context::Context::new_with_codec(ff_codec)
            .encoder()
            .video()
            .map_err(|e| ClipError::Encoder(format!("ffmpeg-next encoder context failed: {e}")))?;

        let _expected_id = match self.codec {
            VideoCodec::H264 => Id::H264,
            VideoCodec::Hevc => Id::HEVC,
            VideoCodec::Av1 => Id::AV1,
        };
        ctx.set_width(out_w);
        ctx.set_height(out_h);
        ctx.set_format(Pixel::YUV420P);
        ctx.set_time_base(Rational(1, fps.max(1) as i32));
        ctx.set_frame_rate(Some(Rational(fps.max(1) as i32, 1)));
        ctx.set_bit_rate(usize::from(config.bitrate_kbps).saturating_mul(1_000));
        ctx.set_gop(fps.saturating_mul(config.keyframe_interval_secs).max(1));
        ctx.set_max_b_frames(0);

        let mut opts = Dictionary::new();
        match self.encoder_name.as_str() {
            "libx264" | "libx265" => {
                opts.set("preset", "ultrafast");
                if config.low_latency {
                    opts.set("tune", "zerolatency");
                }
            }
            "libsvtav1" => {
                opts.set("preset", "10");
            }
            "libaom-av1" => {
                opts.set("usage", "realtime");
                opts.set("cpu-used", "8");
            }
            "h264_nvenc" | "hevc_nvenc" | "av1_nvenc" => {
                opts.set("preset", "p4");
            }
            _ => {}
        }

        let encoder = ctx
            .open_as_with(ff_codec, opts)
            .map_err(|e| ClipError::Encoder(format!("ffmpeg-next open encoder failed: {e}")))?;

        let scaler = SwsContext::get(
            Pixel::BGRA,
            width,
            height,
            Pixel::YUV420P,
            out_w,
            out_h,
            Flags::BILINEAR,
        )
        .map_err(|e| ClipError::Encoder(format!("ffmpeg-next swscale init failed: {e}")))?;

        let bgra_frame = VideoFrame::new(Pixel::BGRA, width, height);
        let yuv_frame = VideoFrame::new(Pixel::YUV420P, out_w, out_h);

        self.param_cache = ParameterSetCache::new(self.codec);
        self.force_next_keyframe = true;
        self.active = Some(ActiveEncoder {
            encoder,
            scaler,
            yuv_frame,
            bgra_frame,
            input_w: width,
            input_h: height,
            out_w,
            out_h,
            frame_index: 0,
            frame_duration_us: (1_000_000u64 / u64::from(fps.max(1))).max(1),
        });
        Ok(())
    }

    fn encode(&mut self, frame: &CapturedFrame) -> Result<Vec<EncodedVideoPacket>> {
        let Some(active) = self.active.as_mut() else {
            return Err(ClipError::Encoder(
                "FfmpegNextEncoder::encode called before init()".to_string(),
            ));
        };
        let FramePayload::CpuBgra { stride, data } = &frame.payload else {
            return Err(ClipError::Encoder(
                "FfmpegNextEncoder requires CPU BGRA frame payloads".to_string(),
            ));
        };
        if frame.width != active.input_w || frame.height != active.input_h {
            active.scaler = SwsContext::get(
                Pixel::BGRA,
                frame.width,
                frame.height,
                Pixel::YUV420P,
                active.out_w,
                active.out_h,
                Flags::BILINEAR,
            )
            .map_err(|e| ClipError::Encoder(format!("ffmpeg-next swscale resize failed: {e}")))?;
            active.bgra_frame = VideoFrame::new(Pixel::BGRA, frame.width, frame.height);
            active.input_w = frame.width;
            active.input_h = frame.height;
        }

        let dst_stride = active.bgra_frame.stride(0);
        let src_stride = *stride as usize;
        let copy_w = (frame.width as usize).saturating_mul(4).min(dst_stride);
        let dst = active.bgra_frame.data_mut(0);
        for y in 0..frame.height as usize {
            let s_off = y * src_stride;
            let d_off = y * dst_stride;
            if s_off + copy_w <= data.len() && d_off + copy_w <= dst.len() {
                dst[d_off..d_off + copy_w].copy_from_slice(&data[s_off..s_off + copy_w]);
            }
        }

        active
            .scaler
            .run(&active.bgra_frame, &mut active.yuv_frame)
            .map_err(|e| ClipError::Encoder(format!("ffmpeg-next swscale run failed: {e}")))?;
        active.yuv_frame.set_pts(Some(active.frame_index));
        active.frame_index = active.frame_index.saturating_add(1);
        if self.force_next_keyframe {
            active.yuv_frame.set_kind(ff::picture::Type::I);
            self.force_next_keyframe = false;
        } else {
            active.yuv_frame.set_kind(ff::picture::Type::None);
        }

        active
            .encoder
            .send_frame(&active.yuv_frame)
            .map_err(|e| ClipError::Encoder(format!("ffmpeg-next send_frame failed: {e}")))?;

        let mut packets = Vec::new();
        Self::drain_packets(
            self.codec,
            active.out_w,
            active.out_h,
            active.frame_duration_us,
            &mut self.param_cache,
            &mut active.encoder,
            &mut packets,
        )?;
        Ok(packets)
    }

    fn flush(&mut self) -> Result<Vec<EncodedVideoPacket>> {
        let Some(active) = self.active.as_mut() else {
            return Ok(Vec::new());
        };
        active
            .encoder
            .send_eof()
            .map_err(|e| ClipError::Encoder(format!("ffmpeg-next send_eof failed: {e}")))?;
        let mut packets = Vec::new();
        Self::drain_packets(
            self.codec,
            active.out_w,
            active.out_h,
            active.frame_duration_us,
            &mut self.param_cache,
            &mut active.encoder,
            &mut packets,
        )?;
        Ok(packets)
    }

    fn request_keyframe(&mut self) -> Result<()> {
        self.force_next_keyframe = true;
        Ok(())
    }

    fn codec_config(&self) -> Option<Bytes> {
        self.param_cache.codec_config()
    }
}
