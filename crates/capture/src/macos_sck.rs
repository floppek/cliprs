//! Native macOS ScreenCaptureKit (`SCStream`) live screen capture backend.
//!
//! Replaces the heavy `ffmpeg -f avfoundation` subprocess pipe as the primary macOS capture
//! path:
//! - Instant `CGPreflightScreenCaptureAccess()` check (zero throwaway probe processes).
//! - GPU-accelerated scaling & BGRA conversion inside WindowServer via `SCStreamConfiguration`.
//! - Direct `CVPixelBuffer` reads delivered into a bounded drop-oldest channel with strictly
//!   monotonic timestamps and zero disk I/O.
//! - Cleanly enumerates active macOS displays (`SCShareableContent`) for Settings UI.

use std::ffi::{c_char, c_int, c_void, CStr};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use cliprs_common::{
    CaptureBackend, CaptureConfig, CaptureTarget, CapturedFrame, ClipError, ResolutionPreset,
    Result,
};
use crossbeam_channel::{bounded, Receiver, RecvTimeoutError, Sender};
use parking_lot::Mutex;

use crate::queue::{next_monotonic_timestamp, push_drop_oldest};
use crate::DisplayDescriptor;

/// Maximum wait time for the first ScreenCaptureKit video frame during startup verification.
pub const MACOS_SCK_STARTUP_TIMEOUT: Duration = Duration::from_millis(2500);

/// Bounded frame queue depth matching real-time low-latency backpressure semantics.
const FRAME_QUEUE_CAPACITY: usize = 4;

/// Maximum displays queried via `SCShareableContent`.
const MAX_ENUMERATED_DISPLAYS: usize = 16;

/// Size of C error buffers passed into Objective-C helpers.
const ERR_BUF_LEN: usize = 512;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct CliprsSckDisplayInfo {
    display_id: u32,
    width: u32,
    height: u32,
    is_primary: u8,
}

#[repr(C)]
struct CliprsSckVideoStream {
    _private: [u8; 0],
}

type FrameCallback = extern "C" fn(
    bgra_data: *const u8,
    stride: u32,
    width: u32,
    height: u32,
    user_data: *mut c_void,
);

type ErrorCallback = extern "C" fn(message: *const c_char, user_data: *mut c_void);

extern "C" {
    fn cliprs_sck_video_preflight_permission() -> c_int;
    fn cliprs_sck_video_request_permission() -> c_int;
    fn cliprs_sck_list_displays(
        out_displays: *mut CliprsSckDisplayInfo,
        max_displays: usize,
        out_count: *mut usize,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> c_int;
    fn cliprs_sck_video_start(
        display_index: i32,
        target_width: u32,
        target_height: u32,
        fps: u32,
        capture_cursor: c_int,
        frame_cb: FrameCallback,
        err_cb: ErrorCallback,
        user_data: *mut c_void,
        out_stream: *mut *mut CliprsSckVideoStream,
        out_width: *mut u32,
        out_height: *mut u32,
        out_display_id: *mut u32,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> c_int;
    fn cliprs_sck_video_stop(stream: *mut CliprsSckVideoStream);
}

fn c_err_to_string(buf: &[c_char]) -> String {
    // SAFETY: Objective-C helpers always NUL-terminate `err_buf`.
    unsafe { CStr::from_ptr(buf.as_ptr()) }
        .to_string_lossy()
        .trim()
        .to_string()
}

/// Instant, non-prompting macOS Screen Recording permission preflight check.
pub fn has_screen_recording_permission() -> bool {
    unsafe { cliprs_sck_video_preflight_permission() != 0 }
}

/// Call only from an explicit user action on the main thread.
pub fn request_screen_recording_permission() -> bool {
    has_screen_recording_permission() || unsafe { cliprs_sck_video_request_permission() != 0 }
}

/// Enumerate active macOS displays via ScreenCaptureKit (`SCShareableContent`), ordered with
/// the primary display first. Returns an empty list if permission is denied or unavailable.
pub fn list_sck_displays() -> Vec<DisplayDescriptor> {
    if !has_screen_recording_permission() {
        return Vec::new();
    }

    let mut raw = [CliprsSckDisplayInfo::default(); MAX_ENUMERATED_DISPLAYS];
    let mut count: usize = 0;
    let mut err_buf = [0 as c_char; ERR_BUF_LEN];

    let rc = unsafe {
        cliprs_sck_list_displays(
            raw.as_mut_ptr(),
            raw.len(),
            &mut count,
            err_buf.as_mut_ptr(),
            err_buf.len(),
        )
    };
    if rc != 0 {
        tracing::debug!(
            rc,
            error = %c_err_to_string(&err_buf),
            "ScreenCaptureKit display enumeration unavailable"
        );
        return Vec::new();
    }

    let take = count.min(raw.len());
    raw[..take]
        .iter()
        .enumerate()
        .map(|(index, d)| DisplayDescriptor {
            index,
            name: if d.is_primary != 0 {
                format!("Display {} (Primary)", index + 1)
            } else {
                format!("Display {}", index + 1)
            },
            width: d.width,
            height: d.height,
            is_primary: d.is_primary != 0,
        })
        .collect()
}

struct SckCallbackContext {
    tx: Sender<CapturedFrame>,
    rx_drop: Receiver<CapturedFrame>,
    start_instant: Instant,
    last_timestamp_us: AtomicI64,
    dropped_frames: Arc<AtomicU64>,
    running: Arc<AtomicBool>,
    last_error: Arc<Mutex<Option<String>>>,
}

extern "C" fn on_sck_video_frame(
    bgra_data: *const u8,
    stride: u32,
    width: u32,
    height: u32,
    user_data: *mut c_void,
) {
    if bgra_data.is_null() || user_data.is_null() || width < 2 || height < 2 {
        return;
    }
    let min_stride = width.saturating_mul(4);
    if stride < min_stride {
        return;
    }
    let total_bytes = (stride as usize).saturating_mul(height as usize);
    if total_bytes == 0 {
        return;
    }

    // SAFETY: `user_data` points to a heap-allocated `SckCallbackContext` kept alive until after
    // `cliprs_sck_video_stop()` completes and quiesces all callbacks.
    let ctx = unsafe { &*(user_data as *const SckCallbackContext) };
    if !ctx.running.load(Ordering::Acquire) {
        return;
    }

    // SAFETY: `bgra_data` is locked read-only for the duration of this callback with at least
    // `stride * height` readable bytes.
    let slice = unsafe { std::slice::from_raw_parts(bgra_data, total_bytes) };
    let data = Bytes::copy_from_slice(slice);

    let raw_us = Instant::now()
        .saturating_duration_since(ctx.start_instant)
        .as_micros()
        .min(i64::MAX as u128) as i64;
    let timestamp_us = next_monotonic_timestamp(&ctx.last_timestamp_us, raw_us);

    let frame = CapturedFrame::from_cpu_bgra(timestamp_us, width, height, stride, data);
    push_drop_oldest(
        &ctx.tx,
        &ctx.rx_drop,
        frame,
        &ctx.dropped_frames,
        FRAME_QUEUE_CAPACITY,
    );
}

extern "C" fn on_sck_video_error(message: *const c_char, user_data: *mut c_void) {
    if user_data.is_null() {
        return;
    }
    let ctx = unsafe { &*(user_data as *const SckCallbackContext) };
    let msg = if message.is_null() {
        "ScreenCaptureKit video stream stopped unexpectedly".to_string()
    } else {
        unsafe { CStr::from_ptr(message) }
            .to_string_lossy()
            .into_owned()
    };
    tracing::warn!(error = %msg, "ScreenCaptureKit video stream error");
    *ctx.last_error.lock() = Some(msg);
    ctx.running.store(false, Ordering::Release);
}

struct ActiveSckSession {
    stream: *mut CliprsSckVideoStream,
    ctx_ptr: *mut SckCallbackContext,
    rx: Receiver<CapturedFrame>,
    display_index: usize,
    display_id: u32,
    width: u32,
    height: u32,
}

impl ActiveSckSession {
    fn shutdown(self) {
        // SAFETY: `cliprs_sck_video_stop` stops the SCStream and quiesces all callbacks before
        // returning, making it safe to reclaim `ctx_ptr` immediately afterward.
        unsafe {
            cliprs_sck_video_stop(self.stream);
            drop(Box::from_raw(self.ctx_ptr));
        }
    }
}

/// Native macOS ScreenCaptureKit (`SCStream`) screen capture backend.
pub struct MacOsSckCaptureBackend {
    running: Arc<AtomicBool>,
    dropped_frames: Arc<AtomicU64>,
    last_error: Arc<Mutex<Option<String>>>,
    current_target_name: Arc<Mutex<Option<String>>>,
    active: Option<ActiveSckSession>,
    pending_first_frame: Option<CapturedFrame>,
    configured_display_index: usize,
    configured_label: String,
    configured_width: u32,
    configured_height: u32,
}

// SAFETY: The Objective-C `CliprsSckVideoStream` pointer is exclusively owned by
// `MacOsSckCaptureBackend`, and callbacks communicate strictly through thread-safe atomics,
// mutexes, and crossbeam channels.
unsafe impl Send for MacOsSckCaptureBackend {}

impl Default for MacOsSckCaptureBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl MacOsSckCaptureBackend {
    /// Construct an idle native ScreenCaptureKit capture backend.
    pub fn new() -> Self {
        Self {
            running: Arc::new(AtomicBool::new(false)),
            dropped_frames: Arc::new(AtomicU64::new(0)),
            last_error: Arc::new(Mutex::new(None)),
            current_target_name: Arc::new(Mutex::new(None)),
            active: None,
            pending_first_frame: None,
            configured_display_index: 0,
            configured_label: "Display 1".to_string(),
            configured_width: 0,
            configured_height: 0,
        }
    }

    /// Verify Screen Recording permission and display availability without spawning `ffmpeg`.
    pub fn probe(config: &CaptureConfig) -> Result<Self> {
        config.validate()?;
        let display_index = resolve_display_index(&config.target)?;
        if !has_screen_recording_permission() {
            return Err(ClipError::Capture(
                "Screen Recording permission denied".to_string(),
            ));
        }
        let displays = list_sck_displays();
        if display_index >= displays.len() && (display_index > 0 || !displays.is_empty()) {
            return Err(ClipError::Capture(format!(
                "display index {display_index} is out of range ({} display(s) available)",
                displays.len()
            )));
        }
        let label = displays
            .get(display_index)
            .map(|d| d.name.clone())
            .unwrap_or_else(|| format!("Display {}", display_index + 1));

        let mut backend = Self::new();
        backend.configured_display_index = display_index;
        backend.configured_label = label;
        Ok(backend)
    }

    /// Human-readable label for the selected display (e.g. `"Display 1 (Primary)"`).
    pub fn selected_display_label(&self) -> &str {
        &self.configured_label
    }

    /// Output dimensions negotiated with `SCStreamConfiguration`.
    pub fn output_dimensions(&self) -> (u32, u32) {
        (self.configured_width, self.configured_height)
    }

    /// Total frames dropped due to downstream encoder backpressure.
    pub fn dropped_frame_count(&self) -> u64 {
        self.dropped_frames.load(Ordering::Relaxed)
    }
}

fn resolve_display_index(target: &CaptureTarget) -> Result<usize> {
    match target {
        CaptureTarget::AutoGame | CaptureTarget::PrimaryMonitor => Ok(0),
        CaptureTarget::MonitorIndex(idx) => Ok(*idx),
        CaptureTarget::WindowHwnd(_) => Err(ClipError::InvalidArgument(
            "CaptureTarget::WindowHwnd is Windows-only".to_string(),
        )),
        CaptureTarget::TestPattern => Err(ClipError::InvalidArgument(
            "CaptureTarget::TestPattern must use SyntheticCaptureBackend".to_string(),
        )),
    }
}

fn resolve_sck_dimensions(preset: ResolutionPreset, display_w: u32, display_h: u32) -> (u32, u32) {
    let base_w = if display_w >= 2 { display_w } else { 1920 };
    let base_h = if display_h >= 2 { display_h } else { 1080 };
    match preset {
        ResolutionPreset::Source => (0, 0),
        other => other.resolve(base_w, base_h),
    }
}

impl CaptureBackend for MacOsSckCaptureBackend {
    fn queue_drops(&self) -> Option<u64> {
        Some(self.dropped_frame_count())
    }

    fn name(&self) -> &str {
        "macos-screencapturekit"
    }

    fn start(&mut self, config: &CaptureConfig) -> Result<()> {
        config.validate()?;
        if self.active.is_some() {
            self.stop()?;
        }

        let display_index = resolve_display_index(&config.target)?;
        let displays = list_sck_displays();
        let (native_w, native_h) = displays
            .get(display_index)
            .map(|d| (d.width, d.height))
            .unwrap_or((1920, 1080));
        let (req_w, req_h) = resolve_sck_dimensions(config.resolution, native_w, native_h);

        let (tx, rx) = bounded::<CapturedFrame>(FRAME_QUEUE_CAPACITY);
        let rx_drop = rx.clone();

        self.dropped_frames.store(0, Ordering::Relaxed);
        *self.last_error.lock() = None;
        self.running.store(true, Ordering::Release);

        let ctx_box = Box::new(SckCallbackContext {
            tx,
            rx_drop,
            start_instant: Instant::now(),
            last_timestamp_us: AtomicI64::new(-1),
            dropped_frames: Arc::clone(&self.dropped_frames),
            running: Arc::clone(&self.running),
            last_error: Arc::clone(&self.last_error),
        });
        let ctx_ptr = Box::into_raw(ctx_box);

        let mut stream_ptr: *mut CliprsSckVideoStream = ptr::null_mut();
        let mut out_w: u32 = 0;
        let mut out_h: u32 = 0;
        let mut out_display_id: u32 = 0;
        let mut err_buf = [0 as c_char; ERR_BUF_LEN];

        let rc = unsafe {
            cliprs_sck_video_start(
                display_index as i32,
                req_w,
                req_h,
                config.fps,
                c_int::from(config.capture_cursor),
                on_sck_video_frame,
                on_sck_video_error,
                ctx_ptr as *mut c_void,
                &mut stream_ptr,
                &mut out_w,
                &mut out_h,
                &mut out_display_id,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };

        if rc != 0 || stream_ptr.is_null() {
            self.running.store(false, Ordering::Release);
            unsafe {
                drop(Box::from_raw(ctx_ptr));
            }
            let detail = c_err_to_string(&err_buf);
            return Err(ClipError::Capture(if detail.is_empty() {
                format!("ScreenCaptureKit video capture failed (code={rc})")
            } else {
                detail
            }));
        }

        let label = displays
            .get(display_index)
            .map(|d| d.name.clone())
            .unwrap_or_else(|| format!("Display {}", display_index + 1));

        self.configured_display_index = display_index;
        self.configured_label = label.clone();
        self.configured_width = out_w;
        self.configured_height = out_h;
        *self.current_target_name.lock() = Some(label.clone());

        self.active = Some(ActiveSckSession {
            stream: stream_ptr,
            ctx_ptr,
            rx,
            display_index,
            display_id: out_display_id,
            width: out_w,
            height: out_h,
        });

        // Wait briefly for the first live frame so permission issues or broken streams surface
        // immediately rather than silently recording black video.
        if let Some(ref session) = self.active {
            match session.rx.recv_timeout(MACOS_SCK_STARTUP_TIMEOUT) {
                Ok(frame) => {
                    self.pending_first_frame = Some(frame);
                }
                Err(RecvTimeoutError::Timeout) => {
                    let err_opt = self.last_error.lock().clone();
                    if let Some(err) = err_opt {
                        let _ = self.stop();
                        return Err(ClipError::Capture(err));
                    }
                    // On macOS, a completely static screen with no compositor updates may skip
                    // delivering a redundant buffer until pixels change; stay live since
                    // `startCapture` succeeded and Screen Recording permission was verified.
                    tracing::debug!(
                        display_index = session.display_index,
                        display_id = session.display_id,
                        "ScreenCaptureKit started cleanly; awaiting first compositor frame"
                    );
                }
                Err(RecvTimeoutError::Disconnected) => {
                    let _ = self.stop();
                    return Err(ClipError::Capture(
                        "ScreenCaptureKit frame channel closed unexpectedly".to_string(),
                    ));
                }
            }
        }

        tracing::info!(
            display = %self.configured_label,
            display_index = self.configured_display_index,
            display_id = out_display_id,
            width = out_w,
            height = out_h,
            fps = config.fps,
            cursor = config.capture_cursor,
            "started native macOS ScreenCaptureKit video capture"
        );

        Ok(())
    }

    fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>> {
        if let Some(first) = self.pending_first_frame.take() {
            return Ok(Some(first));
        }
        let Some(ref session) = self.active else {
            return Ok(None);
        };
        match session.rx.recv_timeout(timeout) {
            Ok(frame) => Ok(Some(frame)),
            Err(RecvTimeoutError::Timeout) => {
                if !self.running.load(Ordering::Acquire) {
                    if let Some(err) = self.last_error.lock().clone() {
                        return Err(ClipError::Capture(err));
                    }
                }
                Ok(None)
            }
            Err(RecvTimeoutError::Disconnected) => Ok(None),
        }
    }

    fn stop(&mut self) -> Result<()> {
        self.running.store(false, Ordering::Release);
        self.pending_first_frame = None;
        if let Some(session) = self.active.take() {
            let dropped = self.dropped_frames.load(Ordering::Relaxed);
            tracing::info!(
                display_index = session.display_index,
                display_id = session.display_id,
                width = session.width,
                height = session.height,
                dropped_frames = dropped,
                "stopped native macOS ScreenCaptureKit video capture"
            );
            session.shutdown();
        }
        *self.current_target_name.lock() = None;
        Ok(())
    }

    fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire) && self.active.is_some()
    }

    fn current_target_name(&self) -> Option<String> {
        self.current_target_name.lock().clone()
    }
}

impl Drop for MacOsSckCaptureBackend {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send<T: Send>() {}

    #[test]
    fn macos_sck_backend_satisfies_send_bound() {
        assert_send::<MacOsSckCaptureBackend>();
    }

    #[test]
    fn sck_dimension_and_display_index_resolution() {
        assert_eq!(resolve_display_index(&CaptureTarget::AutoGame).unwrap(), 0);
        assert_eq!(
            resolve_display_index(&CaptureTarget::PrimaryMonitor).unwrap(),
            0
        );
        assert_eq!(
            resolve_display_index(&CaptureTarget::MonitorIndex(2)).unwrap(),
            2
        );
        assert!(resolve_display_index(&CaptureTarget::TestPattern).is_err());
        assert!(resolve_display_index(&CaptureTarget::WindowHwnd(1)).is_err());

        assert_eq!(
            resolve_sck_dimensions(ResolutionPreset::Source, 3024, 1964),
            (0, 0)
        );
        assert_eq!(
            resolve_sck_dimensions(ResolutionPreset::P1080, 3024, 1964),
            (1662, 1080)
        );
        assert_eq!(
            resolve_sck_dimensions(ResolutionPreset::P720, 1920, 1080),
            (1280, 720)
        );
    }
}
