//! Native macOS live screen capture backend powered by AVFoundation via a persistent
//! streaming `ffmpeg` pipeline (`-f avfoundation -> rawvideo bgra`), plus lightweight
//! frontmost game/app detection via `NSWorkspace`.
//!
//! - Resolves `ffmpeg` via [`cliprs_common::find_ffmpeg`] so Finder-launched `.app` bundles
//!   with minimal `PATH` still discover bundled, Homebrew, and MacPorts installs.
//! - Probes available AVFoundation screen devices (`Capture screen 0`, `Capture screen 1`, ...)
//!   via `ffmpeg -f avfoundation -list_devices true -i ""`.
//! - Verifies live Screen Recording permission, negotiates input pixel format (`bgr0`,
//!   `uyvy422`, `nv12`) and framerate fallback (requested FPS -> `30` FPS), and detects native
//!   display dimensions within [`MACOS_CAPTURE_PROBE_TIMEOUT`] so [`crate::create_capture_context`]
//!   can gracefully fall back to [`crate::SyntheticCaptureBackend`] with a clear diagnostic
//!   reason when `ffmpeg` is missing or Screen Recording permission has not yet been granted.
//! - Streams paced (`-r <fps>`) BGRA8 frames on a dedicated background thread into a bounded
//!   drop-oldest channel ([`crate::queue::push_drop_oldest`]) with strictly monotonic timestamps.

use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use bytes::Bytes;
use cliprs_common::{
    find_ffmpeg, CaptureBackend, CaptureConfig, CaptureTarget, CapturedFrame, ClipError, Result,
};
use crossbeam_channel::{bounded, Receiver, RecvTimeoutError};
use parking_lot::Mutex;

use crate::detector_logic::{
    extract_process_basename, format_game_tag, is_process_allowlisted, CapturedWindowInfo,
    WindowRect,
};
use crate::queue::{next_monotonic_timestamp, push_drop_oldest};

/// Maximum wait time for the first AVFoundation screen frame during readiness probing and startup.
pub const MACOS_CAPTURE_PROBE_TIMEOUT: Duration = Duration::from_millis(2500);

/// Bounded frame queue depth matching real-time low-latency backpressure semantics.
const FRAME_QUEUE_CAPACITY: usize = 4;

/// Fallback virtual source dimensions if native display dimensions could not be parsed.
const DEFAULT_SOURCE_WIDTH: u32 = 1920;
const DEFAULT_SOURCE_HEIGHT: u32 = 1080;

/// Probe frame dimensions used during the lightweight 1-frame Screen Recording permission check.
const PROBE_FRAME_DIM: u32 = 64;
const PROBE_FRAME_BYTES: usize = (PROBE_FRAME_DIM as usize) * (PROBE_FRAME_DIM as usize) * 4;

/// Maximum stderr bytes retained per `ffmpeg` process for diagnostic logging.
const MAX_STDERR_BYTES: usize = 16 * 1024;

/// Candidate AVFoundation input pixel formats in preference order.
/// `bgr0` delivers lossless RGB with ~20% lower CPU usage than `uyvy422` when converting to
/// `bgra`; `uyvy422` and `nv12` serve as universal fallbacks across displays and FFmpeg builds.
const CANDIDATE_INPUT_PIXEL_FORMATS: [&str; 3] = ["bgr0", "uyvy422", "nv12"];

/// Actionable user-facing message when macOS Screen Recording permission is missing or blocked.
pub const MACOS_SCREEN_RECORDING_PERMISSION_REASON: &str =
    "Screen Recording access is required to capture your display.";

/// Actionable user-facing message when `ffmpeg` cannot be located anywhere on the system.
pub const MACOS_FFMPEG_MISSING_REASON: &str =
    "ffmpeg not found — install ffmpeg (e.g. brew install ffmpeg) to enable live macOS screen capture";

/// Parsed macOS AVFoundation screen capture device entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvFoundationScreenDevice {
    /// AVFoundation video device index passed to `-i "<device_index>:none"`.
    pub device_index: u32,
    /// Zero-based screen number parsed from `"Capture screen <screen_index>"`.
    pub screen_index: usize,
    /// Human-readable AVFoundation device name (e.g. `"Capture screen 0"`).
    pub name: String,
}

impl AvFoundationScreenDevice {
    /// Clean UI display label (e.g. `"Display 1"` for screen 0).
    pub fn display_label(&self) -> String {
        format!("Display {}", self.screen_index + 1)
    }
}

/// Resolve the `ffmpeg` binary via [`cliprs_common::find_ffmpeg`], returning a clear error if absent.
fn resolve_ffmpeg_path() -> Result<PathBuf> {
    find_ffmpeg().ok_or_else(|| {
        ClipError::Capture(
            "ffmpeg not found in CLIPRS_FFMPEG, app bundle, PATH, or Homebrew directories"
                .to_string(),
        )
    })
}

/// Build the ordered list of candidate capture framerates: requested FPS first, falling back to
/// `30` FPS when a display or AVFoundation driver rejects higher refresh rates (e.g. 60/120 FPS).
pub(crate) fn candidate_framerates(requested_fps: u32) -> Vec<u32> {
    let clamped = requested_fps.clamp(1, 240);
    if clamped == 30 {
        vec![30]
    } else {
        vec![clamped, 30]
    }
}

/// Returns `true` when an AVFoundation failure string indicates Screen Recording permission denial
/// or capture timeout (where retrying additional pixel formats or framerates would only waste time).
pub(crate) fn is_permission_or_timeout_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("timed out")
        || lower.contains("permission")
        || lower.contains("denied")
        || lower.contains("not authorized")
        || lower.contains("operation not permitted")
        || lower.contains("screen recording")
}

/// Map a macOS capture startup/probe error into a clean, user-actionable fallback reason suitable
/// for [`crate::ActiveCaptureContext::fallback_reason`].
pub(crate) fn classify_fallback_reason(err: &ClipError) -> String {
    let msg = err.to_string();
    let lower = msg.to_ascii_lowercase();

    if lower.contains("ffmpeg not found")
        || (lower.contains("failed to invoke ffmpeg") && lower.contains("no such file"))
        || (lower.contains("failed to spawn ffmpeg") && lower.contains("no such file"))
    {
        return MACOS_FFMPEG_MISSING_REASON.to_string();
    }

    if lower.contains("out of range") {
        return format!("Requested macOS display unavailable ({msg})");
    }

    if lower.contains("windowhwnd") {
        return "Window-specific capture is Windows-only; select AutoGame or a display on macOS"
            .to_string();
    }

    if lower.contains("not permitted")
        || lower.contains("permission denied")
        || lower.contains("screen recording denied")
    {
        return MACOS_SCREEN_RECORDING_PERMISSION_REASON.to_string();
    }
    format!("Screen capture unavailable: {msg}")
}

/// Parse available macOS screen capture devices from `ffmpeg -f avfoundation -list_devices true -i ""`
/// stderr output.
///
/// Only entries inside the `"AVFoundation video devices:"` section whose names begin with
/// `"Capture screen"` are returned, sorted ascending by `screen_index`. Audio devices and
/// cameras (e.g. `"FaceTime HD Camera"`) are ignored.
pub fn parse_avfoundation_screen_devices(stderr: &str) -> Vec<AvFoundationScreenDevice> {
    let mut devices = Vec::new();
    let mut in_video_section = false;

    for raw_line in stderr.lines() {
        let line = raw_line.trim();
        if line.contains("AVFoundation video devices:") {
            in_video_section = true;
            continue;
        }
        if line.contains("AVFoundation audio devices:") {
            in_video_section = false;
            continue;
        }
        if !in_video_section {
            continue;
        }

        let Some((device_index, name)) = parse_avfoundation_device_line(line) else {
            continue;
        };

        // Match "Capture screen <N>" case-insensitively.
        let lower = name.to_ascii_lowercase();
        let Some(rest) = lower.strip_prefix("capture screen") else {
            continue;
        };
        let screen_index = rest
            .split_whitespace()
            .next()
            .and_then(|tok| tok.parse::<usize>().ok())
            .unwrap_or(devices.len());

        devices.push(AvFoundationScreenDevice {
            device_index,
            screen_index,
            name: name.to_string(),
        });
    }

    devices.sort_by_key(|d| (d.screen_index, d.device_index));
    devices
}

/// Extract `(device_index, name)` from a line such as:
/// - `[AVFoundation indev @ 0x76bcc14180] [1] Capture screen 0`
/// - `[1] Capture screen 0`
fn parse_avfoundation_device_line(line: &str) -> Option<(u32, &str)> {
    let trimmed = line.trim();
    let after_prefix = if let Some(rest) = trimmed.strip_prefix('[') {
        let close = rest.find(']')?;
        let inside = &rest[..close];
        if !inside.is_empty() && inside.bytes().all(|b| b.is_ascii_digit()) {
            // Line already starts directly with `[<device_index>] <name>`.
            trimmed
        } else {
            // Skip `[AVFoundation indev @ 0x...]` prefix.
            rest[close + 1..].trim_start()
        }
    } else {
        trimmed
    };

    let after_open = after_prefix.strip_prefix('[')?;
    let close = after_open.find(']')?;
    let idx_str = after_open[..close].trim();
    if idx_str.is_empty() || !idx_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let device_index = idx_str.parse::<u32>().ok()?;
    let name = after_open[close + 1..].trim();
    if name.is_empty() {
        return None;
    }
    Some((device_index, name))
}

/// Extract the native input screen dimensions `(width, height)` from `ffmpeg -v info` stderr
/// output (first `Stream #0` video line), if present.
pub(crate) fn parse_avfoundation_input_dimensions(stderr: &str) -> Option<(u32, u32)> {
    for raw_line in stderr.lines() {
        let line = raw_line.trim();
        if !line.starts_with("Stream #0") || !line.contains("Video:") {
            continue;
        }
        // Inspect comma-separated tokens for `<W>x<H>` (e.g. `1920x1080`, `3024x1964`).
        for part in line.split(',') {
            let token = part.split_whitespace().next().unwrap_or("");
            if let Some((w_str, h_str)) = token.split_once('x') {
                if !w_str.is_empty()
                    && !h_str.is_empty()
                    && w_str.bytes().all(|b| b.is_ascii_digit())
                    && h_str.bytes().all(|b| b.is_ascii_digit())
                {
                    if let (Ok(w), Ok(h)) = (w_str.parse::<u32>(), h_str.parse::<u32>()) {
                        if w >= 64 && h >= 64 {
                            return Some((w, h));
                        }
                    }
                }
            }
        }
    }
    None
}

/// Invoke `ffmpeg -f avfoundation -list_devices true -i ""` and return all discovered macOS
/// screen capture devices.
pub fn probe_avfoundation_screen_devices() -> Result<Vec<AvFoundationScreenDevice>> {
    let ffmpeg = resolve_ffmpeg_path()?;
    probe_avfoundation_screen_devices_with(&ffmpeg)
}

fn probe_avfoundation_screen_devices_with(ffmpeg: &Path) -> Result<Vec<AvFoundationScreenDevice>> {
    let output = Command::new(ffmpeg)
        .args([
            "-nostdin",
            "-hide_banner",
            "-f",
            "avfoundation",
            "-list_devices",
            "true",
            "-i",
            "",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| {
            ClipError::Capture(format!(
                "failed to invoke ffmpeg ({}) for AVFoundation device listing: {e}",
                ffmpeg.display()
            ))
        })?;

    let stderr = String::from_utf8_lossy(&output.stderr);
    let devices = parse_avfoundation_screen_devices(&stderr);
    if devices.is_empty() {
        let detail = summarize_ffmpeg_stderr(&stderr);
        tracing::warn!(
            ffmpeg = %ffmpeg.display(),
            stderr = %detail,
            "ffmpeg reported no AVFoundation screen capture devices"
        );
        return Err(ClipError::Capture(if detail.is_empty() {
            "no AVFoundation screen capture devices reported by ffmpeg".to_string()
        } else {
            format!("no AVFoundation screen capture devices reported by ffmpeg: {detail}")
        }));
    }
    Ok(devices)
}

/// Select the AVFoundation screen device matching `target`.
pub(crate) fn select_screen_device(
    devices: &[AvFoundationScreenDevice],
    target: &CaptureTarget,
) -> Result<AvFoundationScreenDevice> {
    if devices.is_empty() {
        return Err(ClipError::Capture(
            "no macOS AVFoundation screen devices available".to_string(),
        ));
    }

    match target {
        CaptureTarget::PrimaryMonitor | CaptureTarget::AutoGame => devices
            .iter()
            .find(|d| d.screen_index == 0)
            .or_else(|| devices.first())
            .cloned()
            .ok_or_else(|| {
                ClipError::Capture("primary macOS screen device not found".to_string())
            }),
        CaptureTarget::MonitorIndex(idx) => devices
            .iter()
            .find(|d| d.screen_index == *idx)
            .or_else(|| devices.get(*idx))
            .cloned()
            .ok_or_else(|| {
                ClipError::Capture(format!(
                    "macOS display index {idx} out of range ({} screen device(s) detected)",
                    devices.len()
                ))
            }),
        CaptureTarget::WindowHwnd(_) => Err(ClipError::InvalidArgument(
            "CaptureTarget::WindowHwnd is Windows-only and unsupported on macOS".to_string(),
        )),
        CaptureTarget::TestPattern => Err(ClipError::InvalidArgument(
            "CaptureTarget::TestPattern must use SyntheticCaptureBackend, not MacOsScreenCaptureBackend"
                .to_string(),
        )),
    }
}

fn spawn_stderr_drainer(stderr: Option<ChildStderr>) -> Option<JoinHandle<String>> {
    stderr.map(|mut pipe| {
        thread::spawn(move || {
            let mut collected = Vec::new();
            let mut scratch = [0u8; 2048];
            loop {
                match pipe.read(&mut scratch) {
                    Ok(0) => break,
                    Ok(n) => {
                        if collected.len() < MAX_STDERR_BYTES {
                            let room = MAX_STDERR_BYTES - collected.len();
                            collected.extend_from_slice(&scratch[..n.min(room)]);
                        }
                    }
                    Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            String::from_utf8_lossy(&collected).into_owned()
        })
    })
}

fn read_exact_or_eof(
    stdout: &mut ChildStdout,
    buf: &mut [u8],
    stop_flag: Option<&AtomicBool>,
) -> std::io::Result<bool> {
    let mut filled = 0usize;
    while filled < buf.len() {
        if let Some(flag) = stop_flag {
            if flag.load(Ordering::Acquire) {
                return Ok(false);
            }
        }
        match stdout.read(&mut buf[filled..]) {
            Ok(0) => return Ok(false),
            Ok(n) => filled += n,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(true)
}

struct LiveCaptureProbe {
    input_pixel_format: &'static str,
    effective_fps: u32,
    native_dims: Option<(u32, u32)>,
}

/// Probe whether `ffmpeg -f avfoundation` can actually deliver a live screen frame from
/// `device_index` within `timeout`, negotiating both framerate (`requested_fps` -> `30`) and
/// input pixel format (`bgr0` -> `uyvy422` -> `nv12`).
fn verify_live_screen_capture(
    ffmpeg: &Path,
    device_index: u32,
    requested_fps: u32,
    timeout: Duration,
) -> Result<LiveCaptureProbe> {
    let deadline = Instant::now() + timeout;
    let mut last_err = String::new();
    let framerates = candidate_framerates(requested_fps);

    for &fps in &framerates {
        for &pixel_fmt in &CANDIDATE_INPUT_PIXEL_FORMATS {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match probe_single_frame_with_format(ffmpeg, device_index, fps, pixel_fmt, remaining) {
                Ok(native_dims) => {
                    if fps != requested_fps {
                        tracing::info!(
                            requested_fps,
                            effective_fps = fps,
                            pixel_format = pixel_fmt,
                            "AVFoundation probe fell back to supported framerate"
                        );
                    }
                    return Ok(LiveCaptureProbe {
                        input_pixel_format: pixel_fmt,
                        effective_fps: fps,
                        native_dims,
                    });
                }
                Err(err) => {
                    let msg = err.to_string();
                    tracing::warn!(
                        device_index,
                        fps,
                        pixel_format = pixel_fmt,
                        error = %msg,
                        "AVFoundation screen probe attempt failed"
                    );
                    let abort_retries = is_permission_or_timeout_error(&msg);
                    last_err = msg;
                    if abort_retries {
                        return Err(ClipError::Capture(last_err));
                    }
                }
            }
        }
    }

    Err(ClipError::Capture(if last_err.is_empty() {
        format!(
            "timed out after {} ms waiting for macOS AVFoundation screen frame \
             (Screen Recording permission may not be granted)",
            timeout.as_millis()
        )
    } else {
        last_err
    }))
}

fn probe_single_frame_with_format(
    ffmpeg: &Path,
    device_index: u32,
    fps: u32,
    input_pixel_format: &str,
    timeout: Duration,
) -> Result<Option<(u32, u32)>> {
    let input_spec = format!("{device_index}:none");
    let fps_str = fps.to_string();
    let scale_filter = format!("scale={PROBE_FRAME_DIM}:{PROBE_FRAME_DIM}:flags=fast_bilinear");

    let mut child = Command::new(ffmpeg)
        .args([
            "-nostdin",
            "-hide_banner",
            "-v",
            "info",
            "-f",
            "avfoundation",
            "-framerate",
            &fps_str,
            "-capture_cursor",
            "0",
            "-pixel_format",
            input_pixel_format,
            "-i",
            &input_spec,
            "-frames:v",
            "1",
            "-r",
            &fps_str,
            "-vf",
            &scale_filter,
            "-pix_fmt",
            "bgra",
            "-f",
            "rawvideo",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            ClipError::Capture(format!(
                "failed to spawn ffmpeg ({}) screen probe: {e}",
                ffmpeg.display()
            ))
        })?;

    let mut stdout = child.stdout.take().ok_or_else(|| {
        let _ = child.kill();
        let _ = child.wait();
        ClipError::Capture("ffmpeg screen probe missing stdout pipe".to_string())
    })?;
    let stderr_handle = spawn_stderr_drainer(child.stderr.take());

    let (ready_tx, ready_rx) = bounded::<std::result::Result<(), String>>(1);
    let reader_handle = thread::spawn(move || {
        let mut frame = vec![0u8; PROBE_FRAME_BYTES];
        match read_exact_or_eof(&mut stdout, &mut frame, None) {
            Ok(true) => {
                let _ = ready_tx.send(Ok(()));
            }
            Ok(false) => {
                let _ = ready_tx.send(Err(
                    "AVFoundation probe exited before producing a screen frame".to_string(),
                ));
            }
            Err(err) => {
                let _ = ready_tx.send(Err(format!("AVFoundation probe read error: {err}")));
            }
        }
    });

    let probe_outcome = ready_rx.recv_timeout(timeout);
    match probe_outcome {
        Ok(Ok(())) => {
            let _ = reader_handle.join();
            let _ = child.wait();
            let stderr = stderr_handle
                .and_then(|h| h.join().ok())
                .unwrap_or_default();
            Ok(parse_avfoundation_input_dimensions(&stderr))
        }
        Ok(Err(reason)) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader_handle.join();
            let stderr = stderr_handle
                .and_then(|h| h.join().ok())
                .unwrap_or_default();
            let detail = summarize_ffmpeg_stderr(&stderr);
            Err(ClipError::Capture(if detail.is_empty() {
                reason
            } else {
                format!("{reason}: {detail}")
            }))
        }
        Err(RecvTimeoutError::Timeout) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader_handle.join();
            let stderr = stderr_handle
                .and_then(|h| h.join().ok())
                .unwrap_or_default();
            let detail = summarize_ffmpeg_stderr(&stderr);
            Err(ClipError::Capture(if detail.is_empty() {
                format!(
                    "timed out after {} ms waiting for macOS AVFoundation screen frame \
                     (Screen Recording permission may not be granted)",
                    timeout.as_millis()
                )
            } else {
                format!(
                    "timed out after {} ms waiting for macOS AVFoundation screen frame: {detail}",
                    timeout.as_millis()
                )
            }))
        }
        Err(RecvTimeoutError::Disconnected) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader_handle.join();
            let stderr = stderr_handle
                .and_then(|h| h.join().ok())
                .unwrap_or_default();
            Err(ClipError::Capture(format!(
                "AVFoundation probe reader disconnected: {}",
                summarize_ffmpeg_stderr(&stderr)
            )))
        }
    }
}

/// Extract the most informative error lines from `ffmpeg` stderr, filtering out benign
/// `AVCaptureScreenInput` ObjC/probe chatter while keeping real permission and format errors.
pub(crate) fn summarize_ffmpeg_stderr(stderr: &str) -> String {
    let is_benign_noise = |line: &str| -> bool {
        line.is_empty()
            || line.starts_with("objc[")
            || line.contains("Configuration of video device failed, falling back to default")
            || line.contains("not enough frames to estimate rate")
    };

    let matched: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|l| {
            if is_benign_noise(l) {
                return false;
            }
            let lower = l.to_ascii_lowercase();
            lower.contains("error")
                || lower.contains("failed")
                || lower.contains("not supported")
                || lower.contains("denied")
                || lower.contains("permission")
                || lower.contains("not authorized")
                || lower.contains("not permitted")
                || lower.contains("invalid")
                || lower.contains("cannot")
        })
        .take(3)
        .collect();

    if !matched.is_empty() {
        return matched.join(" | ");
    }

    // Fallback: return the last 2 non-benign lines if no error keyword matched.
    let tail: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|l| !is_benign_noise(l))
        .rev()
        .take(2)
        .collect();
    tail.into_iter().rev().collect::<Vec<_>>().join(" | ")
}

/// Build an aspect-ratio-preserving FFmpeg video filter targeting exact even output dimensions
/// `(width, height)`.
///
/// Uses `force_original_aspect_ratio=decrease` + `force_divisible_by=2` + centered black `pad`
/// so 16:10 / notched Retina MacBook displays are never stretched into 16:9 targets while
/// guaranteeing an exact `width * height * 4` rawvideo BGRA frame size on stdout.
pub(crate) fn build_avfoundation_scale_filter(width: u32, height: u32) -> String {
    format!(
        "scale={width}:{height}:force_original_aspect_ratio=decrease:force_divisible_by=2:flags=fast_bilinear,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2:color=black"
    )
}

/// Build the `ffmpeg` command-line arguments for streaming live AVFoundation screen capture
/// frames as paced raw BGRA8 video without aspect-ratio distortion.
pub(crate) fn build_avfoundation_args(
    device_index: u32,
    width: u32,
    height: u32,
    fps: u32,
    input_pixel_format: &str,
    capture_cursor: bool,
) -> Vec<String> {
    let fps_str = fps.to_string();
    let cursor_str = if capture_cursor { "1" } else { "0" };
    let input_spec = format!("{device_index}:none");
    let scale_filter = build_avfoundation_scale_filter(width, height);

    vec![
        "-nostdin".to_string(),
        "-v".to_string(),
        "error".to_string(),
        "-f".to_string(),
        "avfoundation".to_string(),
        "-framerate".to_string(),
        fps_str.clone(),
        "-capture_cursor".to_string(),
        cursor_str.to_string(),
        "-pixel_format".to_string(),
        input_pixel_format.to_string(),
        "-i".to_string(),
        input_spec,
        "-r".to_string(),
        fps_str,
        "-vf".to_string(),
        scale_filter,
        "-pix_fmt".to_string(),
        "bgra".to_string(),
        "-f".to_string(),
        "rawvideo".to_string(),
        "pipe:1".to_string(),
    ]
}

struct ActiveCaptureSession {
    child: Arc<Mutex<Option<Child>>>,
    stop_flag: Arc<AtomicBool>,
    frame_rx: Receiver<CapturedFrame>,
    dropped_frames: Arc<AtomicU64>,
    last_error: Arc<Mutex<Option<String>>>,
    reader_handle: Option<JoinHandle<()>>,
    stderr_handle: Option<JoinHandle<String>>,
    target_label: String,
    width: u32,
    height: u32,
    effective_fps: u32,
}

impl ActiveCaptureSession {
    /// Terminate the ffmpeg subprocess and return any collected stderr output.
    fn shutdown(&mut self) -> String {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(mut child) = self.child.lock().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(handle) = self.reader_handle.take() {
            let _ = handle.join();
        }
        self.stderr_handle
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_default()
    }
}

/// Real macOS live screen capture backend implementing [`CaptureBackend`] via AVFoundation.
///
/// Spawns a persistent low-overhead `ffmpeg -f avfoundation` raw BGRA8 stream paced to the
/// negotiated framerate (`-r <fps>`) and read on a dedicated background thread into a bounded
/// drop-oldest channel with monotonic timestamps.
pub struct MacOsScreenCaptureBackend {
    ffmpeg_path: Option<PathBuf>,
    probed_device: Option<AvFoundationScreenDevice>,
    input_pixel_format: &'static str,
    probed_requested_fps: Option<u32>,
    probed_effective_fps: Option<u32>,
    source_width: u32,
    source_height: u32,
    session: Option<ActiveCaptureSession>,
}

impl Default for MacOsScreenCaptureBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl MacOsScreenCaptureBackend {
    /// Create an unprobed macOS screen capture backend (probes device on [`Self::start`]).
    pub fn new() -> Self {
        Self {
            ffmpeg_path: find_ffmpeg(),
            probed_device: None,
            input_pixel_format: CANDIDATE_INPUT_PIXEL_FORMATS[0],
            probed_requested_fps: None,
            probed_effective_fps: None,
            source_width: DEFAULT_SOURCE_WIDTH,
            source_height: DEFAULT_SOURCE_HEIGHT,
            session: None,
        }
    }

    /// Probe available macOS AVFoundation screen devices for `config.target` and verify live
    /// capture readiness (including macOS Screen Recording permission and framerate/pixel-format
    /// negotiation) within [`MACOS_CAPTURE_PROBE_TIMEOUT`].
    pub fn probe(config: &CaptureConfig) -> Result<Self> {
        config.validate()?;
        let ffmpeg = resolve_ffmpeg_path()?;
        let devices = probe_avfoundation_screen_devices_with(&ffmpeg)?;
        let selected = select_screen_device(&devices, &config.target)?;
        let probe = verify_live_screen_capture(
            &ffmpeg,
            selected.device_index,
            config.fps,
            MACOS_CAPTURE_PROBE_TIMEOUT,
        )?;

        let (source_width, source_height) = probe
            .native_dims
            .unwrap_or((DEFAULT_SOURCE_WIDTH, DEFAULT_SOURCE_HEIGHT));

        Ok(Self {
            ffmpeg_path: Some(ffmpeg),
            probed_device: Some(selected),
            input_pixel_format: probe.input_pixel_format,
            probed_requested_fps: Some(config.fps),
            probed_effective_fps: Some(probe.effective_fps),
            source_width,
            source_height,
            session: None,
        })
    }

    /// Return the selected AVFoundation screen device (available after [`Self::probe`] or
    /// [`Self::start`]).
    pub fn selected_device(&self) -> Option<&AvFoundationScreenDevice> {
        self.probed_device.as_ref()
    }

    /// Resolved capture output dimensions `(width, height)`.
    pub fn dimensions(&self) -> (u32, u32) {
        self.session
            .as_ref()
            .map(|s| (s.width, s.height))
            .unwrap_or((self.source_width, self.source_height))
    }

    /// Effective negotiated capture framerate (may fall back to `30` if the display rejected
    /// a higher requested rate).
    pub fn effective_fps(&self) -> Option<u32> {
        self.session
            .as_ref()
            .map(|s| s.effective_fps)
            .or(self.probed_effective_fps)
    }

    /// Total frames dropped due to downstream backpressure during the current capture session.
    pub fn dropped_frames(&self) -> u64 {
        self.session
            .as_ref()
            .map(|s| s.dropped_frames.load(Ordering::Relaxed))
            .unwrap_or(0)
    }

    fn resolve_ffmpeg(&mut self) -> Result<PathBuf> {
        if let Some(ref existing) = self.ffmpeg_path {
            if existing.is_file() {
                return Ok(existing.clone());
            }
        }
        let resolved = resolve_ffmpeg_path()?;
        self.ffmpeg_path = Some(resolved.clone());
        Ok(resolved)
    }

    fn resolve_device_for_config(
        &mut self,
        ffmpeg: &Path,
        config: &CaptureConfig,
    ) -> Result<AvFoundationScreenDevice> {
        let reuse_probed = self
            .probed_device
            .as_ref()
            .is_some_and(|dev| match config.target {
                CaptureTarget::PrimaryMonitor | CaptureTarget::AutoGame => dev.screen_index == 0,
                CaptureTarget::MonitorIndex(idx) => dev.screen_index == idx,
                CaptureTarget::WindowHwnd(_) | CaptureTarget::TestPattern => false,
            });

        if reuse_probed {
            if let Some(dev) = self.probed_device.clone() {
                return Ok(dev);
            }
        }

        let devices = probe_avfoundation_screen_devices_with(ffmpeg)?;
        let selected = select_screen_device(&devices, &config.target)?;
        self.probed_device = Some(selected.clone());
        Ok(selected)
    }

    fn build_start_candidates(&self, requested_fps: u32) -> Vec<(u32, &'static str)> {
        let mut fps_order = Vec::new();
        if self.probed_requested_fps == Some(requested_fps) {
            if let Some(eff) = self.probed_effective_fps {
                fps_order.push(eff);
            }
        }
        for fps in candidate_framerates(requested_fps) {
            if !fps_order.contains(&fps) {
                fps_order.push(fps);
            }
        }

        let mut pix_order = vec![self.input_pixel_format];
        for &fmt in &CANDIDATE_INPUT_PIXEL_FORMATS {
            if !pix_order.contains(&fmt) {
                pix_order.push(fmt);
            }
        }

        let mut pairs = Vec::with_capacity(fps_order.len() * pix_order.len());
        for &fps in &fps_order {
            for &fmt in &pix_order {
                pairs.push((fps, fmt));
            }
        }
        pairs
    }

    #[allow(clippy::too_many_arguments)]
    fn start_capture_attempt(
        &self,
        ffmpeg: &Path,
        device: &AvFoundationScreenDevice,
        width: u32,
        height: u32,
        stride: u32,
        frame_bytes: usize,
        fps: u32,
        input_pixel_format: &'static str,
        capture_cursor: bool,
    ) -> Result<ActiveCaptureSession> {
        let args = build_avfoundation_args(
            device.device_index,
            width,
            height,
            fps,
            input_pixel_format,
            capture_cursor,
        );

        let mut child = Command::new(ffmpeg)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                ClipError::Capture(format!(
                    "failed to spawn ffmpeg ({}) macOS AVFoundation capture process: {e}",
                    ffmpeg.display()
                ))
            })?;

        let mut stdout = child.stdout.take().ok_or_else(|| {
            let _ = child.kill();
            let _ = child.wait();
            ClipError::Capture("ffmpeg macOS capture process missing stdout pipe".to_string())
        })?;
        let mut stderr_handle = spawn_stderr_drainer(child.stderr.take());

        let child_slot = Arc::new(Mutex::new(Some(child)));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let dropped_frames = Arc::new(AtomicU64::new(0));
        let last_error = Arc::new(Mutex::new(None::<String>));

        let (frame_tx, frame_rx) = bounded::<CapturedFrame>(FRAME_QUEUE_CAPACITY);
        let frame_rx_drop = frame_rx.clone();
        let (first_frame_tx, first_frame_rx) = bounded::<std::result::Result<(), String>>(1);

        let reader_stop = Arc::clone(&stop_flag);
        let reader_dropped = Arc::clone(&dropped_frames);
        let reader_error = Arc::clone(&last_error);

        let reader_handle = thread::Builder::new()
            .name("cliprs-macos-capture".to_string())
            .spawn(move || {
                let start_instant = Instant::now();
                let last_ts = AtomicI64::new(-1);
                let mut first_notified = false;

                loop {
                    if reader_stop.load(Ordering::Acquire) {
                        break;
                    }

                    let mut buf = vec![0u8; frame_bytes];
                    match read_exact_or_eof(&mut stdout, &mut buf, Some(&reader_stop)) {
                        Ok(true) => {
                            let raw_us =
                                start_instant.elapsed().as_micros().min(i64::MAX as u128) as i64;
                            let timestamp_us = next_monotonic_timestamp(&last_ts, raw_us);
                            let frame = CapturedFrame::from_cpu_bgra(
                                timestamp_us,
                                width,
                                height,
                                stride,
                                Bytes::from(buf),
                            );
                            push_drop_oldest(
                                &frame_tx,
                                &frame_rx_drop,
                                frame,
                                &reader_dropped,
                                FRAME_QUEUE_CAPACITY,
                            );
                            if !first_notified {
                                first_notified = true;
                                let _ = first_frame_tx.send(Ok(()));
                            }
                        }
                        Ok(false) => {
                            if !reader_stop.load(Ordering::Acquire) {
                                let msg = "macOS AVFoundation capture stream ended unexpectedly"
                                    .to_string();
                                *reader_error.lock() = Some(msg.clone());
                                if !first_notified {
                                    let _ = first_frame_tx.send(Err(msg));
                                }
                            }
                            break;
                        }
                        Err(err) => {
                            if !reader_stop.load(Ordering::Acquire) {
                                let msg = format!(
                                    "error reading frame from macOS AVFoundation stream: {err}"
                                );
                                *reader_error.lock() = Some(msg.clone());
                                if !first_notified {
                                    let _ = first_frame_tx.send(Err(msg));
                                }
                            }
                            break;
                        }
                    }
                }
            })
            .map_err(|e| {
                if let Some(mut c) = child_slot.lock().take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                if let Some(h) = stderr_handle.take() {
                    let _ = h.join();
                }
                ClipError::Capture(format!("failed to spawn macOS capture reader thread: {e}"))
            })?;

        let mut session = ActiveCaptureSession {
            child: child_slot,
            stop_flag,
            frame_rx,
            dropped_frames,
            last_error,
            reader_handle: Some(reader_handle),
            stderr_handle,
            target_label: device.display_label(),
            width,
            height,
            effective_fps: fps,
        };

        // Wait for the first frame (which remains queued in `frame_rx`) so startup fails cleanly
        // if Screen Recording permission is denied or AVFoundation rejects the mode.
        match first_frame_rx.recv_timeout(MACOS_CAPTURE_PROBE_TIMEOUT) {
            Ok(Ok(())) => Ok(session),
            Ok(Err(reason)) => {
                let stderr = session.shutdown();
                let detail = summarize_ffmpeg_stderr(&stderr);
                Err(ClipError::Capture(if detail.is_empty() {
                    reason
                } else {
                    format!("{reason}: {detail}")
                }))
            }
            Err(RecvTimeoutError::Timeout) => {
                let stderr = session.shutdown();
                let detail = summarize_ffmpeg_stderr(&stderr);
                Err(ClipError::Capture(if detail.is_empty() {
                    format!(
                        "timed out after {} ms waiting for first macOS AVFoundation frame \
                         (Screen Recording permission may not be granted)",
                        MACOS_CAPTURE_PROBE_TIMEOUT.as_millis()
                    )
                } else {
                    format!(
                        "timed out after {} ms waiting for first macOS AVFoundation frame: {detail}",
                        MACOS_CAPTURE_PROBE_TIMEOUT.as_millis()
                    )
                }))
            }
            Err(RecvTimeoutError::Disconnected) => {
                let err_msg = session.last_error.lock().clone().unwrap_or_else(|| {
                    "macOS AVFoundation capture exited during startup".to_string()
                });
                let stderr = session.shutdown();
                let detail = summarize_ffmpeg_stderr(&stderr);
                Err(ClipError::Capture(if detail.is_empty() {
                    err_msg
                } else {
                    format!("{err_msg}: {detail}")
                }))
            }
        }
    }
}

impl Drop for MacOsScreenCaptureBackend {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

impl CaptureBackend for MacOsScreenCaptureBackend {
    fn queue_drops(&self) -> Option<u64> {
        Some(self.dropped_frames())
    }

    fn name(&self) -> &str {
        "macos-avfoundation"
    }

    fn start(&mut self, config: &CaptureConfig) -> Result<()> {
        config.validate()?;
        if self.session.is_some() {
            self.stop()?;
        }

        let ffmpeg = self.resolve_ffmpeg()?;
        let device = self.resolve_device_for_config(&ffmpeg, config)?;
        let (width, height) = config
            .resolution
            .resolve(self.source_width, self.source_height);
        let stride = width
            .checked_mul(4)
            .ok_or_else(|| ClipError::Capture("capture width overflow".to_string()))?;
        let frame_bytes = (stride as usize)
            .checked_mul(height as usize)
            .ok_or_else(|| ClipError::Capture("capture frame byte size overflow".to_string()))?;

        let candidates = self.build_start_candidates(config.fps);
        let mut last_err: Option<ClipError> = None;

        for (fps, pixel_fmt) in candidates {
            match self.start_capture_attempt(
                &ffmpeg,
                &device,
                width,
                height,
                stride,
                frame_bytes,
                fps,
                pixel_fmt,
                config.capture_cursor,
            ) {
                Ok(session) => {
                    self.input_pixel_format = pixel_fmt;
                    self.probed_requested_fps = Some(config.fps);
                    self.probed_effective_fps = Some(fps);
                    tracing::info!(
                        backend = self.name(),
                        ffmpeg = %ffmpeg.display(),
                        device_index = device.device_index,
                        device_name = %device.name,
                        pixel_format = pixel_fmt,
                        width,
                        height,
                        requested_fps = config.fps,
                        effective_fps = fps,
                        capture_cursor = config.capture_cursor,
                        "started macOS AVFoundation live screen capture"
                    );
                    self.session = Some(session);
                    return Ok(());
                }
                Err(err) => {
                    let msg = err.to_string();
                    tracing::warn!(
                        device_index = device.device_index,
                        fps,
                        pixel_format = pixel_fmt,
                        error = %msg,
                        "macOS AVFoundation capture startup attempt failed"
                    );
                    let stop_retrying = is_permission_or_timeout_error(&msg);
                    last_err = Some(err);
                    if stop_retrying {
                        break;
                    }
                }
            }
        }

        Err(last_err.unwrap_or_else(|| {
            ClipError::Capture("failed to start macOS AVFoundation screen capture".to_string())
        }))
    }

    fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>> {
        let Some(session) = self.session.as_ref() else {
            return Err(ClipError::Capture(
                "macOS AVFoundation capture backend is not running".to_string(),
            ));
        };

        match session.frame_rx.recv_timeout(timeout) {
            Ok(frame) => Ok(Some(frame)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => {
                let err_msg = session
                    .last_error
                    .lock()
                    .clone()
                    .unwrap_or_else(|| "macOS AVFoundation capture stream stopped".to_string());
                let stderr = if let Some(mut s) = self.session.take() {
                    s.shutdown()
                } else {
                    String::new()
                };
                let detail = summarize_ffmpeg_stderr(&stderr);
                Err(ClipError::Capture(if detail.is_empty() {
                    err_msg
                } else {
                    format!("{err_msg}: {detail}")
                }))
            }
        }
    }

    fn stop(&mut self) -> Result<()> {
        if let Some(mut session) = self.session.take() {
            let dropped = session.dropped_frames.load(Ordering::Relaxed);
            let stderr = session.shutdown();
            let detail = summarize_ffmpeg_stderr(&stderr);
            if !detail.is_empty() {
                tracing::debug!(
                    backend = self.name(),
                    stderr = %detail,
                    "ffmpeg stderr on macOS capture stop"
                );
            }
            tracing::info!(
                backend = self.name(),
                dropped_frames = dropped,
                "stopped macOS AVFoundation screen capture"
            );
        }
        Ok(())
    }

    fn is_running(&self) -> bool {
        self.session.is_some()
    }

    fn current_target_name(&self) -> Option<String> {
        self.session.as_ref().map(|s| s.target_label.clone())
    }
}

// ============================================================================
// macOS Frontmost Application / Active Game Detection (`NSWorkspace`)
// ============================================================================

/// Non-game macOS system, shell, browser, terminal, IDE, AI, chat, and productivity apps
/// excluded from automatic game tagging unless explicitly added to
/// `CaptureConfig::game_process_allowlist`.
const MACOS_EXCLUDED_APPS: &[&str] = &[
    // macOS system & shell
    "Finder",
    "Dock",
    "SystemUIServer",
    "ControlCenter",
    "Control Center",
    "WindowManager",
    "loginwindow",
    "Spotlight",
    "NotificationCenter",
    "Notification Center",
    "CoreServicesUIAgent",
    "UserNotificationCenter",
    "SecurityAgent",
    "ScreensaverEngine",
    "WindowServer",
    "UniversalControl",
    "OSDUIHelper",
    "System Settings",
    "System Preferences",
    "Activity Monitor",
    "Console",
    "Disk Utility",
    "Keychain Access",
    "App Store",
    "Archive Utility",
    "Install",
    "Installer",
    "Screenshot",
    "ScreenCapture",
    "screencaptureui",
    "Preview",
    "TextEdit",
    "Notes",
    "Reminders",
    "Calendar",
    "Contacts",
    "Mail",
    "Messages",
    "FaceTime",
    "Music",
    "Podcasts",
    "TV",
    "Photos",
    "Maps",
    "Weather",
    "Clock",
    "Calculator",
    "Books",
    "Freeform",
    "QuickTime Player",
    "Automator",
    "Script Editor",
    "Shortcuts",
    "Font Book",
    "ReportCrash",
    // Self
    "cliprs",
    "Cliprs",
    // Terminals, developer tools, AI assistants & IDEs
    "Terminal",
    "iTerm",
    "iTerm2",
    "Alacritty",
    "kitty",
    "WezTerm",
    "Ghostty",
    "Warp",
    "Hyper",
    "Code",
    "Visual Studio Code",
    "Cursor",
    "Devin",
    "Claude",
    "ChatGPT",
    "Perplexity",
    "Codex",
    "Windsurf",
    "Zed",
    "Antigravity",
    "Xcode",
    "Simulator",
    "CLion",
    "IntelliJ",
    "IntelliJ IDEA",
    "PyCharm",
    "WebStorm",
    "RustRover",
    "GoLand",
    "DataGrip",
    "Rider",
    "PhpStorm",
    "Android Studio",
    "Sublime Text",
    "Sublime Merge",
    "Nova",
    "BBEdit",
    "Docker",
    "Docker Desktop",
    "OrbStack",
    "Postman",
    "Insomnia",
    "TablePlus",
    "Tower",
    "Fork",
    "GitHub Desktop",
    "Electron",
    // Browsers
    "Safari",
    "Google Chrome",
    "Chrome",
    "Chromium",
    "Firefox",
    "Firefox Developer Edition",
    "Arc",
    "Brave Browser",
    "Brave",
    "Microsoft Edge",
    "Opera",
    "Opera GX",
    "Vivaldi",
    "Orion",
    "Zen",
    "Zen Browser",
    "Dia",
    "DuckDuckGo",
    // Chat, media & productivity
    "Discord",
    "Discord PTB",
    "Discord Canary",
    "Slack",
    "Telegram",
    "WhatsApp",
    "Signal",
    "Zoom",
    "zoom.us",
    "Microsoft Teams",
    "Skype",
    "Spotify",
    "VLC",
    "IINA",
    "OBS",
    "OBS Studio",
    "Notion",
    "Obsidian",
    "Linear",
    "Figma",
    "Sketch",
    "1Password",
    "Bitwarden",
    "Raycast",
    "Alfred",
    "CleanShot",
    "CleanShot X",
    "Bartender",
    "Stats",
    "BetterTouchTool",
    "Karabiner-Elements",
    "Microsoft Word",
    "Microsoft Excel",
    "Microsoft PowerPoint",
    "Microsoft Outlook",
    "Pages",
    "Numbers",
    "Keynote",
];

/// Exact (case-insensitive) macOS game, game-launcher, compatibility-layer, and emulator names.
const KNOWN_MACOS_GAME_EXACT: &[&str] = &[
    "roblox",
    "robloxplayer",
    "robloxplayerbeta",
    "roblox player",
    "robloxstudio",
    "roblox studio",
    "minecraft",
    "minecraft-launcher",
    "minecraft launcher",
    "prismlauncher",
    "prism launcher",
    "lunar client",
    "lunarclient",
    "modrinth app",
    "badlion client",
    "counter-strike 2",
    "counter-strike",
    "cs2",
    "csgo_osx64",
    "dota 2",
    "dota2",
    "league of legends",
    "leagueoflegends",
    "leagueclient",
    "leagueclientux",
    "riotclientservices",
    "valorant",
    "fortnite",
    "fortniteclient",
    "apex legends",
    "apexlegends",
    "r5apex",
    "genshin",
    "genshin impact",
    "genshinimpact",
    "honkai",
    "honkai: star rail",
    "honkai star rail",
    "honkai impact",
    "honkai impact 3rd",
    "starrail",
    "osu",
    "osu!",
    "osu!lazer",
    "osulazer",
    "factorio",
    "balatro",
    "hollow knight",
    "hollow_knight",
    "hollowknight",
    "celeste",
    "terraria",
    "terraria.bin.osx",
    "stardew valley",
    "stardewvalley",
    "stardewmoddingapi",
    "hades",
    "hades ii",
    "hades 2",
    "hades2",
    "dead cells",
    "deadcells",
    "slay the spire",
    "slaythespire",
    "geometry dash",
    "geometrydash",
    "among us",
    "amongus",
    "rust",
    "rustclient",
    "steam",
    "steam_osx",
    "hl2_osx",
    "half-life 2",
    "world of warcraft",
    "worldofwarcraft",
    "wow",
    "wowclassic",
    "final fantasy",
    "ffxiv",
    "ffxiv_dx11",
    "ffxivboot",
    "xivonmac",
    "baldur's gate",
    "baldur's gate 3",
    "baldurs gate",
    "baldurs gate 3",
    "baldursgate3",
    "cyberpunk",
    "cyberpunk 2077",
    "cyberpunk2077",
    "elden ring",
    "eldenring",
    "no man's sky",
    "nomanssky",
    "nms",
    "subnautica",
    "rocket league",
    "rocketleague",
    "overwatch",
    "overwatch 2",
    "overwatch2",
    "war thunder",
    "warthunder",
    "rimworld",
    "rimworldmac",
    "cities",
    "cities: skylines",
    "cities skylines",
    "cities: skylines ii",
    "cities2",
    "civilization",
    "civ6",
    "civ7",
    "sims",
    "the sims",
    "the sims 4",
    "the sims 3",
    "sims 4",
    "sims 3",
    "eve",
    "eve online",
    "eveonline",
    "evelauncher",
    "runescape",
    "old school runescape",
    "osrs",
    "runelite",
    "jagex launcher",
    "path of exile",
    "pathofexile",
    "path of exile 2",
    "diablo",
    "diablo ii",
    "diablo iii",
    "diablo iv",
    "starcraft",
    "starcraft ii",
    "starcraft remastered",
    "hearthstone",
    "brotato",
    "vampire survivors",
    "vampiresurvivors",
    "lethal company",
    "lethalcompany",
    "repo",
    "r.e.p.o.",
    "r.e.p.o",
    "schedule i",
    "schedule 1",
    "schedulei",
    "content warning",
    "contentwarning",
    "phasmophobia",
    "vrchat",
    "itch",
    "itch.io",
    "crossover",
    "wine64-preloader",
    "wine-preloader",
    "wineloader",
    "whisky",
    "ryujinx",
    "dolphin",
    "retroarch",
    "openemu",
    "ppsspp",
    "pcsx2",
    "rpcs3",
    "cemu",
    "duckstation",
    "mgba",
    "melonds",
    "azahar",
];

/// Unambiguous title prefixes for multi-version / sequel macOS game titles.
const KNOWN_MACOS_GAME_PREFIXES: &[&str] = &[
    "roblox",
    "minecraft",
    "counter-strike",
    "league of legends",
    "valorant",
    "fortnite",
    "apex legends",
    "genshin",
    "honkai",
    "hollow knight",
    "stardew valley",
    "dead cells",
    "slay the spire",
    "geometry dash",
    "among us",
    "world of warcraft",
    "final fantasy",
    "baldur's gate",
    "baldurs gate",
    "cyberpunk",
    "elden ring",
    "no man's sky",
    "subnautica",
    "rocket league",
    "overwatch",
    "war thunder",
    "cities: skylines",
    "cities skylines",
    "civilization",
    "sid meier's civilization",
    "the sims",
    "runescape",
    "path of exile",
    "diablo",
    "starcraft",
    "vampire survivors",
    "lethal company",
    "schedule i",
    "content warning",
];

/// Known macOS game publisher, launcher, compatibility-layer, and emulator bundle ID prefixes.
const KNOWN_MACOS_GAME_BUNDLE_PREFIXES: &[&str] = &[
    "com.roblox.",
    "com.valvesoftware.",
    "com.riotgames.",
    "com.blizzard.",
    "com.epicgames.",
    "com.mojang.",
    "org.prismlauncher.",
    "com.facepunch.",
    "com.larian.",
    "com.feralinteractive.",
    "com.aspyr.",
    "com.square-enix.",
    "com.hoyoverse.",
    "com.mihoyo.",
    "com.supergiantgames.",
    "com.teamcherry.",
    "com.devolverdigital.",
    "com.paradoxplaza.",
    "com.maxis.",
    "com.ccpgames.",
    "com.jagex.",
    "com.grindinggear.",
    "com.gaijinent.",
    "com.unknownworlds.",
    "com.kleientertainment.",
    "com.re-logic.",
    "com.wube.",
    "com.playstack.",
    "com.innersloth.",
    "com.vrchat.",
    "com.kineticgames.",
    "io.itch.",
    "com.codeweavers.crossover",
    "com.isaacmarovitz.whisky",
    "org.dolphin-emu.",
    "org.openemu.",
    "com.libretro.retroarch",
    "org.ryujinx.",
    "org.ppsspp.",
    "net.pcsx2.",
    "net.rpcs3.",
];

/// Install path fragments belonging to macOS game libraries and Windows-game runners.
const KNOWN_MACOS_GAME_PATH_MARKERS: &[&str] = &[
    "/steamapps/common/",
    "/epic games/",
    "/gog games/",
    "/riot games/",
    "/battle.net/",
    "/library/application support/itch/",
    "/crossover/",
    "/whisky/",
];

/// Parsed snapshot of the frontmost macOS application reported by `NSWorkspace`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MacOsFrontmostApp {
    pub name: String,
    pub pid: u32,
    pub bundle_id: Option<String>,
    pub executable_path: Option<String>,
}

/// Inspect the foreground app without requiring screen or accessibility permissions.
pub fn detect_active_game(allowlist: &[String]) -> Option<CapturedWindowInfo> {
    unsafe extern "C" {
        fn cliprs_frontmost_app(
            name: *mut u8,
            bundle: *mut u8,
            path: *mut u8,
            capacity: usize,
        ) -> i32;
    }
    fn field(bytes: &[u8]) -> Option<String> {
        let value = std::ffi::CStr::from_bytes_until_nul(bytes)
            .ok()?
            .to_str()
            .ok()?;
        (!value.is_empty()).then(|| value.to_owned())
    }
    const CAP: usize = 4096;
    let (mut name, mut bundle, mut path) = ([0u8; CAP], [0u8; CAP], [0u8; CAP]);
    // SAFETY: the native function writes at most CAP bytes to each independent buffer.
    let pid = unsafe {
        cliprs_frontmost_app(
            name.as_mut_ptr(),
            bundle.as_mut_ptr(),
            path.as_mut_ptr(),
            CAP,
        )
    };
    if pid <= 0 {
        return None;
    }
    let app = MacOsFrontmostApp {
        name: field(&name)?,
        pid: pid as u32,
        bundle_id: field(&bundle),
        executable_path: field(&path),
    };
    classify_macos_frontmost_app(&app, allowlist)
}

fn is_minecraft_java_context(bundle_id: Option<&str>, executable_path: Option<&str>) -> bool {
    let context = format!(
        "{} {}",
        bundle_id.unwrap_or(""),
        executable_path.unwrap_or("")
    )
    .to_ascii_lowercase();
    context.contains("minecraft")
        || context.contains("mojang")
        || context.contains("prism")
        || context.contains("lunar")
        || context.contains("modrinth")
        || context.contains("badlion")
        || context.contains("multimc")
}

/// Clean macOS application / game executable names into user-friendly game tags
/// (e.g. `"RobloxPlayer"` -> `"Roblox"`, `"cs2"` -> `"Counter-Strike 2"`).
pub(crate) fn normalize_macos_game_name(
    app_name: &str,
    exe_name: &str,
    bundle_id: Option<&str>,
    executable_path: Option<&str>,
) -> String {
    let trimmed_app = app_name.trim();
    let trimmed_exe = exe_name.trim();

    // Detect Minecraft Java Edition launched via `java` (Prism, Official Launcher, Lunar, Modrinth).
    if (trimmed_app.eq_ignore_ascii_case("java") || trimmed_exe.eq_ignore_ascii_case("java"))
        && is_minecraft_java_context(bundle_id, executable_path)
    {
        return "Minecraft".to_string();
    }

    for candidate in [trimmed_app, trimmed_exe] {
        let lower = strip_macos_suffixes(candidate).to_ascii_lowercase();
        match lower.as_str() {
            "roblox" | "robloxplayer" | "robloxplayerbeta" | "roblox player" => {
                return "Roblox".to_string();
            }
            "robloxstudio" | "roblox studio" => return "Roblox Studio".to_string(),
            "steam" | "steam_osx" => return "Steam".to_string(),
            "cs2" | "csgo_osx64" | "counter-strike 2" => return "Counter-Strike 2".to_string(),
            "dota2" | "dota 2" => return "Dota 2".to_string(),
            "hl2_osx" | "half-life 2" => return "Half-Life 2".to_string(),
            "leagueoflegends" | "league of legends" | "leagueclient" | "leagueclientux" => {
                return "League of Legends".to_string();
            }
            "valorant" => return "Valorant".to_string(),
            "fortnite" | "fortniteclient" => return "Fortnite".to_string(),
            "apex legends" | "apexlegends" | "r5apex" => return "Apex Legends".to_string(),
            "genshin" | "genshin impact" | "genshinimpact" => {
                return "Genshin Impact".to_string();
            }
            "starrail" | "honkai star rail" | "honkai: star rail" => {
                return "Honkai: Star Rail".to_string();
            }
            "osu" | "osu!" | "osu!lazer" | "osulazer" => return "osu!".to_string(),
            "minecraft" | "minecraft-launcher" | "minecraft launcher" => {
                return "Minecraft".to_string();
            }
            "baldursgate3" | "baldur's gate 3" | "baldurs gate 3" => {
                return "Baldur's Gate 3".to_string();
            }
            "hollow_knight" | "hollowknight" | "hollow knight" => {
                return "Hollow Knight".to_string();
            }
            "deadcells" | "dead cells" => return "Dead Cells".to_string(),
            "slaythespire" | "slay the spire" => return "Slay the Spire".to_string(),
            "geometrydash" | "geometry dash" => return "Geometry Dash".to_string(),
            "amongus" | "among us" => return "Among Us".to_string(),
            "rust" | "rustclient" => return "Rust".to_string(),
            "worldofwarcraft" | "world of warcraft" | "wow" | "wowclassic" => {
                return "World of Warcraft".to_string();
            }
            "cyberpunk2077" | "cyberpunk 2077" => return "Cyberpunk 2077".to_string(),
            "eldenring" | "elden ring" => return "Elden Ring".to_string(),
            "nomanssky" | "no man's sky" | "nms" => return "No Man's Sky".to_string(),
            "rocketleague" | "rocket league" => return "Rocket League".to_string(),
            "warthunder" | "war thunder" => return "War Thunder".to_string(),
            "rimworld" | "rimworldmac" => return "RimWorld".to_string(),
            "eve" | "eve online" | "eveonline" | "evelauncher" => {
                return "EVE Online".to_string();
            }
            "runelite" | "osrs" | "old school runescape" => {
                return "Old School RuneScape".to_string();
            }
            "pathofexile" | "path of exile" => return "Path of Exile".to_string(),
            "vampiresurvivors" | "vampire survivors" => return "Vampire Survivors".to_string(),
            "lethalcompany" | "lethal company" => return "Lethal Company".to_string(),
            "repo" | "r.e.p.o." | "r.e.p.o" => return "R.E.P.O.".to_string(),
            "schedule i" | "schedule 1" | "schedulei" => return "Schedule I".to_string(),
            "contentwarning" | "content warning" => return "Content Warning".to_string(),
            "vrchat" => return "VRChat".to_string(),
            "stardewmoddingapi" | "stardew valley" | "stardewvalley" => {
                return "Stardew Valley".to_string();
            }
            "terraria" | "terraria.bin.osx" => return "Terraria".to_string(),
            "factorio" => return "Factorio".to_string(),
            "balatro" => return "Balatro".to_string(),
            "celeste" => return "Celeste".to_string(),
            "phasmophobia" => return "Phasmophobia".to_string(),
            "brotato" => return "Brotato".to_string(),
            "hearthstone" => return "Hearthstone".to_string(),
            _ => {}
        }
    }

    let stripped = strip_macos_suffixes(trimmed_app);
    format_game_tag(stripped, trimmed_exe)
}

fn strip_macos_suffixes(name: &str) -> &str {
    let mut current = name.trim();
    for suffix in [".app", ".bin.osx", ".osx", "-Mac-Shipping", "_Mac_Shipping"] {
        if current.len() > suffix.len()
            && current
                .get(current.len() - suffix.len()..)
                .is_some_and(|tail| tail.eq_ignore_ascii_case(suffix))
        {
            current = current[..current.len() - suffix.len()].trim();
        }
    }
    current
}

fn is_excluded_macos_app(
    app_name: &str,
    exe_name: &str,
    bundle_id: Option<&str>,
    executable_path: Option<&str>,
) -> bool {
    if let Some(bid) = bundle_id {
        let lower_bid = bid.to_ascii_lowercase();
        if lower_bid.starts_with("org.cliprs.") || lower_bid.starts_with("com.apple.") {
            return true;
        }
    }

    // Bare `java` is only recognized as a game if its path/bundle identifies Minecraft.
    if (app_name.eq_ignore_ascii_case("java") || exe_name.eq_ignore_ascii_case("java"))
        && !is_minecraft_java_context(bundle_id, executable_path)
    {
        return true;
    }

    let stripped_app = strip_macos_suffixes(app_name);
    let stripped_exe = strip_macos_suffixes(exe_name);
    MACOS_EXCLUDED_APPS.iter().any(|excluded| {
        excluded.eq_ignore_ascii_case(app_name.trim())
            || excluded.eq_ignore_ascii_case(exe_name.trim())
            || excluded.eq_ignore_ascii_case(stripped_app)
            || excluded.eq_ignore_ascii_case(stripped_exe)
    })
}

fn matches_known_game_name(raw: &str) -> bool {
    let stripped = strip_macos_suffixes(raw).trim();
    if stripped.is_empty() {
        return false;
    }
    let lower = stripped.to_ascii_lowercase();

    if crate::detector_logic::known_game_process(&lower)
        || KNOWN_MACOS_GAME_EXACT.contains(&lower.as_str())
    {
        return true;
    }

    KNOWN_MACOS_GAME_PREFIXES.iter().any(|prefix| {
        if let Some(rest) = lower.strip_prefix(prefix) {
            rest.is_empty()
                || rest.starts_with([' ', ':', '-', '_', '!', '.'])
                || rest.as_bytes()[0].is_ascii_digit()
        } else {
            false
        }
    })
}

/// Returns `true` when the frontmost macOS app is a recognized game, game launcher,
/// game-library binary (Steam/Epic/GOG/itch/CrossOver/Whisky), or game emulator.
pub(crate) fn is_known_macos_game(
    app_name: &str,
    exe_name: &str,
    game_tag: &str,
    bundle_id: Option<&str>,
    executable_path: Option<&str>,
) -> bool {
    if matches_known_game_name(app_name)
        || matches_known_game_name(exe_name)
        || matches_known_game_name(game_tag)
    {
        return true;
    }

    if (app_name.eq_ignore_ascii_case("java") || exe_name.eq_ignore_ascii_case("java"))
        && is_minecraft_java_context(bundle_id, executable_path)
    {
        return true;
    }

    if let Some(bid) = bundle_id {
        let lower_bid = bid.trim().to_ascii_lowercase();
        if KNOWN_MACOS_GAME_BUNDLE_PREFIXES
            .iter()
            .any(|prefix| lower_bid.starts_with(prefix))
        {
            return true;
        }
    }

    if let Some(path) = executable_path {
        let lower_path = path.to_ascii_lowercase();
        if KNOWN_MACOS_GAME_PATH_MARKERS
            .iter()
            .any(|marker| lower_path.contains(marker))
        {
            return true;
        }
    }

    let lower_exe = exe_name.trim().to_ascii_lowercase();
    lower_exe.ends_with("-mac-shipping")
        || lower_exe.ends_with("_mac_shipping")
        || lower_exe.ends_with(".bin.osx")
}

/// Classify a parsed macOS frontmost application into [`CapturedWindowInfo`] if it represents
/// a recognized game (or explicitly allowlisted app), or `None` for non-game desktop apps.
pub(crate) fn classify_macos_frontmost_app(
    app: &MacOsFrontmostApp,
    allowlist: &[String],
) -> Option<CapturedWindowInfo> {
    let exe_name = app
        .executable_path
        .as_deref()
        .map(extract_process_basename)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| app.name.clone());

    let game_tag = normalize_macos_game_name(
        &app.name,
        &exe_name,
        app.bundle_id.as_deref(),
        app.executable_path.as_deref(),
    );

    let is_allowlisted = is_process_allowlisted(&exe_name, allowlist)
        || is_process_allowlisted(&app.name, allowlist)
        || is_process_allowlisted(&game_tag, allowlist);

    if !is_allowlisted {
        if crate::detector_logic::is_launcher(&exe_name)
            || crate::detector_logic::is_launcher(&app.name)
        {
            return None;
        }
        if is_excluded_macos_app(
            &app.name,
            &exe_name,
            app.bundle_id.as_deref(),
            app.executable_path.as_deref(),
        ) {
            return None;
        }
        if !is_known_macos_game(
            &app.name,
            &exe_name,
            &game_tag,
            app.bundle_id.as_deref(),
            app.executable_path.as_deref(),
        ) {
            return None;
        }
    }

    Some(CapturedWindowInfo {
        hwnd: 0,
        pid: app.pid,
        title: game_tag.clone(),
        class_name: app.bundle_id.clone().unwrap_or_default(),
        process_name: exe_name,
        game_tag,
        rect: WindowRect::default(),
        is_fullscreen: false,
        is_borderless: false,
        is_allowlisted,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send<T: Send>() {}

    #[test]
    fn macos_backend_satisfies_send_bound() {
        assert_send::<MacOsScreenCaptureBackend>();
        assert_send::<AvFoundationScreenDevice>();
    }

    #[test]
    fn candidate_framerates_falls_back_to_30fps_cleanly() {
        assert_eq!(candidate_framerates(60), vec![60, 30]);
        assert_eq!(candidate_framerates(120), vec![120, 30]);
        assert_eq!(candidate_framerates(30), vec![30]);
        assert_eq!(candidate_framerates(0), vec![1, 30]);
    }

    #[test]
    fn classifies_fallback_reasons_accurately() {
        let missing = ClipError::Capture(
            "ffmpeg not found in CLIPRS_FFMPEG, app bundle, PATH, or Homebrew directories"
                .to_string(),
        );
        assert_eq!(
            classify_fallback_reason(&missing),
            MACOS_FFMPEG_MISSING_REASON
        );

        let perm = ClipError::Capture(
            "timed out after 2500 ms waiting for macOS AVFoundation screen frame".to_string(),
        );
        assert!(classify_fallback_reason(&perm).contains("timed out"));
        assert!(is_permission_or_timeout_error(&perm.to_string()));

        let denied = ClipError::Capture(
            "AVFoundation probe exited: Operation not permitted (Screen Recording denied)"
                .to_string(),
        );
        assert_eq!(
            classify_fallback_reason(&denied),
            MACOS_SCREEN_RECORDING_PERMISSION_REASON
        );
        assert!(is_permission_or_timeout_error(&denied.to_string()));

        let oob = ClipError::Capture("macOS display index 9 out of range".to_string());
        assert!(classify_fallback_reason(&oob).contains("display unavailable"));
    }

    #[test]
    fn summarize_ffmpeg_stderr_filters_benign_avfoundation_chatter() {
        let noisy = r#"
objc[57780]: class `NSKVONotifying_AVCaptureScreenInput' not linked into application
[AVFoundation indev @ 0x79fcc14180] Configuration of video device failed, falling back to default.
[in#0/avfoundation @ 0x79fd014000] Stream #0: not enough frames to estimate rate; consider increasing probesize
[in#0 @ 0x79fd014000] Error opening input: Operation not permitted
"#;
        let summary = summarize_ffmpeg_stderr(noisy);
        assert_eq!(
            summary,
            "[in#0 @ 0x79fd014000] Error opening input: Operation not permitted"
        );
    }

    #[test]
    fn parses_realistic_macos_ffmpeg_avfoundation_device_list() {
        let sample_stderr = r#"
[AVFoundation indev @ 0x7f8b41404a80] AVFoundation video devices:
[AVFoundation indev @ 0x7f8b41404a80] [0] FaceTime HD Camera
[AVFoundation indev @ 0x7f8b41404a80] [1] iPhone Continuity Camera
[AVFoundation indev @ 0x7f8b41404a80] [2] Capture screen 0
[AVFoundation indev @ 0x7f8b41404a80] [3] Capture screen 1
[AVFoundation indev @ 0x7f8b41404a80] AVFoundation audio devices:
[AVFoundation indev @ 0x7f8b41404a80] [0] MacBook Pro Microphone
[AVFoundation indev @ 0x7f8b41404a80] [1] Capture screen 99
[in#0 @ 0x7f8b41500000] Error opening input: Input/output error
"#;

        let devices = parse_avfoundation_screen_devices(sample_stderr);
        assert_eq!(
            devices,
            vec![
                AvFoundationScreenDevice {
                    device_index: 2,
                    screen_index: 0,
                    name: "Capture screen 0".to_string(),
                },
                AvFoundationScreenDevice {
                    device_index: 3,
                    screen_index: 1,
                    name: "Capture screen 1".to_string(),
                },
            ]
        );

        // Verify target selection across PrimaryMonitor, AutoGame, and MonitorIndex.
        assert_eq!(
            select_screen_device(&devices, &CaptureTarget::PrimaryMonitor)
                .unwrap()
                .device_index,
            2
        );
        assert_eq!(
            select_screen_device(&devices, &CaptureTarget::AutoGame)
                .unwrap()
                .device_index,
            2
        );
        assert_eq!(
            select_screen_device(&devices, &CaptureTarget::MonitorIndex(1))
                .unwrap()
                .device_index,
            3
        );
        assert!(select_screen_device(&devices, &CaptureTarget::MonitorIndex(2)).is_err());
        assert!(select_screen_device(&devices, &CaptureTarget::TestPattern).is_err());
        assert!(select_screen_device(&devices, &CaptureTarget::WindowHwnd(1234)).is_err());
    }

    #[test]
    fn parses_single_screen_device_at_index_zero_and_empty_outputs() {
        let single_screen = r#"
[AVFoundation indev @ 0x76bcc14180] AVFoundation video devices:
[AVFoundation indev @ 0x76bcc14180] [0] Capture screen 0
[AVFoundation indev @ 0x76bcc14180] AVFoundation audio devices:
"#;
        let devices = parse_avfoundation_screen_devices(single_screen);
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].device_index, 0);
        assert_eq!(devices[0].screen_index, 0);
        assert_eq!(devices[0].display_label(), "Display 1");

        // Camera-only output with no screen devices returns empty Vec cleanly.
        let camera_only = r#"
[AVFoundation indev @ 0x76bcc14180] AVFoundation video devices:
[AVFoundation indev @ 0x76bcc14180] [0] FaceTime HD Camera
[AVFoundation indev @ 0x76bcc14180] AVFoundation audio devices:
[AVFoundation indev @ 0x76bcc14180] [0] MacBook Pro Microphone
"#;
        assert!(parse_avfoundation_screen_devices(camera_only).is_empty());
        assert!(parse_avfoundation_screen_devices("").is_empty());
    }

    #[test]
    fn parses_native_screen_dimensions_from_ffmpeg_info_stderr() {
        let info_stderr = r#"
[in#0/avfoundation @ 0x76cec20000] Stream #0: not enough frames to estimate rate
  Stream #0:0: Video: rawvideo (UYVY / 0x59565955), uyvy422, 3024x1964, 1000k tbr, 1000k tbn
  Stream #0:0 -> #0:0 (rawvideo (native) -> rawvideo (native))
  Stream #0:0: Video: rawvideo (BGRA / 0x41524742), bgra, 64x64, 1000k fps
"#;
        assert_eq!(
            parse_avfoundation_input_dimensions(info_stderr),
            Some((3024, 1964))
        );
        assert_eq!(parse_avfoundation_input_dimensions("no streams here"), None);
    }

    #[test]
    fn classifies_macos_games_and_exclusions() {
        let roblox_app = MacOsFrontmostApp {
            name: "RobloxPlayer".into(),
            pid: 42424,
            bundle_id: Some("com.roblox.RobloxPlayer".into()),
            executable_path: Some("/Applications/Roblox.app/Contents/MacOS/RobloxPlayer".into()),
        };
        let detected = classify_macos_frontmost_app(&roblox_app, &[]).expect("detect Roblox");
        assert_eq!(detected.hwnd, 0);
        assert_eq!(detected.pid, 42424);
        assert_eq!(detected.process_name, "RobloxPlayer");
        assert_eq!(detected.game_tag, "Roblox");
        assert!(!detected.is_allowlisted);

        // Minecraft via Java runtime
        let mc_app = MacOsFrontmostApp {
            name: "java".to_string(),
            pid: 9001,
            bundle_id: Some("org.prismlauncher.PrismLauncher".to_string()),
            executable_path: Some(
                "/Users/test/Library/Application Support/minecraft/runtime/java".to_string(),
            ),
        };
        let mc_detected = classify_macos_frontmost_app(&mc_app, &[]).expect("detect Minecraft");
        assert_eq!(mc_detected.game_tag, "Minecraft");

        // Steam & Counter-Strike 2
        let cs2_app = MacOsFrontmostApp {
            name: "cs2".to_string(),
            pid: 5555,
            bundle_id: None,
            executable_path: Some("/Games/cs2".to_string()),
        };
        assert_eq!(
            classify_macos_frontmost_app(&cs2_app, &[])
                .expect("detect cs2")
                .game_tag,
            "Counter-Strike 2"
        );

        let steam_app = MacOsFrontmostApp {
            name: "Steam".to_string(),
            pid: 6666,
            bundle_id: Some("com.valvesoftware.steam".to_string()),
            executable_path: Some("/Applications/Steam.app/Contents/MacOS/steam_osx".to_string()),
        };
        assert!(classify_macos_frontmost_app(&steam_app, &[]).is_none());
        assert!(classify_macos_frontmost_app(&steam_app, &["Steam".into()]).is_some());

        // Excluded desktop/system/browser/IDE/chat apps return None unless allowlisted
        for (name, bid) in [
            ("Finder", Some("com.apple.finder")),
            ("Dock", Some("com.apple.dock")),
            ("Safari", Some("com.apple.Safari")),
            ("Google Chrome", Some("com.google.Chrome")),
            ("Terminal", Some("com.apple.Terminal")),
            ("iTerm2", Some("com.googlecode.iterm2")),
            ("Code", Some("com.microsoft.VSCode")),
            ("Discord", Some("com.hnc.Discord")),
            ("Cliprs", Some("org.cliprs.app")),
            ("Antigravity", Some("com.google.antigravity")),
        ] {
            let app = MacOsFrontmostApp {
                name: name.to_string(),
                pid: 100,
                bundle_id: bid.map(str::to_string),
                executable_path: None,
            };
            assert!(
                classify_macos_frontmost_app(&app, &[]).is_none(),
                "{name} should be excluded by default"
            );
        }

        // Explicit user allowlist overrides exclusions cleanly
        let chrome = MacOsFrontmostApp {
            name: "Google Chrome".to_string(),
            pid: 777,
            bundle_id: Some("com.google.Chrome".to_string()),
            executable_path: Some(
                "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome".to_string(),
            ),
        };
        let allowlisted =
            classify_macos_frontmost_app(&chrome, &["Google Chrome".to_string()]).expect("allow");
        assert!(allowlisted.is_allowlisted);
        assert_eq!(allowlisted.game_tag, "Google Chrome");
    }

    #[test]
    fn avfoundation_args_preserve_aspect_ratio_without_stretching() {
        let args = build_avfoundation_args(2, 1920, 1080, 60, "bgr0", true);
        let vf_idx = args
            .iter()
            .position(|arg| arg == "-vf")
            .expect("expected -vf flag in AVFoundation args");
        let vf = &args[vf_idx + 1];

        assert!(
            vf.contains("scale=1920:1080:force_original_aspect_ratio=decrease"),
            "filter must preserve source aspect ratio instead of stretching: {vf}"
        );
        assert!(
            vf.contains("force_divisible_by=2"),
            "filter must keep intermediate chroma dimensions even: {vf}"
        );
        assert!(
            vf.contains("pad=1920:1080:(ow-iw)/2:(oh-ih)/2:color=black"),
            "filter must pad centered to exact target dimensions: {vf}"
        );
        assert!(args.windows(2).any(|w| w == ["-i", "2:none"]));
        assert!(args.windows(2).any(|w| w == ["-pix_fmt", "bgra"]));
        assert!(args.windows(2).any(|w| w == ["-capture_cursor", "1"]));
    }

    #[test]
    fn desktop_ai_chat_and_unknown_apps_are_not_misclassified_as_games() {
        let non_games = [
            "Devin",
            "Cursor",
            "Antigravity",
            "Slack",
            "Discord",
            "Notion",
            "Spotify",
            "System Settings",
            "Activity Monitor",
            "Preview",
            "Messages",
            "WhatsApp",
            "Telegram",
            "Linear",
            "Figma",
            "Arc",
            "Brave",
            "Firefox",
            "Obsidian",
            "Ghostty",
            "Warp",
            "Alacritty",
            "WezTerm",
            "Xcode",
            "IntelliJ",
            "WebStorm",
            "PyCharm",
            "Docker",
            "1Password",
            "Raycast",
            "Bartender",
            "CleanShot",
            "OBS",
            "QuickTime Player",
            "VLC",
            "IINA",
            "Music",
            "Notes",
            "Mail",
            "Calendar",
            "Reminders",
            "Photos",
            "Maps",
            "App Store",
            "Install",
            "Installer",
            "loginwindow",
            "CoreServicesUIAgent",
            "UserNotificationCenter",
            "ScreenCapture",
            "WindowServer",
            // Unlisted desktop / productivity apps and substring traps must also return None.
            "SomeRandomNotesApp",
            "ReportCrash",
            "RustRover",
            "Simulator",
            "Twitch",
            "Capacities",
            "Evernote",
        ];

        for name in non_games {
            let app = MacOsFrontmostApp {
                name: name.to_string(),
                pid: 4242,
                bundle_id: Some(format!("com.example.{}", name.to_ascii_lowercase())),
                executable_path: Some(format!("/Applications/{name}.app/Contents/MacOS/{name}")),
            };
            assert!(
                classify_macos_frontmost_app(&app, &[]).is_none(),
                "non-game app '{name}' must return None from detect_active_game"
            );
        }
    }

    #[test]
    fn known_macos_games_steam_library_and_custom_allowlist_are_detected() {
        let known_cases = [
            ("RobloxPlayer", "Roblox"),
            ("Minecraft", "Minecraft"),
            ("cs2", "Counter-Strike 2"),
            ("Dota 2", "Dota 2"),
            ("League of Legends", "League of Legends"),
            ("Valorant", "Valorant"),
            ("Fortnite", "Fortnite"),
            ("Apex Legends", "Apex Legends"),
            ("Genshin Impact", "Genshin Impact"),
            ("Honkai: Star Rail", "Honkai: Star Rail"),
            ("osu!", "osu!"),
            ("Factorio", "Factorio"),
            ("Balatro", "Balatro"),
            ("Hollow Knight", "Hollow Knight"),
            ("Celeste", "Celeste"),
            ("Terraria", "Terraria"),
            ("Stardew Valley", "Stardew Valley"),
            ("Hades II", "Hades II"),
            ("Dead Cells", "Dead Cells"),
            ("Slay the Spire", "Slay the Spire"),
            ("Geometry Dash", "Geometry Dash"),
            ("Among Us", "Among Us"),
            ("Rust", "Rust"),
            ("World of Warcraft", "World of Warcraft"),
            ("Final Fantasy XIV", "Final Fantasy XIV"),
            ("Baldur's Gate 3", "Baldur's Gate 3"),
            ("Cyberpunk 2077", "Cyberpunk 2077"),
            ("Elden Ring", "Elden Ring"),
            ("No Man's Sky", "No Man's Sky"),
            ("Subnautica", "Subnautica"),
            ("Rocket League", "Rocket League"),
            ("Overwatch 2", "Overwatch 2"),
            ("War Thunder", "War Thunder"),
            ("RimWorld", "RimWorld"),
            ("Cities: Skylines", "Cities: Skylines"),
            ("Civilization VI", "Civilization VI"),
            ("The Sims 4", "The Sims 4"),
            ("EVE Online", "EVE Online"),
            ("RuneScape", "RuneScape"),
            ("Path of Exile 2", "Path of Exile 2"),
            ("Diablo IV", "Diablo IV"),
            ("StarCraft II", "StarCraft II"),
            ("Hearthstone", "Hearthstone"),
            ("Brotato", "Brotato"),
            ("Vampire Survivors", "Vampire Survivors"),
            ("Lethal Company", "Lethal Company"),
            ("REPO", "R.E.P.O."),
            ("Schedule I", "Schedule I"),
            ("Content Warning", "Content Warning"),
            ("Phasmophobia", "Phasmophobia"),
            ("VRChat", "VRChat"),
            ("Stray", "Stray"),
            ("Palworld", "Palworld"),
            ("Ryujinx", "Ryujinx"),
            ("Dolphin", "Dolphin"),
            ("RetroArch", "RetroArch"),
            ("OpenEmu", "OpenEmu"),
            ("PPSSPP", "PPSSPP"),
            ("PCSX2", "PCSX2"),
            ("RPCS3", "RPCS3"),
        ];

        for (app_name, expected_tag) in known_cases {
            let app = MacOsFrontmostApp {
                name: app_name.to_string(),
                pid: 1337,
                bundle_id: None,
                executable_path: None,
            };
            let detected = classify_macos_frontmost_app(&app, &[])
                .unwrap_or_else(|| panic!("known game '{app_name}' should be detected"));
            assert_eq!(detected.game_tag, expected_tag);
            assert!(!detected.is_allowlisted);
        }

        // Arbitrary indie game launched from the macOS Steam library is detected via install path.
        let steam_indie = MacOsFrontmostApp {
            name: "CoolIndieGame".to_string(),
            pid: 2222,
            bundle_id: Some("com.indie.cool".to_string()),
            executable_path: Some(
                "/Users/test/Library/Application Support/Steam/steamapps/common/CoolIndieGame/CoolIndieGame.app/Contents/MacOS/CoolIndieGame"
                    .to_string(),
            ),
        };
        let detected_indie =
            classify_macos_frontmost_app(&steam_indie, &[]).expect("detect Steam library game");
        assert_eq!(detected_indie.game_tag, "CoolIndieGame");

        // Custom user_allowlist detects both unknown apps and explicitly opted-in desktop apps.
        let custom_app = MacOsFrontmostApp {
            name: "MyCustomGame".to_string(),
            pid: 3333,
            bundle_id: None,
            executable_path: Some(
                "/Applications/MyCustomGame.app/Contents/MacOS/MyCustomGame".to_string(),
            ),
        };
        assert!(classify_macos_frontmost_app(&custom_app, &[]).is_none());
        let allowed_custom =
            classify_macos_frontmost_app(&custom_app, &["MyCustomGame".to_string()])
                .expect("allowlisted custom game should be detected");
        assert!(allowed_custom.is_allowlisted);
        assert_eq!(allowed_custom.game_tag, "MyCustomGame");

        let devin = MacOsFrontmostApp {
            name: "Devin".to_string(),
            pid: 4444,
            bundle_id: Some("ai.cognition.devin".to_string()),
            executable_path: Some("/Applications/Devin.app/Contents/MacOS/Devin".to_string()),
        };
        assert!(classify_macos_frontmost_app(&devin, &[]).is_none());
        let allowed_devin = classify_macos_frontmost_app(&devin, &["Devin".to_string()])
            .expect("explicitly allowlisted Devin should be detected");
        assert!(allowed_devin.is_allowlisted);
        assert_eq!(allowed_devin.game_tag, "Devin");

        // Self-exclusion must cover both release (`org.cliprs.app`) and `--local` bundle IDs.
        let local_self = MacOsFrontmostApp {
            name: "cliprs".to_string(),
            pid: 5555,
            bundle_id: Some("org.cliprs.app.local".to_string()),
            executable_path: Some("/Applications/cliprs.app/Contents/MacOS/cliprs".to_string()),
        };
        assert!(classify_macos_frontmost_app(&local_self, &[]).is_none());
    }

    #[test]
    fn live_macos_capture_streams_monotonic_bgra_frames_at_30_and_60_fps_when_permitted() {
        for fps in [30u32, 60u32] {
            let cfg = CaptureConfig {
                target: CaptureTarget::PrimaryMonitor,
                fps,
                resolution: cliprs_common::ResolutionPreset::Custom {
                    width: 320,
                    height: 180,
                },
                capture_cursor: true,
                capture_border: false,
                game_process_allowlist: Vec::new(),
            };

            // Gracefully skip if headless CI or Screen Recording permission is unavailable.
            let Ok(mut backend) = MacOsScreenCaptureBackend::probe(&cfg) else {
                return;
            };

            assert_eq!(backend.name(), "macos-avfoundation");
            assert!(!backend.is_running());

            backend.start(&cfg).expect("start macOS screen capture");
            assert!(backend.is_running());
            assert_eq!(backend.dimensions(), (320, 180));
            assert!(backend.current_target_name().is_some());
            assert!(backend.effective_fps().is_some());

            let f0 = backend
                .next_frame(Duration::from_secs(2))
                .expect("frame 0 result")
                .expect("expected first live frame");
            let f1 = backend
                .next_frame(Duration::from_secs(2))
                .expect("frame 1 result")
                .expect("expected second live frame");

            assert_eq!(f0.width, 320);
            assert_eq!(f0.height, 180);
            assert_eq!(f1.width, 320);
            assert_eq!(f1.height, 180);
            assert!(
                f1.timestamp_us > f0.timestamp_us,
                "timestamps must strictly advance at {fps}fps ({} <= {})",
                f1.timestamp_us,
                f0.timestamp_us
            );

            match &f0.payload {
                cliprs_common::FramePayload::CpuBgra { stride, data } => {
                    assert_eq!(*stride, 320 * 4);
                    assert_eq!(data.len(), 320 * 180 * 4);
                }
            }

            backend.stop().expect("stop macOS screen capture");
            assert!(!backend.is_running());
            assert_eq!(backend.current_target_name(), None);
        }
    }
}
