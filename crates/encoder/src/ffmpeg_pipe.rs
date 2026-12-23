//! Real-time streaming FFmpeg subprocess video encoder (macOS VideoToolbox / libx264 / libx265).
//!
//! Spawns `ffmpeg` in continuous rawvideo BGRA stdin -> Annex-B H.264/HEVC stdout mode
//! with a dedicated reader thread that splits the live byte stream into per-frame Access
//! Units (`EncodedVideoPacket`) in real time, keeping RAM usage minimal and disk I/O at zero.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};

use bytes::Bytes;
use cliprs_common::{
    CapturedFrame, ClipError, EncodedVideoPacket, EncoderConfig, EncoderPreference, FramePayload,
    ResolutionPreset, Result, VideoCodec, VideoEncoder,
};
use parking_lot::Mutex;
use tracing::{debug, warn};

use crate::fallback::scale_bgra_nearest;
use crate::nal::{contains_keyframe, AnnexBAuAssembler, ParameterSetCache};

/// Specific FFmpeg codec implementation used by [`FfmpegPipeEncoder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FfmpegBackend {
    /// Apple VideoToolbox hardware H.264 encoder (`h264_videotoolbox`).
    VideoToolboxH264,
    /// Software x264 encoder (`libx264`, ultrafast + zerolatency).
    LibX264,
    /// Apple VideoToolbox hardware HEVC encoder (`hevc_videotoolbox`).
    VideoToolboxHevc,
    /// Software x265 encoder (`libx265`, ultrafast + zerolatency).
    LibX265,
    /// NVIDIA NVENC hardware AV1 encoder (`av1_nvenc`).
    NvencAv1,
    /// Intel QuickSync hardware AV1 encoder (`av1_qsv`).
    QsvAv1,
    /// SVT-AV1 software AV1 encoder (`libsvtav1`).
    LibSvtAv1,
    /// libaom software AV1 encoder (`libaom-av1`, realtime mode).
    LibAomAv1,
}

impl FfmpegBackend {
    /// FFmpeg `-c:v` encoder name.
    pub fn ffmpeg_encoder_name(self) -> &'static str {
        match self {
            Self::VideoToolboxH264 => "h264_videotoolbox",
            Self::LibX264 => "libx264",
            Self::VideoToolboxHevc => "hevc_videotoolbox",
            Self::LibX265 => "libx265",
            Self::NvencAv1 => "av1_nvenc",
            Self::QsvAv1 => "av1_qsv",
            Self::LibSvtAv1 => "libsvtav1",
            Self::LibAomAv1 => "libaom-av1",
        }
    }

    /// Stable cliprs identifier exposed via [`VideoEncoder::name`].
    pub fn cliprs_id(self) -> &'static str {
        match self {
            Self::VideoToolboxH264 => "ffmpeg-h264-videotoolbox",
            Self::LibX264 => "ffmpeg-libx264",
            Self::VideoToolboxHevc => "ffmpeg-hevc-videotoolbox",
            Self::LibX265 => "ffmpeg-libx265",
            Self::NvencAv1 => "ffmpeg-av1-nvenc",
            Self::QsvAv1 => "ffmpeg-av1-qsv",
            Self::LibSvtAv1 => "ffmpeg-libsvtav1",
            Self::LibAomAv1 => "ffmpeg-libaom-av1",
        }
    }

    /// Human-readable display name for UI dropdowns and diagnostics.
    pub fn friendly_name(self) -> &'static str {
        match self {
            Self::VideoToolboxH264 => "Apple VideoToolbox H.264 (FFmpeg)",
            Self::LibX264 => "x264 Software H.264 (FFmpeg)",
            Self::VideoToolboxHevc => "Apple VideoToolbox HEVC (FFmpeg)",
            Self::LibX265 => "x265 Software HEVC (FFmpeg)",
            Self::NvencAv1 => "NVIDIA NVENC AV1 (FFmpeg)",
            Self::QsvAv1 => "Intel QuickSync AV1 (FFmpeg)",
            Self::LibSvtAv1 => "SVT-AV1 Software (FFmpeg)",
            Self::LibAomAv1 => "libaom AV1 Software (FFmpeg)",
        }
    }

    /// Output codec produced by this backend.
    pub fn codec(self) -> VideoCodec {
        match self {
            Self::VideoToolboxH264 | Self::LibX264 => VideoCodec::H264,
            Self::VideoToolboxHevc | Self::LibX265 => VideoCodec::Hevc,
            Self::NvencAv1 | Self::QsvAv1 | Self::LibSvtAv1 | Self::LibAomAv1 => VideoCodec::Av1,
        }
    }

    /// Whether this backend uses dedicated GPU/ASIC hardware acceleration.
    pub fn is_hardware(self) -> bool {
        matches!(
            self,
            Self::VideoToolboxH264 | Self::VideoToolboxHevc | Self::NvencAv1 | Self::QsvAv1
        )
    }

    fn output_format(self) -> &'static str {
        match self.codec() {
            VideoCodec::H264 => "h264",
            VideoCodec::Hevc => "hevc",
            VideoCodec::Av1 => "ivf",
        }
    }
}

/// Locate an executable `ffmpeg` binary via [`cliprs_common::find_ffmpeg`].
pub use cliprs_common::find_ffmpeg;

fn cached_ffmpeg_encoder_list() -> Option<&'static str> {
    static ENCODERS: OnceLock<Option<String>> = OnceLock::new();
    ENCODERS
        .get_or_init(|| {
            let ffmpeg = find_ffmpeg()?;
            let out = Command::new(ffmpeg)
                .args(["-hide_banner", "-encoders"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .output()
                .ok()?;
            if !out.status.success() {
                return None;
            }
            Some(String::from_utf8_lossy(&out.stdout).into_owned())
        })
        .as_deref()
}

/// Detect available FFmpeg video encoder backends for `codec`, ordered best-first.
pub fn available_ffmpeg_backends(codec: VideoCodec) -> Vec<FfmpegBackend> {
    let Some(list) = cached_ffmpeg_encoder_list() else {
        return Vec::new();
    };

    let candidates: &[FfmpegBackend] = match codec {
        VideoCodec::H264 => {
            if cfg!(target_os = "macos") {
                &[FfmpegBackend::VideoToolboxH264, FfmpegBackend::LibX264]
            } else {
                &[FfmpegBackend::LibX264]
            }
        }
        VideoCodec::Hevc => {
            if cfg!(target_os = "macos") {
                &[FfmpegBackend::VideoToolboxHevc, FfmpegBackend::LibX265]
            } else {
                &[FfmpegBackend::LibX265]
            }
        }
        VideoCodec::Av1 => &[
            FfmpegBackend::NvencAv1,
            FfmpegBackend::QsvAv1,
            FfmpegBackend::LibSvtAv1,
            FfmpegBackend::LibAomAv1,
        ],
    };

    candidates
        .iter()
        .copied()
        .filter(|b| list.contains(b.ffmpeg_encoder_name()))
        .collect()
}

/// Select the best available FFmpeg backend honoring `preference`.
pub fn select_ffmpeg_backend(
    codec: VideoCodec,
    preference: EncoderPreference,
) -> Option<FfmpegBackend> {
    let backends = available_ffmpeg_backends(codec);
    if backends.is_empty() {
        return None;
    }

    if preference == EncoderPreference::Software {
        backends
            .iter()
            .copied()
            .find(|b| !b.is_hardware())
            .or_else(|| backends.first().copied())
    } else {
        backends.first().copied()
    }
}

struct ActivePipe {
    child: Child,
    stdin: Option<ChildStdin>,
    packet_rx: Receiver<EncodedVideoPacket>,
    reader_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<String>>,
    pending_pts: Arc<Mutex<VecDeque<i64>>>,
    frames_written: u64,
}

/// Real-time streaming FFmpeg H.264 / HEVC video encoder implementing [`VideoEncoder`].
pub struct FfmpegPipeEncoder {
    ffmpeg_path: PathBuf,
    backend: FfmpegBackend,
    width: u32,
    height: u32,
    fps: u32,
    codec_config: Arc<Mutex<Option<Bytes>>>,
    active: Option<ActivePipe>,
    row_scratch: Vec<u8>,
}

impl FfmpegPipeEncoder {
    /// Construct a new uninitialized FFmpeg pipe encoder using the best available backend
    /// for `config.codec` and `config.preference`.
    pub fn new(config: &EncoderConfig) -> Result<Self> {
        let ffmpeg_path = find_ffmpeg().ok_or_else(|| {
            ClipError::Encoder("ffmpeg binary not found in PATH or standard locations".to_string())
        })?;
        let backend = select_ffmpeg_backend(config.codec, config.preference).ok_or_else(|| {
            ClipError::Encoder(format!(
                "ffmpeg at {} does not expose a supported {} encoder",
                ffmpeg_path.display(),
                config.codec
            ))
        })?;
        Ok(Self::with_backend(ffmpeg_path, backend))
    }

    /// Construct a new uninitialized FFmpeg pipe encoder pinned to a specific [`FfmpegBackend`].
    pub fn with_backend(ffmpeg_path: PathBuf, backend: FfmpegBackend) -> Self {
        Self {
            ffmpeg_path,
            backend,
            width: 0,
            height: 0,
            fps: 60,
            codec_config: Arc::new(Mutex::new(None)),
            active: None,
            row_scratch: Vec::new(),
        }
    }

    /// Return the configured [`FfmpegBackend`].
    pub fn backend(&self) -> FfmpegBackend {
        self.backend
    }

    fn drain_available_packets(&mut self) -> Vec<EncodedVideoPacket> {
        let Some(active) = &self.active else {
            return Vec::new();
        };
        let mut out = Vec::new();
        while let Ok(pkt) = active.packet_rx.try_recv() {
            out.push(pkt);
        }
        out
    }

    fn teardown(&mut self, wait_gracefully: bool) -> (Vec<EncodedVideoPacket>, Option<String>) {
        let Some(mut active) = self.active.take() else {
            return (Vec::new(), None);
        };

        // Closing stdin signals EOF to ffmpeg so it flushes any buffered frames and exits.
        drop(active.stdin.take());

        if !wait_gracefully {
            let _ = active.child.kill();
        }

        if let Some(handle) = active.reader_thread.take() {
            let _ = handle.join();
        }

        let mut packets = Vec::new();
        while let Ok(pkt) = active.packet_rx.try_recv() {
            packets.push(pkt);
        }

        let stderr_text = active
            .stderr_thread
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_default();

        let status = active.child.wait();
        let error_msg = match status {
            Ok(s) if s.success() => None,
            Ok(s) if !wait_gracefully => {
                debug!(?s, "terminated ffmpeg pipe encoder during drop/reinit");
                None
            }
            Ok(s) => {
                let detail = stderr_text.trim();
                Some(if detail.is_empty() {
                    format!("ffmpeg exited with status {s}")
                } else {
                    format!("ffmpeg exited with status {s}: {detail}")
                })
            }
            Err(e) => Some(format!("failed waiting on ffmpeg process: {e}")),
        };

        (packets, error_msg)
    }

    fn build_ffmpeg_args(
        &self,
        width: u32,
        height: u32,
        fps: u32,
        config: &EncoderConfig,
    ) -> Vec<String> {
        let gop = fps.saturating_mul(config.keyframe_interval_secs).max(1);
        let kf_expr = format!("expr:gte(t,n_forced*{})", config.keyframe_interval_secs);
        let bitrate = format!("{}k", config.bitrate_kbps);
        let bufsize = format!("{}k", config.bitrate_kbps.saturating_mul(2));

        let mut args: Vec<String> = vec![
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-f".into(),
            "rawvideo".into(),
            "-pix_fmt".into(),
            "bgra".into(),
            "-video_size".into(),
            format!("{width}x{height}"),
            "-framerate".into(),
            fps.to_string(),
            "-i".into(),
            "pipe:0".into(),
        ];

        match self.backend {
            FfmpegBackend::VideoToolboxH264 => {
                args.extend([
                    "-vf".into(),
                    "format=nv12".into(),
                    "-c:v".into(),
                    "h264_videotoolbox".into(),
                    "-allow_sw".into(),
                    "1".into(),
                    "-bf".into(),
                    "0".into(),
                    "-g".into(),
                    gop.to_string(),
                    "-force_key_frames".into(),
                    kf_expr,
                    "-b:v".into(),
                    bitrate,
                ]);
                if config.low_latency {
                    args.extend(["-realtime".into(), "1".into()]);
                }
            }
            FfmpegBackend::LibX264 => {
                args.extend([
                    "-vf".into(),
                    "format=yuv420p".into(),
                    "-c:v".into(),
                    "libx264".into(),
                    "-preset".into(),
                    "ultrafast".into(),
                    "-bf".into(),
                    "0".into(),
                    "-g".into(),
                    gop.to_string(),
                    "-keyint_min".into(),
                    gop.to_string(),
                    "-sc_threshold".into(),
                    "0".into(),
                    "-force_key_frames".into(),
                    kf_expr,
                    "-x264-params".into(),
                    "repeat-headers=1:annexb=1".into(),
                    "-b:v".into(),
                    bitrate.clone(),
                    "-maxrate".into(),
                    bitrate,
                    "-bufsize".into(),
                    bufsize,
                ]);
                if config.low_latency {
                    args.extend(["-tune".into(), "zerolatency".into()]);
                }
            }
            FfmpegBackend::VideoToolboxHevc => {
                args.extend([
                    "-vf".into(),
                    "format=nv12".into(),
                    "-c:v".into(),
                    "hevc_videotoolbox".into(),
                    "-allow_sw".into(),
                    "1".into(),
                    "-bf".into(),
                    "0".into(),
                    "-g".into(),
                    gop.to_string(),
                    "-force_key_frames".into(),
                    kf_expr,
                    "-b:v".into(),
                    bitrate,
                ]);
                if config.low_latency {
                    args.extend(["-realtime".into(), "1".into()]);
                }
            }
            FfmpegBackend::LibX265 => {
                let x265_params = format!(
                    "keyint={gop}:min-keyint={gop}:scenecut=0:bframes=0:repeat-headers=1:log-level=error"
                );
                args.extend([
                    "-vf".into(),
                    "format=yuv420p".into(),
                    "-c:v".into(),
                    "libx265".into(),
                    "-preset".into(),
                    "ultrafast".into(),
                    "-bf".into(),
                    "0".into(),
                    "-g".into(),
                    gop.to_string(),
                    "-force_key_frames".into(),
                    kf_expr,
                    "-x265-params".into(),
                    x265_params,
                    "-b:v".into(),
                    bitrate,
                ]);
                if config.low_latency {
                    args.extend(["-tune".into(), "zerolatency".into()]);
                }
            }
            FfmpegBackend::NvencAv1 => {
                args.extend([
                    "-vf".into(),
                    "format=nv12".into(),
                    "-c:v".into(),
                    "av1_nvenc".into(),
                    "-preset".into(),
                    "p4".into(),
                    "-g".into(),
                    gop.to_string(),
                    "-force_key_frames".into(),
                    kf_expr,
                    "-b:v".into(),
                    bitrate,
                ]);
            }
            FfmpegBackend::QsvAv1 => {
                args.extend([
                    "-vf".into(),
                    "format=nv12".into(),
                    "-c:v".into(),
                    "av1_qsv".into(),
                    "-preset".into(),
                    "veryfast".into(),
                    "-g".into(),
                    gop.to_string(),
                    "-force_key_frames".into(),
                    kf_expr,
                    "-b:v".into(),
                    bitrate,
                ]);
            }
            FfmpegBackend::LibSvtAv1 => {
                args.extend([
                    "-vf".into(),
                    "format=yuv420p".into(),
                    "-c:v".into(),
                    "libsvtav1".into(),
                    "-preset".into(),
                    "10".into(),
                    "-g".into(),
                    gop.to_string(),
                    "-b:v".into(),
                    bitrate,
                ]);
            }
            FfmpegBackend::LibAomAv1 => {
                args.extend([
                    "-vf".into(),
                    "format=yuv420p".into(),
                    "-c:v".into(),
                    "libaom-av1".into(),
                    "-usage".into(),
                    "realtime".into(),
                    "-cpu-used".into(),
                    "8".into(),
                    "-g".into(),
                    gop.to_string(),
                    "-b:v".into(),
                    bitrate,
                ]);
            }
        }

        args.extend([
            "-flush_packets".into(),
            "1".into(),
            "-f".into(),
            self.backend.output_format().into(),
            "pipe:1".into(),
        ]);
        args
    }
}

impl VideoEncoder for FfmpegPipeEncoder {
    fn name(&self) -> &str {
        self.backend.cliprs_id()
    }

    fn codec(&self) -> VideoCodec {
        self.backend.codec()
    }

    fn is_hardware(&self) -> bool {
        self.backend.is_hardware()
    }

    fn init(&mut self, width: u32, height: u32, fps: u32, config: &EncoderConfig) -> Result<()> {
        config.validate()?;
        if config.codec != self.backend.codec() {
            return Err(ClipError::Encoder(format!(
                "encoder {} expects codec {}, got {}",
                self.backend.cliprs_id(),
                self.backend.codec(),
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

        // Clean up any previous process before starting a new stream.
        if self.active.is_some() {
            let _ = self.teardown(false);
        }

        let (even_w, even_h) = ResolutionPreset::Source.resolve(width, height);
        self.width = even_w;
        self.height = even_h;
        self.fps = fps;
        *self.codec_config.lock() = None;

        let args = self.build_ffmpeg_args(even_w, even_h, fps, config);
        debug!(
            ffmpeg = %self.ffmpeg_path.display(),
            backend = self.backend.cliprs_id(),
            width = even_w,
            height = even_h,
            fps,
            bitrate_kbps = config.bitrate_kbps,
            keyframe_interval_secs = config.keyframe_interval_secs,
            "spawning streaming ffmpeg video encoder"
        );

        let mut cmd = Command::new(&self.ffmpeg_path);
        cliprs_common::force_english_locale(&mut cmd);
        let mut child = cmd
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                ClipError::Encoder(format!(
                    "failed to spawn ffmpeg ({}): {e}",
                    self.ffmpeg_path.display()
                ))
            })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| ClipError::Encoder("failed to capture ffmpeg stdin pipe".to_string()))?;
        let mut stdout = child.stdout.take().ok_or_else(|| {
            ClipError::Encoder("failed to capture ffmpeg stdout pipe".to_string())
        })?;
        let mut stderr = child.stderr.take().ok_or_else(|| {
            ClipError::Encoder("failed to capture ffmpeg stderr pipe".to_string())
        })?;

        let pending_pts: Arc<Mutex<VecDeque<i64>>> =
            Arc::new(Mutex::new(VecDeque::with_capacity(64)));
        let reader_pts = Arc::clone(&pending_pts);
        let shared_cfg = Arc::clone(&self.codec_config);
        let codec = self.backend.codec();
        let frame_duration_us = (1_000_000u64 / u64::from(fps)).max(1);
        let (packet_tx, packet_rx) = mpsc::channel::<EncodedVideoPacket>();

        let reader_thread = thread::Builder::new()
            .name("cliprs-ffmpeg-stdout".to_string())
            .spawn(move || {
                let mut assembler = AnnexBAuAssembler::new(codec);
                let mut param_cache = ParameterSetCache::new(codec);
                let mut last_pts_us: Option<i64> = None;
                let mut buf = [0u8; 32 * 1024];

                let mut emit_au = |au_bytes: Bytes| {
                    if let Some(cfg) = param_cache.ingest(&au_bytes) {
                        *shared_cfg.lock() = Some(cfg);
                    }
                    let is_keyframe = contains_keyframe(codec, &au_bytes);
                    let raw_pts = reader_pts.lock().pop_front().unwrap_or_else(|| {
                        last_pts_us.map_or(0, |p| p.saturating_add(frame_duration_us as i64))
                    });
                    let pts_us = match last_pts_us {
                        Some(prev) if raw_pts <= prev => prev.saturating_add(1),
                        _ => raw_pts,
                    };
                    last_pts_us = Some(pts_us);

                    let codec_config = if is_keyframe {
                        param_cache.codec_config()
                    } else {
                        None
                    };

                    let pkt = EncodedVideoPacket {
                        pts_us,
                        dts_us: pts_us,
                        duration_us: frame_duration_us,
                        is_keyframe,
                        codec,
                        width: even_w,
                        height: even_h,
                        data: au_bytes,
                        codec_config,
                    };
                    let _ = packet_tx.send(pkt);
                };

                if codec == VideoCodec::Av1 {
                    // Parse IVF container framing (32-byte header + repeated 12-byte frame headers).
                    let mut header = [0u8; 32];
                    if stdout.read_exact(&mut header).is_ok() {
                        let mut frame_hdr = [0u8; 12];
                        while stdout.read_exact(&mut frame_hdr).is_ok() {
                            let size = u32::from_le_bytes([
                                frame_hdr[0],
                                frame_hdr[1],
                                frame_hdr[2],
                                frame_hdr[3],
                            ]) as usize;
                            if size == 0 || size > 64 * 1024 * 1024 {
                                break;
                            }
                            let mut frame_buf = vec![0u8; size];
                            if stdout.read_exact(&mut frame_buf).is_err() {
                                break;
                            }
                            emit_au(Bytes::from(frame_buf));
                        }
                    }
                    return;
                }

                loop {
                    match stdout.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            for au in assembler.push(&buf[..n]) {
                                emit_au(au);
                            }
                        }
                        Err(e) => {
                            warn!(error = %e, "error reading ffmpeg stdout pipe");
                            break;
                        }
                    }
                }

                for au in assembler.finish() {
                    emit_au(au);
                }
            })
            .map_err(|e| {
                ClipError::Encoder(format!("failed to spawn ffmpeg reader thread: {e}"))
            })?;

        let stderr_thread = thread::Builder::new()
            .name("cliprs-ffmpeg-stderr".to_string())
            .spawn(move || {
                let mut err_buf = Vec::new();
                let _ = stderr.read_to_end(&mut err_buf);
                String::from_utf8_lossy(&err_buf).into_owned()
            })
            .map_err(|e| {
                ClipError::Encoder(format!("failed to spawn ffmpeg stderr thread: {e}"))
            })?;

        self.active = Some(ActivePipe {
            child,
            stdin: Some(stdin),
            packet_rx,
            reader_thread: Some(reader_thread),
            stderr_thread: Some(stderr_thread),
            pending_pts,
            frames_written: 0,
        });

        Ok(())
    }

    fn encode(&mut self, frame: &CapturedFrame) -> Result<Vec<EncodedVideoPacket>> {
        if self.active.is_none() {
            return Err(ClipError::Encoder(
                "ffmpeg pipe encoder used before init()".to_string(),
            ));
        }
        if frame.width == 0 || frame.height == 0 {
            return Err(ClipError::InvalidArgument(format!(
                "frame dimensions must be non-zero, got {}x{}",
                frame.width, frame.height
            )));
        }

        let (stride, data) = match &frame.payload {
            FramePayload::CpuBgra { stride, data } => (*stride, data),
            #[cfg(target_os = "windows")]
            FramePayload::D3D11Texture(_) => {
                return Err(ClipError::Encoder(
                    "ffmpeg pipe encoder requires CpuBgra frames".to_string(),
                ));
            }
        };

        let min_stride = frame.width.saturating_mul(4);
        if stride < min_stride {
            return Err(ClipError::InvalidArgument(format!(
                "BGRA stride {stride} is smaller than width * 4 ({min_stride})"
            )));
        }
        let required = (stride as usize).saturating_mul(frame.height as usize);
        if data.len() < required {
            return Err(ClipError::InvalidArgument(format!(
                "BGRA buffer length {} is smaller than stride * height ({required})",
                data.len()
            )));
        }

        let tight_row = (self.width as usize) * 4;
        let expected_len = tight_row * (self.height as usize);

        let write_slice: &[u8] = if frame.width == self.width
            && frame.height == self.height
            && (stride as usize) == tight_row
        {
            &data[..expected_len]
        } else {
            self.row_scratch = scale_bgra_nearest(
                data,
                stride,
                frame.width,
                frame.height,
                self.width,
                self.height,
            );
            &self.row_scratch
        };

        let write_result = {
            let active = self.active.as_mut().expect("checked above");
            active.pending_pts.lock().push_back(frame.timestamp_us);
            let stdin = active.stdin.as_mut().ok_or_else(|| {
                ClipError::Encoder("ffmpeg stdin pipe already closed".to_string())
            })?;
            let res = stdin.write_all(write_slice).and_then(|()| stdin.flush());
            if res.is_ok() {
                active.frames_written += 1;
            }
            res
        };

        if let Err(io_err) = write_result {
            let (_drained, detail) = self.teardown(false);
            let extra = detail.map_or_else(String::new, |d| format!(" ({d})"));
            return Err(ClipError::Encoder(format!(
                "failed writing frame to ffmpeg stdin: {io_err}{extra}"
            )));
        }

        Ok(self.drain_available_packets())
    }

    fn flush(&mut self) -> Result<Vec<EncodedVideoPacket>> {
        if self.active.is_none() {
            return Ok(Vec::new());
        }
        let frames_written = self.active.as_ref().map_or(0, |a| a.frames_written);
        let (packets, error_msg) = self.teardown(true);
        if let Some(msg) = error_msg {
            if frames_written > 0 {
                return Err(ClipError::Encoder(msg));
            }
            debug!(msg, "ffmpeg exited without input frames");
        }
        Ok(packets)
    }

    fn request_keyframe(&mut self) -> Result<()> {
        // Periodic keyframes are enforced by ffmpeg via `-g` and `-force_key_frames`.
        // Subprocess stdin rawvideo cannot inject out-of-band IDR flags mid-stream.
        debug!(
            backend = self.backend.cliprs_id(),
            "request_keyframe noted; periodic GOP keyframes enforced by ffmpeg"
        );
        Ok(())
    }

    fn codec_config(&self) -> Option<Bytes> {
        self.codec_config.lock().clone()
    }
}

impl Drop for FfmpegPipeEncoder {
    fn drop(&mut self) {
        if self.active.is_some() {
            let _ = self.teardown(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nal::{extract_parameter_sets, iter_annex_b_nals};

    fn make_frame(index: u32, width: u32, height: u32, fps: u32) -> CapturedFrame {
        let stride = width * 4;
        let mut data = vec![0u8; (stride * height) as usize];
        for y in 0..height {
            for x in 0..width {
                let off = ((y * width + x) * 4) as usize;
                data[off] = ((x * 2 + index * 9) & 0xFF) as u8;
                data[off + 1] = ((y * 2 + index * 5) & 0xFF) as u8;
                data[off + 2] = (((x + y) + index * 13) & 0xFF) as u8;
                data[off + 3] = 255;
            }
        }
        let pts_us = i64::from(index) * (1_000_000 / i64::from(fps));
        CapturedFrame::from_cpu_bgra(pts_us, width, height, stride, Bytes::from(data))
    }

    #[test]
    fn streams_real_time_h264_annex_b_packets_with_forced_keyframes() {
        if find_ffmpeg().is_none() {
            return;
        }
        let cfg = EncoderConfig {
            codec: VideoCodec::H264,
            preference: EncoderPreference::Auto,
            bitrate_kbps: 2_000,
            keyframe_interval_secs: 1,
            low_latency: true,
        };

        let mut enc = FfmpegPipeEncoder::new(&cfg).expect("create FfmpegPipeEncoder");
        let width = 320;
        let height = 180;
        let fps = 30;
        enc.init(width, height, fps, &cfg).expect("init encoder");

        let mut packets = Vec::new();
        let mut emitted_before_flush = 0usize;

        // Push 65 frames (~2.16 seconds @ 30fps) and verify packets stream live before flush!
        for i in 0..65u32 {
            let frame = make_frame(i, width, height, fps);
            let live = enc.encode(&frame).expect("encode frame");
            emitted_before_flush += live.len();
            packets.extend(live);
        }

        let flushed = enc.flush().expect("flush encoder");
        packets.extend(flushed);

        assert!(
            emitted_before_flush > 0,
            "packets must stream continuously during encode(), not only after flush()"
        );
        assert!(
            packets.len() >= 60,
            "expected ~65 packets, got {}",
            packets.len()
        );

        let codec_cfg = enc.codec_config().expect("SPS+PPS must be cached");
        assert!(extract_parameter_sets(VideoCodec::H264, &codec_cfg).is_some());

        let mut prev_pts = -1i64;
        let mut keyframes = 0usize;
        let mut raw_h264 = Vec::new();
        for pkt in &packets {
            assert!(pkt.pts_us > prev_pts, "PTS must be strictly monotonic");
            assert_eq!(pkt.pts_us, pkt.dts_us);
            assert_eq!(pkt.width, width);
            assert_eq!(pkt.height, height);
            assert_eq!(pkt.codec, VideoCodec::H264);
            prev_pts = pkt.pts_us;

            for nal in iter_annex_b_nals(&pkt.data) {
                assert_eq!(nal.start_code_len, 4);
            }
            if pkt.is_keyframe {
                keyframes += 1;
                assert!(pkt.codec_config.is_some());
            } else {
                assert!(pkt.codec_config.is_none());
            }
            raw_h264.extend_from_slice(&pkt.data);
        }

        assert!(
            keyframes >= 2,
            "expected at least 2 keyframes in >2s @ 1s GOP, got {keyframes}"
        );

        // Verify ffprobe/ffmpeg decodes our stitched Annex-B packets cleanly.
        let ffmpeg_path = find_ffmpeg().expect("ffmpeg available");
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
            .expect("spawn ffmpeg decoder check");
        child
            .stdin
            .as_mut()
            .expect("stdin")
            .write_all(&raw_h264)
            .expect("write stream");
        drop(child.stdin.take());
        let output = child.wait_with_output().expect("wait");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stderr.trim().is_empty(),
            "ffmpeg reported decode errors on FfmpegPipeEncoder output: {stderr}"
        );
    }

    #[test]
    fn libx264_software_preference_works() {
        if find_ffmpeg().is_none()
            || !available_ffmpeg_backends(VideoCodec::H264).contains(&FfmpegBackend::LibX264)
        {
            return;
        }
        let cfg = EncoderConfig {
            codec: VideoCodec::H264,
            preference: EncoderPreference::Software,
            bitrate_kbps: 1_500,
            keyframe_interval_secs: 1,
            low_latency: true,
        };
        let mut enc = FfmpegPipeEncoder::new(&cfg).expect("create libx264 encoder");
        assert!(!enc.is_hardware());
        assert_eq!(enc.backend(), FfmpegBackend::LibX264);

        enc.init(160, 120, 30, &cfg).expect("init");
        let mut packets = Vec::new();
        for i in 0..35u32 {
            packets.extend(enc.encode(&make_frame(i, 160, 120, 30)).expect("encode"));
        }
        packets.extend(enc.flush().expect("flush"));
        assert!(packets.len() >= 30);
        assert!(packets.iter().any(|p| p.is_keyframe));
        assert!(enc.codec_config().is_some());
    }

    #[test]
    fn streams_hevc_annex_b_with_vps_sps_pps_when_supported() {
        if find_ffmpeg().is_none() || available_ffmpeg_backends(VideoCodec::Hevc).is_empty() {
            return;
        }
        let cfg = EncoderConfig {
            codec: VideoCodec::Hevc,
            preference: EncoderPreference::Auto,
            bitrate_kbps: 2_000,
            keyframe_interval_secs: 1,
            low_latency: true,
        };
        let mut enc = FfmpegPipeEncoder::new(&cfg).expect("create HEVC FfmpegPipeEncoder");
        assert_eq!(enc.codec(), VideoCodec::Hevc);
        enc.init(160, 120, 30, &cfg).expect("init HEVC");

        let mut packets = Vec::new();
        for i in 0..35u32 {
            packets.extend(enc.encode(&make_frame(i, 160, 120, 30)).expect("encode"));
        }
        packets.extend(enc.flush().expect("flush"));

        assert!(packets.len() >= 30);
        assert!(packets.iter().any(|p| p.is_keyframe));
        let cfg_bytes = enc.codec_config().expect("HEVC VPS+SPS+PPS cached");
        assert!(extract_parameter_sets(VideoCodec::Hevc, &cfg_bytes).is_some());
    }
}
