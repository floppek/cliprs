//! Built-in clip preview player, custom-painted timeline trimmer with keyframe snapping,
//! compact multi-track audio mixer, and one-click export / Discord compression bar.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use chrono::Local;
use cliprs_common::storage::build_screenshot_path;
use cliprs_common::{
    AudioTrackInfo, AudioTrackKind, ClipError, EditorCompressionPreset, EditorExportMode,
    EditorPreferences, Result, VideoCodec,
};
use cliprs_editor::{
    calculate_compression_plan, compress_for_target, decode_clip_audio_tracks,
    extract_full_resolution_frame_rgba, extract_preview_frame_rgba, save_frame_png, trim_clip,
    CompressOptions, CompressReport, CompressionPlan, CompressionTarget, ContinuousVideoDecoder,
    DecodedAudioTracks, TrimOptions, TrimReport, DISCORD_FREE_TARGET_MB,
};
use crossbeam_channel::{bounded, unbounded, Receiver, Sender, TrySendError};
use egui::{
    Align, Align2, Color32, ColorImage, Context, CursorIcon, Frame, Image, Key, Label, Layout,
    Margin, Pos2, Rect, RichText, ScrollArea, Sense, Shadow, Stroke, StrokeKind, TextureHandle,
    TextureOptions, Ui, UiBuilder, Vec2,
};
use parking_lot::{Condvar, Mutex};

use crate::audio_playback::LiveAudioPreview;
use crate::platform::{copy_file_to_clipboard, copy_image_to_clipboard, open_folder_selecting};
use crate::ui::components::{self, Icon, TimelineDragMode, TimelineState};
use crate::ui::library::LibraryClip;
use crate::ui::theme::{
    font_medium, font_mono, font_regular, font_semibold, format_bitrate_bps, format_bytes,
    format_timestamp_precise, text_mono, ACCENT, ACCENT_BORDER, ACCENT_HOVER, ACCENT_SOFT,
    BG_CANVAS, BG_CONTROL, BG_INPUT, BG_LETTERBOX, BG_SURFACE, BORDER_DIVIDER, BORDER_HOVER,
    BORDER_SUBTLE, CORNER_CARD, CORNER_CONTROL, CORNER_PANEL, CORNER_PILL, CORNER_SM, DESTRUCTIVE,
    DESTRUCTIVE_BORDER, OVERLAY_PILL_BG, SPACE_1, SPACE_2, SPACE_3, SPACE_4, SPACE_5, SPACE_6,
    STATUS_LIVE, STATUS_WARNING, TEXT_MUTED, TEXT_PRIMARY, TEXT_SECONDARY,
};

/// Supported editor preview playback speeds (`0.25×` slow-motion up to `2×` fast preview).
pub const PLAYBACK_SPEEDS: [f64; 4] = [0.25, 0.5, 1.0, 2.0];

/// Return the next playback speed in the quick-cycle order (`1× -> 0.5× -> 0.25× -> 2× -> 1×`).
pub fn next_playback_speed(current: f64) -> f64 {
    if (current - 1.0).abs() < 0.01 {
        0.5
    } else if (current - 0.5).abs() < 0.01 {
        0.25
    } else if (current - 0.25).abs() < 0.01 {
        2.0
    } else {
        1.0
    }
}

/// Format a playback speed multiplier cleanly for the transport bar (e.g. `"0.5×"`, `"1×"`, `"2×"`).
pub fn format_playback_speed(speed: f64) -> &'static str {
    if (speed - 0.25).abs() < 0.01 {
        "0.25×"
    } else if (speed - 0.5).abs() < 0.01 {
        "0.5×"
    } else if (speed - 2.0).abs() < 0.01 {
        "2×"
    } else {
        "1×"
    }
}

/// Duration of one video frame in seconds for frame-by-frame stepping (`,` / `.`).
pub fn frame_step_secs(fps: f64) -> f64 {
    let clamped = if fps.is_finite() && fps > 0.0 {
        fps.clamp(1.0, 240.0)
    } else {
        60.0
    };
    1.0 / clamped
}

/// Minimum allowed selection length on the trim timeline (seconds).
pub const MIN_TRIM_SPAN_SECS: f64 = 0.2;

/// Maximum undo history entries retained per clip (lightweight state only, zero video frames).
pub const MAX_UNDO_HISTORY: usize = 100;

/// Debounce interval before emitting [`EditorEvent::SaveEditorPreferences`] so slider drags
/// never spam `config.toml` writes.
const PREF_SAVE_DEBOUNCE: Duration = Duration::from_millis(350);

/// Maximum wait time for the first streamed frame before falling back to wall-clock advance.
const PLAYBACK_BUFFER_TIMEOUT: Duration = Duration::from_millis(2500);

/// Presentation lead tolerance (~half a 60fps frame) keeping smooth sequential playback.
const PRESENT_TOLERANCE_SECS: f64 = 0.009;

/// Fixed height of the unified top contextual header bar.
const TOP_BAR_HEIGHT: f32 = 56.0;

/// Target width for interactive player preview frames (crisp 16:9 preview, fast seek decode).
const PREVIEW_MAX_WIDTH: u32 = 960;

/// Target frame rate for smooth sequential playback via [`ContinuousVideoDecoder`]
/// (automatically clamped to the clip's native fps inside `ContinuousVideoDecoder::open`).
const PLAYBACK_STREAM_FPS: f32 = 60.0;

/// Bounded lookahead frame queue depth for the continuous video playback thread (~100ms at 60fps).
const PLAYBACK_STREAM_BUFFER_FRAMES: usize = 6;

/// Fallback timestamp delta between single-frame preview decodes if continuous streaming fails.
const PLAYBACK_DECODE_STEP_SECS: f64 = 0.08;

/// Minimum timestamp delta when scrubbing manually so dragging feels immediate without thrashing.
const SCRUB_DECODE_STEP_SECS: f64 = 0.03;

/// Per-track audio mixing control state for the currently opened clip.
#[derive(Debug, Clone)]
pub struct TrackMixerState {
    pub info: AudioTrackInfo,
    pub muted: bool,
    /// Relative volume percentage (`0.0..=200.0`, default `100.0`).
    pub volume_pct: f32,
}

impl TrackMixerState {
    pub fn from_info(info: AudioTrackInfo) -> Self {
        Self {
            info,
            muted: false,
            volume_pct: 100.0,
        }
    }

    pub fn is_active(&self) -> bool {
        !self.muted && self.volume_pct > 0.5
    }
}

fn preset_button_label(preset: EditorCompressionPreset) -> &'static str {
    match preset {
        EditorCompressionPreset::DiscordFree => "Compress <10 MB",
        EditorCompressionPreset::Target25Mb => "Compress 25 MB",
        EditorCompressionPreset::DiscordNitro => "Compress 48 MB",
    }
}

fn preset_compact_button_label(preset: EditorCompressionPreset) -> &'static str {
    match preset {
        EditorCompressionPreset::DiscordFree => "<10 MB",
        EditorCompressionPreset::Target25Mb => "25 MB",
        EditorCompressionPreset::DiscordNitro => "48 MB",
    }
}

/// Lightweight reversible snapshot of per-clip editor adjustments (ZERO decoded video frames).
#[derive(Debug, Clone, PartialEq)]
struct EditorSnapshot {
    trim_in_secs: f64,
    trim_out_secs: f64,
    snap_in_to_keyframe: bool,
    loop_selection: bool,
    master_volume_pct: f32,
    compress_preset: EditorCompressionPreset,
    custom_target_mb: Option<f64>,
    target_mb: f64,
    export_mode: EditorExportMode,
    compress_use_trim: bool,
    compress_mix_audio: bool,
    /// `(track_id, muted, volume_pct)` per audio track.
    tracks: Vec<(u8, bool, f32)>,
}

/// Bounded per-clip undo/redo history with continuous-drag coalescing.
#[derive(Debug, Default)]
struct EditorHistory {
    undo: VecDeque<EditorSnapshot>,
    redo: Vec<EditorSnapshot>,
    active_drag_snapshot: Option<EditorSnapshot>,
}

impl EditorHistory {
    fn new() -> Self {
        Self::default()
    }

    fn reset(&mut self) {
        self.undo.clear();
        self.redo.clear();
        self.active_drag_snapshot = None;
    }

    fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    #[cfg(test)]
    fn undo_len(&self) -> usize {
        self.undo.len()
    }

    #[cfg(test)]
    fn redo_len(&self) -> usize {
        self.redo.len()
    }

    fn push_change(&mut self, before: EditorSnapshot, after: &EditorSnapshot) {
        if before == *after {
            return;
        }
        self.redo.clear();
        if self.undo.len() >= MAX_UNDO_HISTORY {
            self.undo.pop_front();
        }
        self.undo.push_back(before);
    }

    fn begin_drag(&mut self, current: EditorSnapshot) {
        if self.active_drag_snapshot.is_none() {
            self.active_drag_snapshot = Some(current);
        }
    }

    fn commit_drag(&mut self, current: &EditorSnapshot) {
        if let Some(before) = self.active_drag_snapshot.take() {
            self.push_change(before, current);
        }
    }

    fn undo(&mut self, current: EditorSnapshot) -> Option<EditorSnapshot> {
        self.active_drag_snapshot = None;
        let prev = self.undo.pop_back()?;
        self.redo.push(current);
        Some(prev)
    }

    fn redo(&mut self, current: EditorSnapshot) -> Option<EditorSnapshot> {
        self.active_drag_snapshot = None;
        let next = self.redo.pop()?;
        if self.undo.len() >= MAX_UNDO_HISTORY {
            self.undo.pop_front();
        }
        self.undo.push_back(current);
        Some(next)
    }
}

/// Events emitted by [`ClipEditor`] back to the main app shell (toasts, library refresh, tab nav).
#[derive(Debug, Clone)]
pub enum EditorEvent {
    ToastInfo(String),
    ToastSuccess(String),
    ToastSuccessWithFolder {
        message: String,
        folder_target: PathBuf,
    },
    ToastError(String),
    ClipExported(PathBuf),
    UploadToNestrip(PathBuf),
    RenameClip {
        old_path: PathBuf,
        new_stem: String,
    },
    ToggleFavorite(PathBuf),
    OpenClipInfo(PathBuf),
    SaveEditorPreferences(EditorPreferences),
    GoToLibrary,
    OpenLatestClip,
}

#[derive(Debug, Clone)]
enum ScreenshotAction {
    SavePng {
        screenshots_dir: PathBuf,
        source_stem: String,
    },
    CopyClipboard,
}

enum ScreenshotDone {
    Saved {
        path: PathBuf,
        width: u32,
        height: u32,
    },
    Copied {
        width: u32,
        height: u32,
    },
}

struct ActiveScreenshotJob {
    rx: Receiver<Result<ScreenshotDone>>,
}

struct DecodeRequest {
    generation: u64,
    request_id: u64,
    clip_path: PathBuf,
    timestamp_secs: f64,
    max_width: u32,
    ctx: Context,
}

struct DecodedPreview {
    generation: u64,
    request_id: u64,
    clip_path: PathBuf,
    timestamp_secs: f64,
    image: Result<ColorImage>,
}

/// Single-slot latest-request coalescing frame decoder worker.
///
/// Overwriting `pending` ensures scrubbing the timeline never builds a decode backlog, and
/// `min_valid_generation` lets the worker skip stale queued requests immediately.
struct PreviewDecoderWorker {
    pending: Arc<(Mutex<Option<DecodeRequest>>, Condvar)>,
    min_valid_generation: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
    result_rx: Receiver<DecodedPreview>,
    next_id: AtomicU64,
    handle: Option<JoinHandle<()>>,
}

impl PreviewDecoderWorker {
    fn new() -> Self {
        let pending = Arc::new((Mutex::new(None::<DecodeRequest>), Condvar::new()));
        let min_valid_generation = Arc::new(AtomicU64::new(0));
        let shutdown = Arc::new(AtomicBool::new(false));
        let (result_tx, result_rx) = unbounded::<DecodedPreview>();

        let worker_pending = Arc::clone(&pending);
        let worker_min_gen = Arc::clone(&min_valid_generation);
        let worker_shutdown = Arc::clone(&shutdown);

        let handle = thread::Builder::new()
            .name("cliprs-preview".to_string())
            .spawn(move || {
                run_preview_decoder_loop(
                    worker_pending,
                    worker_min_gen,
                    worker_shutdown,
                    result_tx,
                );
            })
            .ok();

        Self {
            pending,
            min_valid_generation,
            shutdown,
            result_rx,
            next_id: AtomicU64::new(1),
            handle,
        }
    }

    fn cancel_pending(&self, new_min_generation: u64) {
        self.min_valid_generation
            .store(new_min_generation, Ordering::Release);
        let (lock, _) = &*self.pending;
        *lock.lock() = None;
    }

    fn request(
        &self,
        generation: u64,
        clip_path: PathBuf,
        timestamp_secs: f64,
        ctx: Context,
    ) -> u64 {
        let request_id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (lock, cvar) = &*self.pending;
        let mut slot = lock.lock();
        *slot = Some(DecodeRequest {
            generation,
            request_id,
            clip_path,
            timestamp_secs,
            max_width: PREVIEW_MAX_WIDTH,
            ctx,
        });
        cvar.notify_one();
        request_id
    }

    fn try_recv(&self) -> Option<DecodedPreview> {
        self.result_rx.try_recv().ok()
    }
}

impl Drop for PreviewDecoderWorker {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let (lock, cvar) = &*self.pending;
        let _guard = lock.lock();
        cvar.notify_all();
        drop(_guard);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn run_preview_decoder_loop(
    pending: Arc<(Mutex<Option<DecodeRequest>>, Condvar)>,
    min_valid_generation: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
    result_tx: Sender<DecodedPreview>,
) {
    let (lock, cvar) = &*pending;
    loop {
        let req = {
            let mut slot = lock.lock();
            while slot.is_none() && !shutdown.load(Ordering::Acquire) {
                cvar.wait(&mut slot);
            }
            if shutdown.load(Ordering::Acquire) {
                return;
            }
            slot.take()
        };

        let Some(req) = req else {
            continue;
        };

        if req.generation < min_valid_generation.load(Ordering::Acquire) {
            continue;
        }

        let image = extract_preview_frame_rgba(&req.clip_path, req.timestamp_secs, req.max_width)
            .map(|frame| {
                ColorImage::from_rgba_unmultiplied(
                    [frame.width as usize, frame.height as usize],
                    &frame.rgba,
                )
            });

        // Skip sending if superseded while decoding.
        if req.generation < min_valid_generation.load(Ordering::Acquire) {
            continue;
        }

        let _ = result_tx.send(DecodedPreview {
            generation: req.generation,
            request_id: req.request_id,
            clip_path: req.clip_path,
            timestamp_secs: req.timestamp_secs,
            image,
        });
        req.ctx.request_repaint();
    }
}

struct ActiveCompressJob {
    output_path: PathBuf,
    progress_bits: Arc<AtomicU32>,
    rx: Receiver<Result<CompressReport>>,
}

struct ActiveTrimJob {
    output_path: PathBuf,
    rx: Receiver<Result<TrimReport>>,
}

struct AudioDecodeResult {
    generation: u64,
    clip_path: PathBuf,
    result: Result<DecodedAudioTracks>,
}

enum StreamCommand {
    Start {
        generation: u64,
        clip_path: PathBuf,
        start_secs: f64,
        ctx: Context,
    },
    Stop,
}

enum StreamedVideoFrame {
    Frame {
        generation: u64,
        timestamp_secs: f64,
        image: ColorImage,
    },
    Eof {
        generation: u64,
    },
    Error {
        generation: u64,
        message: String,
    },
}

/// Shared atomic playback window parameters updated live while streaming video.
struct PlaybackStreamParams {
    trim_in_us: AtomicU64,
    trim_out_us: AtomicU64,
    loop_selection: AtomicBool,
    playhead_us: AtomicU64,
    is_buffering: AtomicBool,
}

impl PlaybackStreamParams {
    fn new(trim_in_secs: f64, trim_out_secs: f64, loop_selection: bool) -> Self {
        Self {
            trim_in_us: AtomicU64::new(secs_to_micros(trim_in_secs)),
            trim_out_us: AtomicU64::new(secs_to_micros(trim_out_secs)),
            loop_selection: AtomicBool::new(loop_selection),
            playhead_us: AtomicU64::new(0),
            is_buffering: AtomicBool::new(true),
        }
    }

    fn update(&self, trim_in_secs: f64, trim_out_secs: f64, loop_selection: bool) {
        self.trim_in_us
            .store(secs_to_micros(trim_in_secs), Ordering::Release);
        self.trim_out_us
            .store(secs_to_micros(trim_out_secs), Ordering::Release);
        self.loop_selection.store(loop_selection, Ordering::Release);
    }

    fn update_playhead(&self, playhead_secs: f64, is_buffering: bool) {
        self.playhead_us
            .store(secs_to_micros(playhead_secs), Ordering::Release);
        self.is_buffering.store(is_buffering, Ordering::Release);
    }

    fn trim_out_secs(&self) -> f64 {
        self.trim_out_us.load(Ordering::Acquire) as f64 / 1_000_000.0
    }

    fn playhead_secs(&self) -> f64 {
        self.playhead_us.load(Ordering::Acquire) as f64 / 1_000_000.0
    }

    fn is_buffering(&self) -> bool {
        self.is_buffering.load(Ordering::Acquire)
    }
}

fn secs_to_micros(secs: f64) -> u64 {
    if secs.is_finite() && secs > 0.0 {
        (secs * 1_000_000.0).round() as u64
    } else {
        0
    }
}

/// Persistent single-thread streaming video worker backed by [`ContinuousVideoDecoder`].
///
/// Uses a coalesced command slot and monotonic `active_generation` counter so seeking, pausing,
/// looping, switching clips, or closing clips NEVER blocks the UI thread on `JoinHandle::join`,
/// NEVER leaks decoder threads, and strictly discards frames from superseded generations.
struct ContinuousPlaybackWorker {
    cmd_slot: Arc<(Mutex<Option<StreamCommand>>, Condvar)>,
    active_generation: Arc<AtomicU64>,
    params: Arc<PlaybackStreamParams>,
    shutdown: Arc<AtomicBool>,
    rx: Receiver<StreamedVideoFrame>,
    queued: Option<(u64, f64, ColorImage)>,
    current_generation: u64,
    failed: bool,
    eof: bool,
    handle: Option<JoinHandle<()>>,
}

impl ContinuousPlaybackWorker {
    fn new() -> Self {
        let cmd_slot = Arc::new((Mutex::new(None::<StreamCommand>), Condvar::new()));
        let active_generation = Arc::new(AtomicU64::new(0));
        let params = Arc::new(PlaybackStreamParams::new(0.0, 0.0, false));
        let shutdown = Arc::new(AtomicBool::new(false));
        let (_tx, rx) = bounded::<StreamedVideoFrame>(PLAYBACK_STREAM_BUFFER_FRAMES);

        Self {
            cmd_slot,
            active_generation,
            params,
            shutdown,
            rx,
            queued: None,
            current_generation: 0,
            failed: false,
            eof: false,
            handle: None,
        }
    }

    fn ensure_thread_started(&mut self) {
        if self.handle.is_some() {
            return;
        }
        let (tx, rx) = bounded::<StreamedVideoFrame>(PLAYBACK_STREAM_BUFFER_FRAMES);
        self.rx = rx;
        let cmd_slot = Arc::clone(&self.cmd_slot);
        let active_gen = Arc::clone(&self.active_generation);
        let params = Arc::clone(&self.params);
        let shutdown = Arc::clone(&self.shutdown);
        self.handle = thread::Builder::new()
            .name("cliprs-playback".to_string())
            .spawn(move || {
                run_persistent_playback_loop(cmd_slot, active_gen, params, shutdown, tx);
            })
            .ok();
    }

    #[allow(clippy::too_many_arguments)]
    fn start(
        &mut self,
        generation: u64,
        clip_path: PathBuf,
        start_secs: f64,
        trim_in_secs: f64,
        trim_out_secs: f64,
        loop_selection: bool,
        ctx: Context,
    ) {
        self.ensure_thread_started();
        self.current_generation = generation;
        self.queued = None;
        self.failed = self.handle.is_none();
        self.eof = false;
        self.params
            .update(trim_in_secs, trim_out_secs, loop_selection);
        self.params.update_playhead(start_secs.max(0.0), true);
        self.active_generation.store(generation, Ordering::Release);

        // Drain any stale frames already sitting in the channel so the worker never stalls on full.
        while self.rx.try_recv().is_ok() {}

        let (lock, cvar) = &*self.cmd_slot;
        let mut slot = lock.lock();
        *slot = Some(StreamCommand::Start {
            generation,
            clip_path,
            start_secs: start_secs.max(0.0),
            ctx,
        });
        cvar.notify_one();
    }

    fn stop(&mut self, next_invalidating_generation: u64) {
        self.current_generation = next_invalidating_generation;
        self.queued = None;
        self.eof = false;
        self.failed = false;
        self.active_generation
            .store(next_invalidating_generation, Ordering::Release);
        let (lock, cvar) = &*self.cmd_slot;
        let mut slot = lock.lock();
        *slot = Some(StreamCommand::Stop);
        cvar.notify_one();
        while self.rx.try_recv().is_ok() {}
    }

    fn update_params(&self, trim_in_secs: f64, trim_out_secs: f64, loop_selection: bool) {
        self.params
            .update(trim_in_secs, trim_out_secs, loop_selection);
    }

    fn update_playhead(&self, playhead_secs: f64, is_buffering: bool) {
        self.params.update_playhead(playhead_secs, is_buffering);
    }

    /// Pop the latest decoded frame matching `expected_gen` whose presentation timestamp is due.
    ///
    /// When `accept_first_for_buffering` is `true`, immediately returns the very first frame for
    /// `expected_gen` so playback clocking begins locked to actual decoded video.
    fn poll_frame_for_timestamp(
        &mut self,
        expected_gen: u64,
        target_ts: f64,
        accept_first_for_buffering: bool,
        min_frame_ts: Option<f64>,
    ) -> Option<(f64, ColorImage)> {
        if self.failed {
            return None;
        }

        let mut best: Option<(f64, ColorImage)> = None;

        // First inspect any buffered lookahead frame from the active generation.
        if let Some((q_gen, q_ts, _)) = self.queued.as_ref() {
            if *q_gen != expected_gen {
                self.queued = None;
            } else if accept_first_for_buffering || *q_ts <= target_ts + PRESENT_TOLERANCE_SECS {
                if let Some((_, ts, img)) = self.queued.take() {
                    if accept_first_for_buffering || min_frame_ts.is_none_or(|m| ts + 1e-4 >= m) {
                        best = Some((ts, img));
                        if accept_first_for_buffering {
                            return best;
                        }
                    }
                }
            } else {
                // Future frame isn't due yet — wait until playhead reaches it.
                return None;
            }
        }

        loop {
            match self.rx.try_recv() {
                Ok(StreamedVideoFrame::Frame {
                    generation,
                    timestamp_secs,
                    image,
                }) => {
                    if generation != expected_gen {
                        continue;
                    }
                    if accept_first_for_buffering {
                        return Some((timestamp_secs, image));
                    }
                    if timestamp_secs <= target_ts + PRESENT_TOLERANCE_SECS {
                        if min_frame_ts.is_none_or(|m| timestamp_secs + 1e-4 >= m) {
                            best = Some((timestamp_secs, image));
                        }
                    } else {
                        self.queued = Some((generation, timestamp_secs, image));
                        break;
                    }
                }
                Ok(StreamedVideoFrame::Eof { generation }) => {
                    if generation == expected_gen {
                        self.eof = true;
                        break;
                    }
                }
                Ok(StreamedVideoFrame::Error {
                    generation,
                    message,
                }) => {
                    if generation == expected_gen {
                        tracing::debug!(
                            error = %message,
                            "continuous video decoder failed; falling back to single-frame preview"
                        );
                        self.failed = true;
                        break;
                    }
                }
                Err(crossbeam_channel::TryRecvError::Empty) => break,
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    self.eof = true;
                    break;
                }
            }
        }

        best
    }
}

impl Drop for ContinuousPlaybackWorker {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.active_generation.fetch_add(1, Ordering::SeqCst);
        let (lock, cvar) = &*self.cmd_slot;
        *lock.lock() = Some(StreamCommand::Stop);
        cvar.notify_all();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn send_frame_interruptible(
    tx: &Sender<StreamedVideoFrame>,
    mut msg: StreamedVideoFrame,
    generation: u64,
    active_generation: &AtomicU64,
    shutdown: &AtomicBool,
) -> bool {
    loop {
        if shutdown.load(Ordering::Acquire)
            || active_generation.load(Ordering::Acquire) != generation
        {
            return false;
        }
        match tx.try_send(msg) {
            Ok(()) => return true,
            Err(TrySendError::Full(returned)) => {
                msg = returned;
                thread::sleep(Duration::from_millis(2));
            }
            Err(TrySendError::Disconnected(_)) => return false,
        }
    }
}

fn run_persistent_playback_loop(
    cmd_slot: Arc<(Mutex<Option<StreamCommand>>, Condvar)>,
    active_generation: Arc<AtomicU64>,
    params: Arc<PlaybackStreamParams>,
    shutdown: Arc<AtomicBool>,
    tx: Sender<StreamedVideoFrame>,
) {
    let (lock, cvar) = &*cmd_slot;
    loop {
        let cmd = {
            let mut slot = lock.lock();
            while slot.is_none() && !shutdown.load(Ordering::Acquire) {
                cvar.wait(&mut slot);
            }
            if shutdown.load(Ordering::Acquire) {
                return;
            }
            slot.take()
        };

        let Some(StreamCommand::Start {
            generation,
            clip_path,
            start_secs,
            ctx,
        }) = cmd
        else {
            continue;
        };

        if active_generation.load(Ordering::Acquire) != generation
            || shutdown.load(Ordering::Acquire)
        {
            continue;
        }

        let mut decoder = match ContinuousVideoDecoder::open(
            &clip_path,
            start_secs,
            PREVIEW_MAX_WIDTH,
            PLAYBACK_STREAM_FPS,
        ) {
            Ok(dec) => dec,
            Err(err) => {
                if active_generation.load(Ordering::Acquire) == generation {
                    let _ = send_frame_interruptible(
                        &tx,
                        StreamedVideoFrame::Error {
                            generation,
                            message: err.to_string(),
                        },
                        generation,
                        &active_generation,
                        &shutdown,
                    );
                    ctx.request_repaint();
                }
                continue;
            }
        };

        let (out_w, out_h) = decoder.dimensions();
        tracing::info!(
            backend = decoder.backend_name(),
            width = out_w,
            height = out_h,
            fps = decoder.effective_fps(),
            start_secs,
            path = %clip_path.display(),
            "continuous video preview stream opened"
        );

        let mut emitted_any = false;
        while !shutdown.load(Ordering::Acquire)
            && active_generation.load(Ordering::Acquire) == generation
        {
            // When decoding lags behind the live playback clock, skip overdue frames BEFORE
            // color conversion, downscaling, or ColorImage allocation.
            let next = if emitted_any && !params.is_buffering() {
                let target_ts = (params.playhead_secs() - 0.015).max(0.0);
                decoder.next_frame_at_or_after(target_ts)
            } else {
                decoder.next_frame()
            };
            match next {
                Ok(Some(timed)) => {
                    if active_generation.load(Ordering::Acquire) != generation {
                        break;
                    }
                    let trim_out = params.trim_out_secs();
                    if trim_out > 0.0 && timed.timestamp_secs > trim_out + 0.035 {
                        let _ = send_frame_interruptible(
                            &tx,
                            StreamedVideoFrame::Eof { generation },
                            generation,
                            &active_generation,
                            &shutdown,
                        );
                        ctx.request_repaint();
                        break;
                    }

                    let img = ColorImage::from_rgba_unmultiplied(
                        [timed.frame.width as usize, timed.frame.height as usize],
                        &timed.frame.rgba,
                    );
                    if !send_frame_interruptible(
                        &tx,
                        StreamedVideoFrame::Frame {
                            generation,
                            timestamp_secs: timed.timestamp_secs,
                            image: img,
                        },
                        generation,
                        &active_generation,
                        &shutdown,
                    ) {
                        break;
                    }
                    emitted_any = true;
                    ctx.request_repaint();
                }
                Ok(None) => {
                    let _ = send_frame_interruptible(
                        &tx,
                        StreamedVideoFrame::Eof { generation },
                        generation,
                        &active_generation,
                        &shutdown,
                    );
                    ctx.request_repaint();
                    break;
                }
                Err(err) => {
                    let _ = send_frame_interruptible(
                        &tx,
                        StreamedVideoFrame::Error {
                            generation,
                            message: err.to_string(),
                        },
                        generation,
                        &active_generation,
                        &shutdown,
                    );
                    ctx.request_repaint();
                    break;
                }
            }
        }
        // `decoder` is dropped immediately here, releasing file handles before waiting for next command.
    }
}

/// Interactive clip player, trimmer, audio mixer, and export controller.
pub struct ClipEditor {
    clip: Option<LibraryClip>,
    is_current_favorite: bool,
    screenshots_dir: Option<PathBuf>,
    save_screenshot_hotkey: Option<String>,
    preview_texture: Option<TextureHandle>,
    preview_timestamp_secs: f64,
    preview_error: Option<String>,
    last_requested_ts: Option<f64>,
    last_request_id: u64,
    min_valid_request_id: u64,
    last_displayed_request_id: u64,
    /// Monotonic counter invalidated on every seek, pause, play start, loop wrap, trim drag
    /// boundary, clip switch, or close so stale async decode results are ALWAYS discarded.
    seek_generation: u64,
    /// Monotonic counter identifying the active continuous playback stream pass.
    stream_generation: u64,
    is_playing: bool,
    /// `true` after Play / Seek-while-playing / Loop wrap until the first frame of the active
    /// `stream_generation` arrives (prevents timeline/audio advancing over a frozen preview).
    playback_buffering: bool,
    buffering_started_at: Option<Instant>,
    audio_started_for_pass: bool,
    resume_playback_after_scrub: bool,
    last_play_tick: Option<Instant>,
    playhead_secs: f64,
    trim_in_secs: f64,
    trim_out_secs: f64,
    snap_in_to_keyframe: bool,
    loop_selection: bool,
    playback_speed: f64,
    master_volume_pct: f32,
    drag_mode: TimelineDragMode,
    tracks: Vec<TrackMixerState>,
    compress_preset: EditorCompressionPreset,
    custom_target_mb: Option<f64>,
    target_mb: f64,
    export_mode: EditorExportMode,
    compress_use_trim: bool,
    compress_mix_audio: bool,
    show_compress_options: bool,
    show_screenshot_menu: bool,
    prefs_dirty_since: Option<Instant>,
    pending_rename: Option<(PathBuf, String)>,
    history: EditorHistory,
    active_track_drag_snapshot: Option<EditorSnapshot>,
    active_master_drag_snapshot: Option<EditorSnapshot>,
    decoder: PreviewDecoderWorker,
    playback_worker: ContinuousPlaybackWorker,
    audio_preview: LiveAudioPreview,
    audio_decode_gen: u64,
    audio_decode_tx: Sender<AudioDecodeResult>,
    audio_decode_rx: Receiver<AudioDecodeResult>,
    active_screenshot: Option<ActiveScreenshotJob>,
    active_compress: Option<ActiveCompressJob>,
    active_trim: Option<ActiveTrimJob>,
}

impl ClipEditor {
    pub fn new() -> Self {
        let (audio_decode_tx, audio_decode_rx) = unbounded();
        let default_prefs = EditorPreferences::default();
        Self {
            clip: None,
            is_current_favorite: false,
            screenshots_dir: None,
            save_screenshot_hotkey: None,
            preview_texture: None,
            preview_timestamp_secs: 0.0,
            preview_error: None,
            last_requested_ts: None,
            last_request_id: 0,
            min_valid_request_id: 0,
            last_displayed_request_id: 0,
            seek_generation: 0,
            stream_generation: 0,
            is_playing: false,
            playback_buffering: false,
            buffering_started_at: None,
            audio_started_for_pass: false,
            resume_playback_after_scrub: false,
            last_play_tick: None,
            playhead_secs: 0.0,
            trim_in_secs: 0.0,
            trim_out_secs: 0.0,
            snap_in_to_keyframe: default_prefs.keyframe_snapping,
            loop_selection: default_prefs.loop_selection,
            playback_speed: 1.0,
            master_volume_pct: default_prefs.preview_volume_pct,
            drag_mode: TimelineDragMode::None,
            tracks: Vec::new(),
            compress_preset: default_prefs.compression_preset,
            custom_target_mb: default_prefs.custom_target_mb,
            target_mb: default_prefs.effective_target_mb(),
            export_mode: default_prefs.export_mode,
            compress_use_trim: true,
            compress_mix_audio: true,
            show_compress_options: false,
            show_screenshot_menu: false,
            prefs_dirty_since: None,
            pending_rename: None,
            history: EditorHistory::new(),
            active_track_drag_snapshot: None,
            active_master_drag_snapshot: None,
            decoder: PreviewDecoderWorker::new(),
            playback_worker: ContinuousPlaybackWorker::new(),
            audio_preview: LiveAudioPreview::new(),
            audio_decode_gen: 0,
            audio_decode_tx,
            audio_decode_rx,
            active_screenshot: None,
            active_compress: None,
            active_trim: None,
        }
    }

    /// Apply persisted [`EditorPreferences`] (compression preset, export mode, keyframe snapping,
    /// loop selection, preview master volume). Does NOT carry over temporary trim positions or
    /// per-track mute states.
    pub fn apply_preferences(&mut self, prefs: &EditorPreferences) {
        self.compress_preset = prefs.compression_preset;
        self.custom_target_mb = prefs.custom_target_mb;
        self.target_mb = prefs.effective_target_mb();
        self.export_mode = prefs.export_mode;
        self.snap_in_to_keyframe = prefs.keyframe_snapping;
        self.loop_selection = prefs.loop_selection;
        self.master_volume_pct = if prefs.preview_volume_pct.is_finite() {
            prefs.preview_volume_pct.clamp(0.0, 200.0)
        } else {
            100.0
        };
        self.prefs_dirty_since = None;
        self.sync_audio_params();
    }

    /// Snapshot the current persistent editor preferences.
    pub fn current_preferences(&self) -> EditorPreferences {
        EditorPreferences {
            compression_preset: self.compress_preset,
            custom_target_mb: self.custom_target_mb,
            export_mode: self.export_mode,
            keyframe_snapping: self.snap_in_to_keyframe,
            loop_selection: self.loop_selection,
            preview_volume_pct: self.master_volume_pct.clamp(0.0, 200.0),
        }
    }

    fn mark_preferences_dirty(&mut self) {
        self.prefs_dirty_since = Some(Instant::now());
    }

    fn flush_preferences_if_due(&mut self, events: &mut Vec<EditorEvent>, force: bool) {
        let Some(dirty_at) = self.prefs_dirty_since else {
            return;
        };
        if force || dirty_at.elapsed() >= PREF_SAVE_DEBOUNCE {
            self.prefs_dirty_since = None;
            events.push(EditorEvent::SaveEditorPreferences(
                self.current_preferences(),
            ));
        }
    }

    /// Configure the destination folder used for full-resolution PNG screenshots.
    pub fn set_screenshots_dir(&mut self, dir: PathBuf) {
        self.screenshots_dir = Some(dir);
    }

    /// Configure the optional `save_screenshot` hotkey string displayed in tooltips.
    pub fn set_save_screenshot_hotkey(&mut self, hotkey: Option<String>) {
        self.save_screenshot_hotkey = hotkey.filter(|s| !s.trim().is_empty());
    }

    /// Sync the reflected favorite state for the currently opened clip.
    pub fn set_current_clip_favorite(&mut self, is_favorite: bool) {
        self.is_current_favorite = is_favorite;
    }

    /// Returns `true` when undo history contains at least one entry for the active clip.
    pub fn can_undo(&self) -> bool {
        self.history.can_undo()
    }

    /// Returns `true` when redo history contains at least one entry for the active clip.
    pub fn can_redo(&self) -> bool {
        self.history.can_redo()
    }

    fn capture_snapshot(&self) -> EditorSnapshot {
        EditorSnapshot {
            trim_in_secs: self.trim_in_secs,
            trim_out_secs: self.trim_out_secs,
            snap_in_to_keyframe: self.snap_in_to_keyframe,
            loop_selection: self.loop_selection,
            master_volume_pct: self.master_volume_pct,
            compress_preset: self.compress_preset,
            custom_target_mb: self.custom_target_mb,
            target_mb: self.target_mb,
            export_mode: self.export_mode,
            compress_use_trim: self.compress_use_trim,
            compress_mix_audio: self.compress_mix_audio,
            tracks: self
                .tracks
                .iter()
                .map(|t| (t.info.track_id, t.muted, t.volume_pct))
                .collect(),
        }
    }

    fn apply_snapshot(&mut self, snap: EditorSnapshot, ctx: &Context) {
        let prev_prefs = self.current_preferences();
        let duration = self
            .clip
            .as_ref()
            .map(|c| c.probe.duration_secs.max(0.0))
            .unwrap_or(0.0);
        let (ti, to) = clamp_trim_range(snap.trim_in_secs, snap.trim_out_secs, duration);
        self.trim_in_secs = ti;
        self.trim_out_secs = to;
        self.snap_in_to_keyframe = snap.snap_in_to_keyframe;
        self.loop_selection = snap.loop_selection;
        self.master_volume_pct = snap.master_volume_pct.clamp(0.0, 200.0);
        self.compress_preset = snap.compress_preset;
        self.custom_target_mb = snap.custom_target_mb;
        self.target_mb = snap.target_mb;
        self.export_mode = snap.export_mode;
        self.compress_use_trim = snap.compress_use_trim;
        self.compress_mix_audio = snap.compress_mix_audio;
        for (track_id, muted, volume_pct) in snap.tracks {
            if let Some(track) = self.tracks.iter_mut().find(|t| t.info.track_id == track_id) {
                track.muted = muted;
                track.volume_pct = volume_pct.clamp(0.0, 200.0);
            }
        }
        if self.playhead_secs < ti || self.playhead_secs > to {
            let target = self.playhead_secs.clamp(ti, to);
            self.seek_to(target, ctx, true);
        } else {
            self.sync_audio_params();
        }
        if self.current_preferences() != prev_prefs {
            self.mark_preferences_dirty();
        }
    }

    /// Undo the last reversible edit on the currently loaded clip.
    pub fn undo(&mut self, ctx: &Context) -> bool {
        if self.clip.is_none() {
            return false;
        }
        let current = self.capture_snapshot();
        if let Some(prev) = self.history.undo(current) {
            self.apply_snapshot(prev, ctx);
            true
        } else {
            false
        }
    }

    /// Redo the last undone edit on the currently loaded clip.
    pub fn redo(&mut self, ctx: &Context) -> bool {
        if self.clip.is_none() {
            return false;
        }
        let current = self.capture_snapshot();
        if let Some(next) = self.history.redo(current) {
            self.apply_snapshot(next, ctx);
            true
        } else {
            false
        }
    }

    /// Returns `true` when clip preview playback is actively running or buffering to play.
    pub fn is_playing(&self) -> bool {
        self.is_playing && self.clip.is_some()
    }

    /// Returns `true` when an editor modal dialog (e.g. rename clip) is currently open.
    pub fn has_modal_open(&self) -> bool {
        self.pending_rename.is_some()
    }

    fn invalidate_pending_preview_decodes(&mut self) -> u64 {
        self.seek_generation = self.seek_generation.wrapping_add(1).max(1);
        self.min_valid_request_id = self.last_request_id.saturating_add(1);
        self.last_displayed_request_id = 0;
        self.decoder.cancel_pending(self.seek_generation);
        self.seek_generation
    }

    /// Stop active video/audio preview playback immediately (e.g. when hiding to tray or renaming).
    /// Non-blocking: never joins the decoder thread on the UI thread.
    pub fn stop_playback(&mut self) {
        self.is_playing = false;
        self.playback_buffering = false;
        self.buffering_started_at = None;
        self.audio_started_for_pass = false;
        self.last_play_tick = None;
        self.stream_generation = self.stream_generation.wrapping_add(1).max(1);
        self.playback_worker.stop(self.stream_generation);
        self.invalidate_pending_preview_decodes();
        self.audio_preview.pause();
    }

    /// Release decoded preview audio PCM buffers and video texture (up to ~115 MiB/track) when
    /// hiding the window to tray. Reopening or resuming reloads cleanly from disk.
    pub fn release_audio_buffers(&mut self) {
        self.stop_playback();
        self.audio_decode_gen = self.audio_decode_gen.wrapping_add(1);
        self.audio_preview.clear();
        self.preview_texture = None;
    }

    /// Returns `true` when an async trim, compression, or screenshot job is currently in flight.
    pub fn has_active_job(&self) -> bool {
        self.active_compress.is_some()
            || self.active_trim.is_some()
            || self.active_screenshot.is_some()
    }

    /// Returns `true` when a clip is currently loaded in the editor.
    pub fn has_open_clip(&self) -> bool {
        self.clip.is_some()
    }

    /// Filesystem path of the clip currently loaded in the editor, if any.
    pub fn current_clip_path(&self) -> Option<&Path> {
        self.clip.as_ref().map(|c| c.metadata.path.as_path())
    }

    /// Returns `true` once at least one preview video frame texture has been decoded and uploaded.
    pub fn has_preview_frame(&self) -> bool {
        self.preview_texture.is_some()
    }

    /// Timestamp (in seconds) of the currently displayed preview frame texture.
    pub fn preview_timestamp_secs(&self) -> f64 {
        self.preview_timestamp_secs
    }

    /// Programmatically set the active `[In, Out]` trim window, clamped to the loaded clip duration.
    pub fn set_trim_range(&mut self, in_secs: f64, out_secs: f64) {
        if let Some(clip) = self.clip.as_ref() {
            let (ti, to) = clamp_trim_range(in_secs, out_secs, clip.probe.duration_secs);
            self.trim_in_secs = ti;
            self.trim_out_secs = to;
            self.sync_audio_params();
        }
    }

    /// Seek the playhead to `secs` and force an immediate preview frame decode.
    pub fn seek_to_timestamp(&mut self, secs: f64, ctx: &Context) {
        self.seek_to(secs, ctx, true);
    }

    /// Asynchronously extract the exact current frame at original resolution and save as PNG
    /// into the configured Screenshots subfolder.
    pub fn trigger_save_screenshot(&mut self, ctx: &Context) {
        let Some(clip) = self.clip.as_ref() else {
            return;
        };
        if self.active_screenshot.is_some() {
            return;
        }
        let clip_path = clip.metadata.path.clone();
        let source_stem = clip_path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "clip".to_string());
        let screenshots_dir = self.screenshots_dir.clone().unwrap_or_else(|| {
            clip_path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join("Screenshots")
        });
        let timestamp_secs = self
            .playhead_secs
            .clamp(0.0, clip.probe.duration_secs.max(0.0));
        self.spawn_screenshot_job(
            clip_path,
            timestamp_secs,
            ScreenshotAction::SavePng {
                screenshots_dir,
                source_stem,
            },
            ctx,
        );
    }

    /// Asynchronously extract the exact current frame at original resolution and copy to clipboard.
    pub fn trigger_copy_screenshot(&mut self, ctx: &Context) {
        let Some(clip) = self.clip.as_ref() else {
            return;
        };
        if self.active_screenshot.is_some() {
            return;
        }
        let clip_path = clip.metadata.path.clone();
        let timestamp_secs = self
            .playhead_secs
            .clamp(0.0, clip.probe.duration_secs.max(0.0));
        self.spawn_screenshot_job(
            clip_path,
            timestamp_secs,
            ScreenshotAction::CopyClipboard,
            ctx,
        );
    }

    fn spawn_screenshot_job(
        &mut self,
        clip_path: PathBuf,
        timestamp_secs: f64,
        action: ScreenshotAction,
        ctx: &Context,
    ) {
        let (tx, rx) = bounded::<Result<ScreenshotDone>>(1);
        let worker_ctx = ctx.clone();
        let _ = thread::Builder::new()
            .name("cliprs-screenshot".to_string())
            .spawn(move || {
                let res = (|| -> Result<ScreenshotDone> {
                    let frame = extract_full_resolution_frame_rgba(&clip_path, timestamp_secs)?;
                    match action {
                        ScreenshotAction::SavePng {
                            screenshots_dir,
                            source_stem,
                        } => {
                            let target = build_screenshot_path(&screenshots_dir, &source_stem);
                            let saved_path = save_frame_png(&frame, &target)?;
                            Ok(ScreenshotDone::Saved {
                                path: saved_path,
                                width: frame.width,
                                height: frame.height,
                            })
                        }
                        ScreenshotAction::CopyClipboard => {
                            copy_image_to_clipboard(frame.width, frame.height, &frame.rgba)?;
                            Ok(ScreenshotDone::Copied {
                                width: frame.width,
                                height: frame.height,
                            })
                        }
                    }
                })();
                let _ = tx.send(res);
                worker_ctx.request_repaint();
            });
        self.active_screenshot = Some(ActiveScreenshotJob { rx });
    }

    /// Load a clip from the library into the editor, decode its opening frame, and kick off
    /// background multi-track audio decoding for live synchronized preview playback.
    pub fn open_clip(&mut self, clip: LibraryClip, ctx: &Context) {
        self.stop_playback();
        self.resume_playback_after_scrub = false;
        self.audio_preview.clear();
        self.audio_decode_gen = self.audio_decode_gen.wrapping_add(1);
        self.history.reset();
        self.active_track_drag_snapshot = None;
        self.active_master_drag_snapshot = None;

        let duration = clip.probe.duration_secs.max(0.0);
        // Never carry over temporary trim positions or per-track mute states across clips.
        self.tracks = clip
            .probe
            .audio_tracks
            .iter()
            .cloned()
            .map(TrackMixerState::from_info)
            .collect();
        self.trim_in_secs = 0.0;
        self.trim_out_secs = duration;
        self.playhead_secs = 0.0;
        self.playback_speed = 1.0;
        self.drag_mode = TimelineDragMode::None;
        self.preview_texture = None;
        self.preview_error = None;
        self.last_requested_ts = None;
        self.preview_timestamp_secs = 0.0;
        self.show_compress_options = false;
        self.show_screenshot_menu = false;
        self.pending_rename = None;

        let path = clip.metadata.path.clone();
        let has_audio_tracks = !clip.probe.audio_tracks.is_empty();
        self.clip = Some(clip);
        self.invalidate_pending_preview_decodes();
        self.sync_audio_params();
        self.request_frame_at(path.clone(), 0.0, ctx);

        if has_audio_tracks {
            let gen = self.audio_decode_gen;
            let tx = self.audio_decode_tx.clone();
            let worker_ctx = ctx.clone();
            let _ = thread::Builder::new()
                .name("cliprs-audio-decode".to_string())
                .spawn(move || {
                    let result = decode_clip_audio_tracks(&path);
                    let _ = tx.send(AudioDecodeResult {
                        generation: gen,
                        clip_path: path,
                        result,
                    });
                    worker_ctx.request_repaint();
                });
        }
    }

    /// Update the open clip's path and metadata in place after a safe on-disk rename without
    /// discarding the loaded preview texture, trim handles, undo history, or decoded audio tracks.
    pub fn update_open_clip_after_rename(&mut self, old_path: &Path, updated_clip: LibraryClip) {
        let matches = self
            .clip
            .as_ref()
            .is_some_and(|c| c.metadata.path == old_path);
        if !matches {
            return;
        }
        self.stop_playback();
        self.clip = Some(updated_clip);
        if self
            .pending_rename
            .as_ref()
            .is_some_and(|(p, _)| p == old_path)
        {
            self.pending_rename = None;
        }
    }

    /// Close the currently loaded clip if its path matches `path` (e.g. after library deletion).
    ///
    /// Stops playback, clears cached preview state, invalidates pending frame decodes,
    /// clears undo history, and resets trim boundaries cleanly.
    pub fn close_if_path(&mut self, path: &Path) {
        let matches = self.clip.as_ref().is_some_and(|c| c.metadata.path == path);
        if !matches {
            return;
        }
        self.stop_playback();
        self.resume_playback_after_scrub = false;
        self.audio_preview.clear();
        self.audio_decode_gen = self.audio_decode_gen.wrapping_add(1);
        self.history.reset();
        self.active_track_drag_snapshot = None;
        self.active_master_drag_snapshot = None;
        self.clip = None;
        self.is_current_favorite = false;
        self.preview_texture = None;
        self.preview_timestamp_secs = 0.0;
        self.preview_error = None;
        self.last_requested_ts = None;
        self.invalidate_pending_preview_decodes();
        self.playhead_secs = 0.0;
        self.trim_in_secs = 0.0;
        self.trim_out_secs = 0.0;
        self.drag_mode = TimelineDragMode::None;
        self.tracks.clear();
        self.show_compress_options = false;
        self.show_screenshot_menu = false;
        self.pending_rename = None;
    }

    /// Push current per-track gains (scaled by preview master volume), mute flags, and trim/loop
    /// bounds to the live audio player and active continuous video stream worker.
    fn sync_audio_params(&self) {
        let master_scale = (self.master_volume_pct / 100.0).clamp(0.0, 2.0);
        let gains: Vec<f32> = self
            .tracks
            .iter()
            .map(|t| ((t.volume_pct / 100.0).clamp(0.0, 2.0) * master_scale).clamp(0.0, 2.0))
            .collect();
        let muted: Vec<bool> = self.tracks.iter().map(|t| t.muted).collect();
        self.audio_preview.set_track_levels(&gains, &muted);

        // Only let the audio callback self-loop when decoded audio covers the full trim window;
        // if audio ends early before a silent video tail, let the wall-clock loop wrap re-sync it.
        let audio_dur = self.audio_preview.duration_secs();
        let audio_loop = self.loop_selection
            && (!self.audio_preview.has_audio()
                || audio_dur >= (self.trim_out_secs - 0.15).max(0.0));
        self.audio_preview
            .set_trim_loop(self.trim_in_secs, self.trim_out_secs, audio_loop);
        self.audio_preview.set_playback_rate(self.playback_speed);
        self.playback_worker.update_params(
            self.trim_in_secs,
            self.trim_out_secs,
            self.loop_selection,
        );
    }

    fn upload_preview_image(&mut self, timestamp_secs: f64, img: ColorImage, ctx: &Context) {
        self.preview_timestamp_secs = timestamp_secs;
        self.preview_error = None;
        match self.preview_texture.as_mut() {
            Some(tex) => tex.set(img, TextureOptions::LINEAR),
            None => {
                self.preview_texture =
                    Some(ctx.load_texture("cliprs-editor-preview", img, TextureOptions::LINEAR));
            }
        }
    }

    /// Strictly filter and apply a single-frame decoded preview result.
    ///
    /// Rejects stale generations, wrong clip paths, frames arriving while continuous playback owns
    /// the viewport, and out-of-order request IDs. Returns `true` if applied.
    fn apply_decoded_preview(&mut self, decoded: DecodedPreview, ctx: &Context) -> bool {
        if self.is_playing {
            return false;
        }
        if decoded.generation != self.seek_generation {
            return false;
        }
        if decoded.request_id < self.min_valid_request_id {
            return false;
        }
        let matches_clip = self
            .clip
            .as_ref()
            .is_some_and(|c| c.metadata.path == decoded.clip_path);
        if !matches_clip {
            return false;
        }
        // When idle (not actively scrubbing a drag), accept only the exact final requested frame.
        if self.drag_mode == TimelineDragMode::None && decoded.request_id != self.last_request_id {
            return false;
        }
        if decoded.request_id < self.last_displayed_request_id {
            return false;
        }
        self.last_displayed_request_id = decoded.request_id;
        match decoded.image {
            Ok(img) => {
                self.upload_preview_image(decoded.timestamp_secs, img, ctx);
            }
            Err(err) => {
                self.preview_error = Some(match err {
                    ClipError::Editor(message) => message,
                    other => other.to_string(),
                });
            }
        }
        true
    }

    fn start_continuous_video_stream(&mut self, start_secs: f64, ctx: &Context) {
        let Some(clip_path) = self.clip.as_ref().map(|c| c.metadata.path.clone()) else {
            return;
        };
        // Invalidate any pending single-frame preview decode so it can never overwrite streamed frames.
        self.invalidate_pending_preview_decodes();

        self.stream_generation = self.stream_generation.wrapping_add(1).max(1);
        let gen = self.stream_generation;
        self.playback_buffering = true;
        self.buffering_started_at = Some(Instant::now());
        self.audio_started_for_pass = false;
        self.last_play_tick = None;
        self.audio_preview.pause();
        self.audio_preview.seek_secs(start_secs);
        self.playback_worker.start(
            gen,
            clip_path,
            start_secs,
            self.trim_in_secs,
            self.trim_out_secs,
            self.loop_selection,
            ctx.clone(),
        );
    }

    /// Advance wall-clock playback by `dt_secs`.
    ///
    /// When `loop_selection` is enabled, wraps `playhead_secs` seamlessly back to `trim_in_secs`
    /// upon reaching `trim_out_secs`; otherwise stops cleanly at `trim_out_secs`.
    /// Returns `true` if playback wrapped back to the start of the trim selection.
    fn tick_playback(&mut self, dt_secs: f64) -> bool {
        if !self.is_playing || self.clip.is_none() {
            self.is_playing = false;
            self.last_play_tick = None;
            return false;
        }

        let start = self.trim_in_secs.max(0.0);
        let limit = self.trim_out_secs.max(start);
        let span = limit - start;
        let speed = if self.playback_speed.is_finite() {
            self.playback_speed.clamp(0.25, 2.0)
        } else {
            1.0
        };
        self.playhead_secs += dt_secs.max(0.0) * speed;

        if self.playhead_secs >= limit {
            if self.loop_selection {
                if span > 1e-6 {
                    let overshoot = self.playhead_secs - limit;
                    self.playhead_secs = (start + (overshoot % span)).clamp(start, limit);
                } else {
                    self.playhead_secs = start;
                }
                return true;
            }
            self.playhead_secs = limit;
            self.is_playing = false;
            self.last_play_tick = None;
        }
        false
    }

    /// Poll background preview decoder, audio decode worker, continuous playback stream, and
    /// export jobs while synchronizing playhead with live audio or monotonic wall clock.
    pub fn poll_background(&mut self, ctx: &Context) -> Vec<EditorEvent> {
        let mut events = Vec::new();

        // 0. Flush any debounced editor preference updates cleanly.
        self.flush_preferences_if_due(&mut events, false);

        // 0b. Poll completed background multi-track audio decoding for the active clip.
        while let Ok(decoded_audio) = self.audio_decode_rx.try_recv() {
            let is_current = decoded_audio.generation == self.audio_decode_gen
                && self
                    .clip
                    .as_ref()
                    .is_some_and(|c| c.metadata.path == decoded_audio.clip_path);
            if !is_current {
                continue;
            }
            match decoded_audio.result {
                Ok(tracks) => {
                    let mixer = Arc::new(tracks.into_mixer());
                    self.audio_preview.load(mixer);
                    self.sync_audio_params();
                    self.audio_preview.seek_secs(self.playhead_secs);
                    // Only start live audio immediately if we are actively playing AND not waiting
                    // for the first decoded video frame to arrive.
                    if self.is_playing && !self.playback_buffering {
                        self.audio_preview.play();
                        self.audio_started_for_pass = self.audio_preview.is_output_available();
                        self.last_play_tick = Some(Instant::now());
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "failed to decode clip audio tracks; previewing silently"
                    );
                }
            }
        }

        // 1. Drain single-frame scrub preview results, strictly keeping only the newest valid one.
        let mut newest_preview: Option<DecodedPreview> = None;
        while let Some(decoded) = self.decoder.try_recv() {
            if self.is_playing {
                continue;
            }
            if decoded.generation != self.seek_generation
                || decoded.request_id < self.min_valid_request_id
                || self
                    .clip
                    .as_ref()
                    .is_none_or(|c| c.metadata.path != decoded.clip_path)
            {
                continue;
            }
            if newest_preview
                .as_ref()
                .is_none_or(|prev| decoded.request_id >= prev.request_id)
            {
                newest_preview = Some(decoded);
            }
        }

        if let Some(decoded) = newest_preview {
            let _ = self.apply_decoded_preview(decoded, ctx);
        }

        // 2. Synchronize active playback with live audio clock (or monotonic wall clock fallback)
        //    and present frames strictly matching `self.stream_generation`.
        if self.is_playing {
            if let Some((clip_path, clip_duration)) = self
                .clip
                .as_ref()
                .map(|c| (c.metadata.path.clone(), c.probe.duration_secs.max(0.0)))
            {
                self.sync_audio_params();
                let stream_gen = self.stream_generation;

                if self.playback_buffering {
                    let first_frame = self.playback_worker.poll_frame_for_timestamp(
                        stream_gen,
                        self.playhead_secs,
                        true,
                        None,
                    );
                    if let Some((frame_ts, img)) = first_frame {
                        self.upload_preview_image(frame_ts, img, ctx);
                        self.playback_buffering = false;
                        self.buffering_started_at = None;
                        self.last_play_tick = Some(Instant::now());
                        let clamped_ts = frame_ts
                            .clamp(self.trim_in_secs, self.trim_out_secs.max(self.trim_in_secs));
                        if (clamped_ts - self.playhead_secs).abs() > 0.05 {
                            self.playhead_secs = clamped_ts;
                        }
                        if self.audio_preview.has_audio() {
                            self.audio_preview.seek_secs(self.playhead_secs);
                            self.audio_preview.play();
                            self.audio_started_for_pass = self.audio_preview.is_output_available();
                        }
                        self.playback_worker
                            .update_playhead(self.playhead_secs, false);
                    } else if self.playback_worker.failed
                        || self.playback_worker.eof
                        || self
                            .buffering_started_at
                            .is_some_and(|t| t.elapsed() >= PLAYBACK_BUFFER_TIMEOUT)
                    {
                        self.playback_buffering = false;
                        self.buffering_started_at = None;
                        self.last_play_tick = Some(Instant::now());
                        if self.audio_preview.has_audio() {
                            self.audio_preview.seek_secs(self.playhead_secs);
                            self.audio_preview.play();
                            self.audio_started_for_pass = self.audio_preview.is_output_available();
                        }
                        self.playback_worker
                            .update_playhead(self.playhead_secs, false);
                        if self.playback_worker.failed {
                            let ts = self.playhead_secs;
                            self.request_frame_at_playing_fallback(clip_path, ts, ctx);
                        }
                    }
                } else {
                    let prev_playhead = self.playhead_secs;
                    let audio_dur = self.audio_preview.duration_secs();
                    let use_audio_clock = self.audio_started_for_pass
                        && self.audio_preview.is_output_available()
                        && self.audio_preview.has_audio()
                        && (audio_dur >= (self.trim_out_secs - 0.15).max(0.0)
                            || self.playhead_secs < (audio_dur - 0.05).max(0.0));

                    let mut wrapped = false;
                    let mut wall_clock_wrapped = false;
                    if use_audio_clock {
                        if !self.audio_preview.is_playing() {
                            let audio_ts = self
                                .audio_preview
                                .current_timestamp_secs()
                                .unwrap_or(self.playhead_secs);
                            let near_end = audio_ts >= (self.trim_out_secs - 0.25).max(0.0)
                                || self.playback_worker.eof;
                            if !self.loop_selection
                                && self.trim_out_secs <= audio_dur + 0.15
                                && near_end
                            {
                                self.playhead_secs = self.trim_out_secs.clamp(0.0, clip_duration);
                                self.stop_playback();
                                let ts = self.playhead_secs;
                                self.request_frame_at(clip_path.clone(), ts, ctx);
                            } else {
                                // Audio ended early or device hiccuped; continue seamlessly via wall clock.
                                let now = Instant::now();
                                let dt = self
                                    .last_play_tick
                                    .map(|prev| now.saturating_duration_since(prev).as_secs_f64())
                                    .unwrap_or(0.0)
                                    .min(0.1);
                                self.last_play_tick = Some(now);
                                wrapped = self.tick_playback(dt);
                                wall_clock_wrapped = wrapped;
                            }
                        } else if let Some(audio_ts) = self.audio_preview.current_timestamp_secs() {
                            let clamped = audio_ts.clamp(0.0, clip_duration);
                            if self.loop_selection && clamped + 0.25 < prev_playhead {
                                wrapped = true;
                            }
                            self.playhead_secs = clamped;
                            self.last_play_tick = Some(Instant::now());
                        }
                    } else {
                        let now = Instant::now();
                        let dt = self
                            .last_play_tick
                            .map(|prev| now.saturating_duration_since(prev).as_secs_f64())
                            .unwrap_or(0.0)
                            .min(0.1);
                        self.last_play_tick = Some(now);
                        wrapped = self.tick_playback(dt);
                        wall_clock_wrapped = wrapped;
                    }

                    if !self.is_playing {
                        // Playback reached trim_out cleanly under wall clock: decode exact end frame.
                        self.stop_playback();
                        let ts = self.playhead_secs.clamp(0.0, clip_duration);
                        self.request_frame_at(clip_path, ts, ctx);
                    } else if wrapped {
                        // Loop wrap: restart stream strictly at `trim_in` with a fresh generation so
                        // pre-wrap frames can NEVER flash or leak back into the viewport.
                        let restart_at = self.trim_in_secs.clamp(0.0, clip_duration);
                        self.playhead_secs = restart_at;
                        self.start_continuous_video_stream(restart_at, ctx);
                        if wall_clock_wrapped && self.audio_preview.has_audio() {
                            self.audio_preview.seek_secs(restart_at);
                        }
                    } else {
                        self.playback_worker
                            .update_playhead(self.playhead_secs, false);
                        let stream_failed = self.playback_worker.failed;
                        let min_ts = Some(self.preview_timestamp_secs);
                        let streamed_frame = self.playback_worker.poll_frame_for_timestamp(
                            stream_gen,
                            self.playhead_secs,
                            false,
                            min_ts,
                        );

                        if let Some((frame_ts, img)) = streamed_frame {
                            self.upload_preview_image(frame_ts, img, ctx);
                        } else if stream_failed {
                            // Graceful fallback to single-frame preview decoder if continuous decoder
                            // failed (e.g. missing ffmpeg on a non-Windows headless test host).
                            let should_decode = self.last_requested_ts.is_none_or(|ts| {
                                (self.playhead_secs - ts).abs() >= PLAYBACK_DECODE_STEP_SECS
                            });
                            if should_decode {
                                let ts = self.playhead_secs;
                                self.request_frame_at_playing_fallback(clip_path, ts, ctx);
                            }
                        }
                    }
                }
            } else {
                self.stop_playback();
            }
        }

        // 2b. Poll active async full-resolution screenshot extraction job.
        if let Some(job) = self.active_screenshot.as_ref() {
            match job.rx.try_recv() {
                Ok(Ok(ScreenshotDone::Saved {
                    path,
                    width,
                    height,
                })) => {
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.display().to_string());
                    events.push(EditorEvent::ToastSuccessWithFolder {
                        message: format!("Saved screenshot '{name}' ({width}×{height})"),
                        folder_target: path,
                    });
                    self.active_screenshot = None;
                }
                Ok(Ok(ScreenshotDone::Copied { width, height })) => {
                    events.push(EditorEvent::ToastSuccess(format!(
                        "Copied frame ({width}×{height}) to clipboard"
                    )));
                    self.active_screenshot = None;
                }
                Ok(Err(err)) => {
                    events.push(EditorEvent::ToastError(format!("Screenshot failed: {err}")));
                    self.active_screenshot = None;
                }
                Err(crossbeam_channel::TryRecvError::Empty) => {}
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    events.push(EditorEvent::ToastError(
                        "Screenshot worker disconnected unexpectedly".to_string(),
                    ));
                    self.active_screenshot = None;
                }
            }
        }

        // 3. Poll active lossless/precise trim job.
        if let Some(job) = self.active_trim.as_ref() {
            match job.rx.try_recv() {
                Ok(Ok(report)) => {
                    let mode = if report.lossless {
                        "lossless"
                    } else {
                        "precise"
                    };
                    let name = report
                        .output_path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| report.output_path.display().to_string());
                    events.push(EditorEvent::ToastSuccess(format!(
                        "Exported {mode} trim '{name}' ({}) in {} ms",
                        format_bytes(report.output_size_bytes),
                        report.elapsed.as_millis()
                    )));
                    events.push(EditorEvent::ClipExported(report.output_path));
                    self.active_trim = None;
                }
                Ok(Err(err)) => {
                    events.push(EditorEvent::ToastError(format!("Trim failed: {err}")));
                    self.active_trim = None;
                }
                Err(crossbeam_channel::TryRecvError::Empty) => {}
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    events.push(EditorEvent::ToastError(
                        "Trim worker disconnected unexpectedly".to_string(),
                    ));
                    self.active_trim = None;
                }
            }
        }

        // 4. Poll active Discord / target-MB compression job.
        if let Some(job) = self.active_compress.as_ref() {
            match job.rx.try_recv() {
                Ok(Ok(report)) => {
                    let name = report
                        .output_path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| report.output_path.display().to_string());
                    events.push(EditorEvent::ToastSuccess(format!(
                        "Compressed '{name}' to {} in {:.1}s",
                        format_bytes(report.output_size_bytes),
                        report.elapsed.as_secs_f64()
                    )));
                    events.push(EditorEvent::ClipExported(report.output_path));
                    self.active_compress = None;
                }
                Ok(Err(err)) => {
                    events.push(EditorEvent::ToastError(format!(
                        "Compression failed: {err}"
                    )));
                    self.active_compress = None;
                }
                Err(crossbeam_channel::TryRecvError::Empty) => {}
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    events.push(EditorEvent::ToastError(
                        "Compression worker disconnected unexpectedly".to_string(),
                    ));
                    self.active_compress = None;
                }
            }
        }

        events
    }

    fn request_frame_at(&mut self, clip_path: PathBuf, timestamp_secs: f64, ctx: &Context) {
        let clamped = timestamp_secs.max(0.0);
        self.last_requested_ts = Some(clamped);
        let gen = self.seek_generation;
        self.last_request_id = self.decoder.request(gen, clip_path, clamped, ctx.clone());
    }

    fn request_frame_at_playing_fallback(
        &mut self,
        clip_path: PathBuf,
        timestamp_secs: f64,
        ctx: &Context,
    ) {
        // Fallback path when ContinuousVideoDecoder fails to open: still keep generation tagged.
        self.last_requested_ts = Some(timestamp_secs.max(0.0));
        let gen = self.seek_generation;
        self.last_request_id =
            self.decoder
                .request(gen, clip_path, timestamp_secs.max(0.0), ctx.clone());
    }

    fn seek_to(&mut self, ts: f64, ctx: &Context, force_decode: bool) {
        let Some(clip) = self.clip.as_ref() else {
            return;
        };
        let duration = clip.probe.duration_secs.max(0.0);
        let clamped = ts.clamp(0.0, duration);
        let path = clip.metadata.path.clone();
        self.playhead_secs = clamped;
        self.audio_preview.seek_secs(clamped);

        if self.is_playing {
            // Never race single-frame preview decoder against continuous playback stream.
            self.sync_audio_params();
            self.start_continuous_video_stream(clamped, ctx);
            return;
        }

        let should_decode = force_decode
            || self
                .last_requested_ts
                .is_none_or(|prev| (clamped - prev).abs() >= SCRUB_DECODE_STEP_SECS);
        if should_decode {
            if force_decode {
                self.invalidate_pending_preview_decodes();
            }
            self.request_frame_at(path, clamped, ctx);
        }
    }

    fn toggle_play_pause(&mut self, ctx: &Context) {
        if self.clip.is_none() {
            return;
        }
        self.resume_playback_after_scrub = false;
        if self.is_playing {
            self.stop_playback();
        } else {
            // If playhead is outside or at the end of the trim window, restart from `trim_in`.
            let start = if self.playhead_secs < self.trim_in_secs
                || self.playhead_secs >= (self.trim_out_secs - 0.05).max(self.trim_in_secs)
            {
                self.playhead_secs = self.trim_in_secs;
                self.trim_in_secs
            } else {
                self.playhead_secs
            };
            self.is_playing = true;
            self.sync_audio_params();
            self.start_continuous_video_stream(start, ctx);
        }
    }

    fn set_trim_in_at_playhead(&mut self, clip: &LibraryClip, ctx: &Context) {
        let before = self.capture_snapshot();
        let raw_in = if self.snap_in_to_keyframe {
            snap_to_keyframe_before(self.playhead_secs, &clip.probe.keyframe_timestamps_secs)
        } else {
            self.playhead_secs
        };
        let (ti, to) = clamp_trim_range(raw_in, self.trim_out_secs, clip.probe.duration_secs);
        self.trim_in_secs = ti;
        self.trim_out_secs = to;
        let after = self.capture_snapshot();
        self.history.push_change(before, &after);
        if self.playhead_secs < ti {
            self.seek_to(ti, ctx, true);
        } else {
            self.sync_audio_params();
        }
    }

    fn set_trim_out_at_playhead(&mut self, clip: &LibraryClip, ctx: &Context) {
        let before = self.capture_snapshot();
        let (ti, to) = clamp_trim_range(
            self.trim_in_secs,
            self.playhead_secs,
            clip.probe.duration_secs,
        );
        self.trim_in_secs = ti;
        self.trim_out_secs = to;
        let after = self.capture_snapshot();
        self.history.push_change(before, &after);
        if self.playhead_secs > to {
            self.seek_to(to, ctx, true);
        } else {
            self.sync_audio_params();
        }
    }

    fn handle_editor_shortcuts(
        &mut self,
        clip: &LibraryClip,
        ctx: &Context,
        events: &mut Vec<EditorEvent>,
    ) {
        if ctx.egui_wants_keyboard_input()
            || self.pending_rename.is_some()
            || components::is_recording_hotkey(ctx)
        {
            return;
        }

        // Inspect per-keystroke modifiers directly from `Event::Key` so Shift/modifier state
        // matches the exact keypress frame reliably across all platforms and headless tests.
        let mut space = false;
        let mut step_delta_secs: Option<f64> = None;
        let mut key_i = false;
        let mut key_o = false;
        let mut key_l = false;
        let mut key_f = false;
        let mut esc = false;
        let mut cmd_undo = false;
        let mut cmd_redo = false;
        let mut cmd_info = false;

        ctx.input(|i| {
            for ev in &i.events {
                if let egui::Event::Key {
                    key,
                    pressed: true,
                    repeat,
                    modifiers,
                    ..
                } = ev
                {
                    let primary = modifiers.command
                        || if cfg!(target_os = "macos") {
                            modifiers.mac_cmd
                        } else {
                            modifiers.ctrl
                        };
                    if primary && !modifiers.alt {
                        match key {
                            Key::Z if !*repeat && modifiers.shift => cmd_redo = true,
                            Key::Z if !*repeat => cmd_undo = true,
                            Key::Y if !*repeat && !cfg!(target_os = "macos") => cmd_redo = true,
                            Key::I if !*repeat && !modifiers.shift => cmd_info = true,
                            _ => {}
                        }
                        continue;
                    }

                    let no_mods = !modifiers.command && !modifiers.ctrl && !modifiers.alt;
                    if !no_mods {
                        continue;
                    }
                    match key {
                        Key::Escape if !*repeat => esc = true,
                        Key::Space if !*repeat => space = true,
                        Key::ArrowLeft => {
                            let step = if modifiers.shift { 1.0 } else { 0.1 };
                            step_delta_secs = Some(step_delta_secs.unwrap_or(0.0) - step);
                        }
                        Key::ArrowRight => {
                            let step = if modifiers.shift { 1.0 } else { 0.1 };
                            step_delta_secs = Some(step_delta_secs.unwrap_or(0.0) + step);
                        }
                        Key::Comma if !modifiers.shift => {
                            let step = frame_step_secs(clip.probe.fps);
                            step_delta_secs = Some(step_delta_secs.unwrap_or(0.0) - step);
                        }
                        Key::Period if !modifiers.shift => {
                            let step = frame_step_secs(clip.probe.fps);
                            step_delta_secs = Some(step_delta_secs.unwrap_or(0.0) + step);
                        }
                        Key::I if !*repeat && !modifiers.shift => key_i = true,
                        Key::O if !*repeat && !modifiers.shift => key_o = true,
                        Key::L if !*repeat && !modifiers.shift => key_l = true,
                        Key::F if !*repeat && !modifiers.shift => key_f = true,
                        _ => {}
                    }
                }
            }
        });

        let duration = clip.probe.duration_secs.max(0.0);
        if esc {
            if self.show_screenshot_menu {
                self.show_screenshot_menu = false;
            } else {
                self.stop_playback();
                events.push(EditorEvent::GoToLibrary);
            }
        } else if cmd_undo {
            let _ = self.undo(ctx);
        } else if cmd_redo {
            let _ = self.redo(ctx);
        } else if cmd_info {
            events.push(EditorEvent::OpenClipInfo(clip.metadata.path.clone()));
        } else if space {
            self.toggle_play_pause(ctx);
        } else if let Some(delta) = step_delta_secs {
            self.stop_playback();
            let target = (self.playhead_secs + delta).clamp(0.0, duration);
            self.seek_to(target, ctx, true);
        } else if key_i {
            self.set_trim_in_at_playhead(clip, ctx);
        } else if key_o {
            self.set_trim_out_at_playhead(clip, ctx);
        } else if key_l {
            let before = self.capture_snapshot();
            self.loop_selection = !self.loop_selection;
            let after = self.capture_snapshot();
            self.history.push_change(before, &after);
            self.mark_preferences_dirty();
            self.sync_audio_params();
        } else if key_f {
            self.is_current_favorite = !self.is_current_favorite;
            events.push(EditorEvent::ToggleFavorite(clip.metadata.path.clone()));
        }
    }

    /// Render the clip editor (56px top bar, cinema viewport, timeline scrubber, audio mixer,
    /// and unified bottom transport/export action bar).
    pub fn show(
        &mut self,
        ui: &mut Ui,
        has_library_clips: bool,
        upload_progress: Option<f32>,
    ) -> Vec<EditorEvent> {
        let mut events = Vec::new();
        let ctx = ui.ctx().clone();

        ui.spacing_mut().item_spacing.y = 0.0;

        let Some(clip) = self.clip.clone() else {
            if !ctx.egui_wants_keyboard_input()
                && !components::is_recording_hotkey(&ctx)
                && ctx.input(|i| i.key_pressed(Key::Escape))
            {
                events.push(EditorEvent::GoToLibrary);
            }
            render_empty_editor_state(ui, has_library_clips, &mut events);
            return events;
        };

        // Handle editor keyboard shortcuts when no text input or modal owns focus.
        self.handle_editor_shortcuts(&clip, &ctx, &mut events);

        // 1. Unified 56px Top Contextual Bar
        self.render_top_bar(ui, &clip, &ctx, &mut events);

        // 2. Remaining Workspace Body
        let body_avail_w = ui.available_width().max(320.0);
        let body_avail_h = ui.available_height().max(260.0);

        let outer_pad_x = if body_avail_w >= 960.0 {
            SPACE_5
        } else {
            SPACE_4
        };
        let outer_pad_y = if body_avail_h >= 700.0 {
            SPACE_4
        } else {
            SPACE_3
        };
        let section_gap = 10.0;
        let content_w = (body_avail_w - outer_pad_x * 2.0).max(280.0);

        // Compute exact vertical budget so the entire editor fits cleanly above the fold at
        // both 1280×800 and 1024×700 without clipping or vertical scrollbars.
        let timeline_h = 118.0;
        let mixer_h = if self.tracks.is_empty() {
            0.0
        } else {
            self.estimated_audio_mixer_height(content_w) + section_gap
        };
        let compress_opts_h = if self.show_compress_options {
            116.0 + section_gap
        } else {
            0.0
        };
        let action_bar_h = if (content_w - 26.0) < 660.0 {
            94.0
        } else {
            54.0
        };
        let fixed_chrome_h = outer_pad_y * 2.0
            + timeline_h
            + mixer_h
            + compress_opts_h
            + action_bar_h
            + section_gap * 2.0
            + 4.0;

        let min_viewport_h = 176.0;
        let viewport_h = (body_avail_h - fixed_chrome_h).max(min_viewport_h);
        let needs_scroll = fixed_chrome_h + min_viewport_h > body_avail_h + 1.0;

        let mut render_workspace = |ui: &mut Ui| {
            Frame::NONE
                .fill(BG_CANVAS)
                .inner_margin(Margin::symmetric(outer_pad_x as i8, outer_pad_y as i8))
                .show(ui, |ui| {
                    ui.set_width(content_w);
                    ui.spacing_mut().item_spacing.y = 0.0;

                    // 3. Large Centered Cinema Video Viewport
                    self.render_video_viewport(ui, &clip, &ctx, content_w, viewport_h);

                    ui.add_space(section_gap);

                    // 4. Custom-Painted Timeline Scrubber Strip
                    self.render_timeline_strip(ui, &clip, &ctx);

                    if !self.tracks.is_empty() {
                        ui.add_space(section_gap);
                        self.render_audio_mixer_panel(ui);
                    }

                    // Optional Inline Compression Options Strip (anchored directly above Action Bar)
                    if self.show_compress_options {
                        ui.add_space(section_gap);
                        self.render_compress_options_strip(ui, &clip);
                    }

                    ui.add_space(section_gap);

                    // 6. Unified Bottom Action Bar
                    self.render_bottom_action_bar(ui, &clip, &ctx, upload_progress, &mut events);
                });
        };

        if needs_scroll {
            ScrollArea::vertical()
                .id_salt("clip_editor_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| render_workspace(ui));
        } else {
            render_workspace(ui);
        }

        // Push any slider, mute, trim, or loop edits live to the real-time audio engine.
        self.sync_audio_params();

        // Inline Rename Clip modal
        if let Some((old_path, mut stem)) = self.pending_rename.take() {
            let validation_err = crate::ui::sanitize_clip_rename_stem(&stem).err();
            match components::rename_clip_modal(&ctx, &mut stem, validation_err.as_deref()) {
                Some(true) => {
                    events.push(EditorEvent::RenameClip {
                        old_path,
                        new_stem: stem,
                    });
                }
                Some(false) => {}
                None => {
                    self.pending_rename = Some((old_path, stem));
                }
            }
        }

        events
    }

    fn estimated_audio_mixer_height(&self, content_w: f32) -> f32 {
        let inner_w = (content_w - 26.0).max(200.0);
        if inner_w >= 720.0 {
            let rows = self.tracks.len().div_ceil(3) as f32;
            26.0 + 20.0 + 8.0 + rows * 76.0 + (rows - 1.0).max(0.0) * SPACE_2
        } else {
            let rows = self.tracks.len() as f32;
            26.0 + 20.0 + 8.0 + rows * 76.0 + (rows - 1.0).max(0.0) * SPACE_2
        }
    }

    fn render_top_bar(
        &mut self,
        ui: &mut Ui,
        clip: &LibraryClip,
        ctx: &Context,
        events: &mut Vec<EditorEvent>,
    ) {
        let bar_w = ui.available_width().max(320.0);
        let (bar_rect, _) =
            ui.allocate_exact_size(Vec2::new(bar_w, TOP_BAR_HEIGHT), Sense::hover());

        let painter = ui.painter();
        painter.rect_filled(bar_rect, egui::CornerRadius::ZERO, BG_CANVAS);
        painter.hline(
            bar_rect.left()..=bar_rect.right(),
            bar_rect.bottom() - 0.5,
            Stroke::new(1.0, BORDER_DIVIDER),
        );

        let inner_rect = Rect::from_min_max(
            Pos2::new(bar_rect.left() + SPACE_6, bar_rect.top()),
            Pos2::new(
                (bar_rect.right() - SPACE_6).max(bar_rect.left() + SPACE_6 + 80.0),
                bar_rect.bottom(),
            ),
        );

        let show_spec = inner_rect.width() >= 660.0;
        let spec_text = format_clip_spec_readout(clip);
        let spec_w = if show_spec {
            ui.painter()
                .layout_no_wrap(spec_text.clone(), font_mono(11.5), TEXT_SECONDARY)
                .size()
                .x
                + 16.0
        } else {
            0.0
        };

        let undo_tip = if cfg!(target_os = "macos") {
            "Undo (Cmd+Z)"
        } else {
            "Undo (Ctrl+Z)"
        };
        let redo_tip = if cfg!(target_os = "macos") {
            "Redo (Cmd+Shift+Z)"
        } else {
            "Redo (Ctrl+Y)"
        };
        let info_tip = if cfg!(target_os = "macos") {
            "Clip information (Cmd+I)"
        } else {
            "Clip information (Ctrl+I)"
        };
        let fav_tip = if self.is_current_favorite {
            "Remove from favorites (F)"
        } else {
            "Add to favorites (F)"
        };
        let screenshot_tip = match self.save_screenshot_hotkey.as_deref() {
            Some(hk) => format!("Save screenshot as PNG ({hk})"),
            None => "Save screenshot as PNG (original resolution)".to_string(),
        };

        let mut bar_ui = ui.new_child(
            UiBuilder::new()
                .max_rect(inner_rect)
                .layout(Layout::left_to_right(Align::Center)),
        );
        let camera_menu_anchor: Option<Rect> = {
            let ui = &mut bar_ui;
            ui.spacing_mut().item_spacing.x = SPACE_1;

            // Reserve space for: Rename, Star, Info, divider, Undo, Redo, Camera, Chevron + spec
            let action_cluster_w = 240.0;
            let title = format_editor_clip_title(clip);
            let title_max_w =
                (inner_rect.right() - ui.cursor().left() - spec_w - action_cluster_w).max(60.0);
            let title_resp = ui
                .scope(|ui| {
                    ui.set_max_width(title_max_w);
                    ui.add(
                        Label::new(
                            RichText::new(&title)
                                .font(font_semibold(17.0))
                                .color(TEXT_PRIMARY),
                        )
                        .truncate(),
                    )
                })
                .inner;
            title_resp.on_hover_text(&clip.metadata.filename);

            ui.add_space(SPACE_1);

            if components::icon_button(ui, Icon::Pencil, "Rename clip", false, false).clicked() {
                let current_stem = clip
                    .metadata
                    .path
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                self.pending_rename = Some((clip.metadata.path.clone(), current_stem));
            }

            if favorite_star_button(ui, self.is_current_favorite, fav_tip).clicked() {
                self.is_current_favorite = !self.is_current_favorite;
                events.push(EditorEvent::ToggleFavorite(clip.metadata.path.clone()));
            }

            if components::icon_button(ui, Icon::Info, info_tip, false, false).clicked() {
                events.push(EditorEvent::OpenClipInfo(clip.metadata.path.clone()));
            }

            // Subtle divider separating clip actions from edit/screenshot tools.
            let (div_rect, _) = ui.allocate_exact_size(Vec2::new(5.0, 18.0), Sense::hover());
            ui.painter().vline(
                div_rect.center().x,
                div_rect.top()..=div_rect.bottom(),
                Stroke::new(1.0, BORDER_DIVIDER),
            );

            let can_undo = self.history.can_undo();
            if ui
                .add_enabled_ui(can_undo, |ui| {
                    components::icon_button(ui, Icon::Undo, undo_tip, false, false).clicked()
                })
                .inner
            {
                let _ = self.undo(ctx);
            }

            let can_redo = self.history.can_redo();
            if ui
                .add_enabled_ui(can_redo, |ui| {
                    components::icon_button(ui, Icon::Redo, redo_tip, false, false).clicked()
                })
                .inner
            {
                let _ = self.redo(ctx);
            }

            let screenshot_busy = self.active_screenshot.is_some();
            if ui
                .add_enabled_ui(!screenshot_busy, |ui| {
                    components::icon_button(
                        ui,
                        Icon::Camera,
                        if screenshot_busy {
                            "Extracting screenshot…"
                        } else {
                            screenshot_tip.as_str()
                        },
                        false,
                        false,
                    )
                    .clicked()
                })
                .inner
            {
                self.show_screenshot_menu = false;
                self.trigger_save_screenshot(ctx);
            }

            let menu_resp = ui.add_enabled_ui(!screenshot_busy, |ui| {
                components::icon_button(
                    ui,
                    Icon::ChevronDown,
                    "More screenshot actions",
                    self.show_screenshot_menu,
                    false,
                )
            });
            let anchor_rect = menu_resp.inner.rect;
            if menu_resp.inner.clicked() {
                self.show_screenshot_menu = !self.show_screenshot_menu;
            }

            // Right-aligned tabular monospace video/file spec readout.
            if show_spec {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(text_mono(spec_text, 11.5, TEXT_SECONDARY));
                });
            }
            Some(anchor_rect)
        };

        // Compact floating popup menu for Screenshot actions (Save PNG / Copy to clipboard).
        if self.show_screenshot_menu {
            if let Some(anchor) = camera_menu_anchor {
                let menu_id = egui::Id::unique("clip_editor_screenshot_menu");
                let popup_pos = Pos2::new((anchor.right() - 212.0).max(8.0), anchor.bottom() + 4.0);
                let area_resp = egui::Area::new(menu_id)
                    .order(egui::Order::Foreground)
                    .fixed_pos(popup_pos)
                    .show(ctx, |ui| {
                        Frame::NONE
                            .fill(BG_SURFACE)
                            .stroke(Stroke::new(1.0, BORDER_HOVER))
                            .corner_radius(CORNER_CONTROL)
                            .inner_margin(Margin::same(6))
                            .shadow(Shadow::NONE)
                            .show(ui, |ui| {
                                ui.set_width(204.0);
                                ui.spacing_mut().item_spacing.y = 2.0;
                                if components::ghost_button(
                                    ui,
                                    Some(Icon::Camera),
                                    "Save frame as PNG",
                                )
                                .clicked()
                                {
                                    self.show_screenshot_menu = false;
                                    self.trigger_save_screenshot(ctx);
                                }
                                if components::ghost_button(
                                    ui,
                                    Some(Icon::Copy),
                                    "Copy frame to clipboard",
                                )
                                .clicked()
                                {
                                    self.show_screenshot_menu = false;
                                    self.trigger_copy_screenshot(ctx);
                                }
                            });
                    });

                let clicked_outside = ctx.input(|i| {
                    i.pointer.any_click()
                        && i.pointer.interact_pos().is_some_and(|p| {
                            !area_resp.response.rect.contains(p) && !anchor.contains(p)
                        })
                });
                if clicked_outside {
                    self.show_screenshot_menu = false;
                }
            } else {
                self.show_screenshot_menu = false;
            }
        }
    }

    fn render_video_viewport(
        &mut self,
        ui: &mut Ui,
        clip: &LibraryClip,
        ctx: &Context,
        avail_w: f32,
        viewport_h: f32,
    ) {
        let (stage_rect, stage_resp) =
            ui.allocate_exact_size(Vec2::new(avail_w, viewport_h), Sense::click());
        if stage_resp.hovered() {
            ctx.set_cursor_icon(CursorIcon::PointingHand);
        }

        let painter = ui.painter_at(stage_rect);
        painter.rect(
            stage_rect,
            CORNER_CARD,
            BG_LETTERBOX,
            Stroke::new(1.0, BORDER_SUBTLE),
            StrokeKind::Inside,
        );

        let aspect = if clip.probe.height > 0 {
            (clip.probe.width as f32 / clip.probe.height as f32).clamp(0.5, 3.0)
        } else {
            16.0 / 9.0
        };

        // Concentric 4px inner matte so 8px frame corners nest harmoniously inside 12px card.
        let inner_stage = stage_rect.shrink(4.0);
        let max_w = inner_stage.width().max(1.0);
        let max_h = inner_stage.height().max(1.0);
        let (frame_w, frame_h) = if max_w / max_h > aspect {
            (max_h * aspect, max_h)
        } else {
            (max_w, max_w / aspect)
        };
        let frame_rect = Rect::from_center_size(inner_stage.center(), Vec2::new(frame_w, frame_h));

        if let Some(ref tex) = self.preview_texture {
            Image::from_texture((tex.id(), tex.resolution_vec2()))
                .corner_radius(CORNER_CONTROL)
                .paint_at(ui, frame_rect);
            components::paint_image_outline(&painter, frame_rect, CORNER_CONTROL);

            // Subtle centered Play overlay badge when paused so clicking anywhere to play is obvious.
            if !self.is_playing {
                let hover_t = ctx
                    .animate_bool_responsive(stage_resp.id.with("play_cue"), stage_resp.hovered());
                let radius = egui::lerp(22.0..=25.0, hover_t);
                let bg = OVERLAY_PILL_BG.gamma_multiply(egui::lerp(0.82..=1.0, hover_t));
                let border = BORDER_SUBTLE.lerp_to_gamma(BORDER_HOVER, hover_t);
                let center = frame_rect.center();
                painter.circle(center, radius, bg, Stroke::new(1.0, border));
                let icon_rect =
                    Rect::from_center_size(Pos2::new(center.x + 1.5, center.y), Vec2::splat(18.0));
                components::paint_icon(&painter, icon_rect, Icon::Play, TEXT_PRIMARY, 1.8);
            }
        } else if let Some(ref err) = self.preview_error {
            let center = stage_rect.center();
            let badge_rect =
                Rect::from_center_size(Pos2::new(center.x, center.y - 22.0), Vec2::splat(36.0));
            painter.rect(
                badge_rect,
                CORNER_CONTROL,
                BG_SURFACE,
                Stroke::new(1.0, BORDER_SUBTLE),
                StrokeKind::Inside,
            );
            components::paint_icon(
                &painter,
                Rect::from_center_size(badge_rect.center(), Vec2::splat(18.0)),
                Icon::AlertCircle,
                DESTRUCTIVE,
                1.65,
            );
            painter.text(
                Pos2::new(center.x, center.y + 12.0),
                Align2::CENTER_CENTER,
                "Preview unavailable",
                font_medium(13.0),
                TEXT_PRIMARY,
            );
            let details = painter.layout(
                err.clone(),
                font_regular(11.5),
                TEXT_MUTED,
                (stage_rect.width() - 32.0).clamp(1.0, 480.0),
            );
            painter.galley(
                Pos2::new(center.x - details.size().x * 0.5, center.y + 24.0),
                details,
                TEXT_MUTED,
            );
        } else {
            let center = stage_rect.center();
            let tile_rect =
                Rect::from_center_size(Pos2::new(center.x, center.y - 14.0), Vec2::splat(40.0));
            painter.rect(
                tile_rect,
                CORNER_CONTROL,
                BG_SURFACE,
                Stroke::new(1.0, BORDER_SUBTLE),
                StrokeKind::Inside,
            );
            components::paint_icon(
                &painter,
                Rect::from_center_size(tile_rect.center(), Vec2::splat(18.0)),
                Icon::Film,
                TEXT_MUTED,
                1.55,
            );
            painter.text(
                Pos2::new(center.x, center.y + 20.0),
                Align2::CENTER_CENTER,
                "Decoding preview…",
                font_regular(12.5),
                TEXT_MUTED,
            );
        }

        let clicked_viewport = stage_resp.clicked_by(egui::PointerButton::Primary);
        let _ = stage_resp.on_hover_text("Click or press Space to play or pause");
        if clicked_viewport {
            self.toggle_play_pause(ctx);
        }
    }

    fn render_timeline_strip(&mut self, ui: &mut Ui, clip: &LibraryClip, ctx: &Context) {
        let duration = clip.probe.duration_secs.max(0.0);
        let selected_span = (self.trim_out_secs - self.trim_in_secs).max(0.0);

        Frame::NONE
            .fill(BG_SURFACE)
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .corner_radius(CORNER_PANEL)
            .inner_margin(Margin::same(SPACE_3 as i8))
            .shadow(Shadow::NONE)
            .show(ui, |ui| {
                let inner_w = ui.available_width().max(240.0);
                ui.set_width(inner_w);
                ui.spacing_mut().item_spacing.y = 0.0;

                // Top metadata row: Left live timestamp | Center In/Out/Selected | Right snap + reset
                let (meta_rect, _) =
                    ui.allocate_exact_size(Vec2::new(inner_w, 30.0), Sense::hover());

                // 1. Left: Live tabular timestamp readout (`00:12.4 / 00:30.0`)
                let left_end_x = {
                    let mut left_ui = ui.new_child(
                        UiBuilder::new()
                            .max_rect(meta_rect)
                            .layout(Layout::left_to_right(Align::Center)),
                    );
                    left_ui.spacing_mut().item_spacing.x = 5.0;
                    left_ui.label(text_mono(
                        format_timestamp_tenths(self.playhead_secs),
                        13.0,
                        TEXT_PRIMARY,
                    ));
                    left_ui.label(text_mono(
                        format!("/ {}", format_timestamp_tenths(duration)),
                        12.5,
                        TEXT_MUTED,
                    ));
                    left_ui.cursor().left()
                };

                // 2. Right: Snap keyframes toggle + Reset trim button
                let mut snap_changed = false;
                let mut reset_clicked = false;
                let right_start_x = {
                    let mut right_ui = ui.new_child(
                        UiBuilder::new()
                            .max_rect(meta_rect)
                            .layout(Layout::right_to_left(Align::Center)),
                    );
                    right_ui.spacing_mut().item_spacing.x = SPACE_2;
                    if components::icon_button(
                        &mut right_ui,
                        Icon::RotateCcw,
                        "Reset trim range",
                        false,
                        false,
                    )
                    .clicked()
                    {
                        reset_clicked = true;
                    }
                    if components::toggle_switch(&mut right_ui, &mut self.snap_in_to_keyframe)
                        .on_hover_text(
                            "Snap trim In handle to IDR keyframes for instant lossless export",
                        )
                        .changed()
                    {
                        snap_changed = true;
                    }
                    right_ui.label(
                        RichText::new("Snap keyframes")
                            .font(font_medium(12.0))
                            .color(TEXT_SECONDARY),
                    );
                    right_ui.cursor().right()
                };

                if reset_clicked {
                    let before = self.capture_snapshot();
                    self.trim_in_secs = 0.0;
                    self.trim_out_secs = duration;
                    let after = self.capture_snapshot();
                    self.history.push_change(before, &after);
                    self.sync_audio_params();
                }
                if snap_changed {
                    let new_snap = self.snap_in_to_keyframe;
                    // Revert momentarily to capture exact pre-change snapshot for undo history.
                    self.snap_in_to_keyframe = !new_snap;
                    let before = self.capture_snapshot();
                    self.snap_in_to_keyframe = new_snap;
                    if new_snap {
                        let aligned_in = snap_to_keyframe_before(
                            self.trim_in_secs,
                            &clip.probe.keyframe_timestamps_secs,
                        );
                        let (ti, to) = clamp_trim_range(aligned_in, self.trim_out_secs, duration);
                        self.trim_in_secs = ti;
                        self.trim_out_secs = to;
                        if self.export_mode == EditorExportMode::Precise {
                            self.export_mode = EditorExportMode::Lossless;
                        }
                    } else if self.export_mode == EditorExportMode::Lossless {
                        self.export_mode = EditorExportMode::Precise;
                    }
                    let after = self.capture_snapshot();
                    self.history.push_change(before, &after);
                    self.mark_preferences_dirty();
                    self.sync_audio_params();
                }

                // 3. Center: In, Out, and Selected tabular mono badges
                let center_zone = Rect::from_min_max(
                    Pos2::new((left_end_x + 12.0).min(meta_rect.right()), meta_rect.top()),
                    Pos2::new(
                        (right_start_x - 12.0).max(left_end_x + 12.0),
                        meta_rect.bottom(),
                    ),
                );
                if center_zone.width() >= 210.0 {
                    let in_val = format_timestamp_precise(self.trim_in_secs);
                    let out_val = format_timestamp_precise(self.trim_out_secs);
                    let sel_val = format_timestamp_precise(selected_span);

                    let in_w = measure_trim_badge_w(ui, "In", &in_val);
                    let out_w = measure_trim_badge_w(ui, "Out", &out_val);
                    let sel_w = measure_trim_badge_w(ui, "Selected", &sel_val);
                    let badges_w = in_w + out_w + sel_w + SPACE_2 * 2.0;
                    let start_x = (meta_rect.center().x - badges_w * 0.5).clamp(
                        center_zone.left(),
                        (center_zone.right() - badges_w).max(center_zone.left()),
                    );
                    let badge_rect = Rect::from_min_max(
                        Pos2::new(start_x, center_zone.top()),
                        Pos2::new(
                            (start_x + badges_w).min(center_zone.right()),
                            center_zone.bottom(),
                        ),
                    );

                    let mut center_ui = ui.new_child(
                        UiBuilder::new()
                            .max_rect(badge_rect)
                            .layout(Layout::left_to_right(Align::Center)),
                    );
                    center_ui.spacing_mut().item_spacing.x = SPACE_2;
                    render_trim_badge(&mut center_ui, "In", &in_val, TEXT_PRIMARY, false);
                    render_trim_badge(&mut center_ui, "Out", &out_val, TEXT_PRIMARY, false);
                    render_trim_badge(&mut center_ui, "Selected", &sel_val, ACCENT_HOVER, true);
                }

                ui.add_space(SPACE_1);

                // Full-width custom-painted interactive timeline scrubber
                let pre_timeline_snapshot = self.capture_snapshot();
                let tl_out = components::timeline_scrubber(
                    ui,
                    TimelineState {
                        id_salt: "clip_editor_timeline",
                        duration_secs: duration,
                        playhead_secs: &mut self.playhead_secs,
                        trim_in_secs: &mut self.trim_in_secs,
                        trim_out_secs: &mut self.trim_out_secs,
                        keyframes_secs: &clip.probe.keyframe_timestamps_secs,
                        snap_in_to_keyframe: self.snap_in_to_keyframe,
                        min_span_secs: MIN_TRIM_SPAN_SECS,
                        drag_mode: &mut self.drag_mode,
                    },
                );

                if tl_out.interaction_started {
                    self.history.begin_drag(pre_timeline_snapshot);
                    self.resume_playback_after_scrub = self.is_playing;
                    self.stop_playback();
                }
                if tl_out.interaction_ended {
                    let post_timeline_snapshot = self.capture_snapshot();
                    self.history.commit_drag(&post_timeline_snapshot);
                    let final_ts = self.playhead_secs;
                    let should_resume = self.resume_playback_after_scrub;
                    self.resume_playback_after_scrub = false;
                    self.seek_to(final_ts, ctx, true);
                    let can_continue = self.loop_selection
                        || final_ts < (self.trim_out_secs - 0.05).max(self.trim_in_secs);
                    if should_resume && can_continue {
                        self.is_playing = true;
                        self.sync_audio_params();
                        self.start_continuous_video_stream(final_ts, ctx);
                    }
                } else if tl_out.playhead_changed {
                    let target_ts = self.playhead_secs;
                    self.seek_to(target_ts, ctx, false);
                }
            });
    }

    fn render_audio_mixer_panel(&mut self, ui: &mut Ui) {
        let pre_panel_snapshot = self.capture_snapshot();
        let mut discrete_edit_before: Option<EditorSnapshot> = None;
        let mut master_changed = false;
        let mut master_drag_started = false;
        let mut master_drag_stopped = false;
        let mut track_drag_started = false;
        let mut track_drag_stopped = false;
        let mut track_double_clicked = false;
        let mut track_mute_toggled = false;

        components::inset_card(ui, SPACE_3, |ui| {
            let inner_w = ui.available_width().max(200.0);
            ui.set_width(inner_w);
            ui.spacing_mut().item_spacing.y = 0.0;

            let enabled_count = self.tracks.iter().filter(|t| t.is_active()).count();
            let (caption, caption_color) = if enabled_count == 0 {
                ("All tracks muted — video-only export", STATUS_WARNING)
            } else {
                ("Preserved separately on lossless export", TEXT_MUTED)
            };

            // Compact 18px header row with inline preview master volume (zero extra vertical height).
            let (header_rect, _) = ui.allocate_exact_size(Vec2::new(inner_w, 20.0), Sense::hover());
            let mut header_ui = ui.new_child(
                UiBuilder::new()
                    .max_rect(header_rect)
                    .layout(Layout::left_to_right(Align::Center)),
            );
            header_ui.label(
                RichText::new("Audio tracks")
                    .font(font_semibold(13.0))
                    .color(TEXT_PRIMARY),
            );
            header_ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(text_mono(
                    format!("{:.0}%", self.master_volume_pct),
                    11.0,
                    TEXT_SECONDARY,
                ));
                let slider_resp = components::sleek_slider(
                    ui,
                    "clip_editor_master_vol",
                    &mut self.master_volume_pct,
                    0.0..=200.0,
                    76.0,
                );
                if slider_resp.drag_started() {
                    master_drag_started = true;
                }
                if slider_resp.changed() {
                    self.master_volume_pct = self.master_volume_pct.round();
                    master_changed = true;
                }
                if slider_resp.double_clicked() {
                    discrete_edit_before = Some(pre_panel_snapshot.clone());
                    self.master_volume_pct = 100.0;
                    master_changed = true;
                }
                if slider_resp.drag_stopped() {
                    master_drag_stopped = true;
                }
                components::icon_widget(ui, Icon::Volume, 13.0, TEXT_SECONDARY)
                    .on_hover_text("Preview master volume (persisted; double-click to reset)");

                if inner_w >= 540.0 {
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(caption)
                            .font(font_regular(11.5))
                            .color(caption_color),
                    );
                }
            });

            ui.add_space(SPACE_2);

            // Horizontal 3-column strip when width >= 720px; stacked cleanly when narrow.
            let horizontal_strip = inner_w >= 720.0;
            if horizontal_strip {
                let gap = SPACE_2;
                let total_tracks = self.tracks.len();
                let mut row_start = 0;
                while row_start < total_tracks {
                    if row_start > 0 {
                        ui.add_space(SPACE_2);
                    }
                    let row_end = (row_start + 3).min(total_tracks);
                    let cols = row_end - row_start;
                    let col_w = ((inner_w - gap * (cols as f32 - 1.0)) / cols as f32)
                        .floor()
                        .max(180.0);

                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for track in &mut self.tracks[row_start..row_end] {
                            ui.allocate_ui_with_layout(
                                Vec2::new(col_w, 0.0),
                                Layout::top_down(Align::Min),
                                |ui| {
                                    ui.set_width(col_w);
                                    let ev = render_audio_track_cell(ui, track, col_w);
                                    track_drag_started |= ev.drag_started;
                                    track_drag_stopped |= ev.drag_stopped;
                                    track_double_clicked |= ev.double_clicked;
                                    track_mute_toggled |= ev.mute_toggled;
                                },
                            );
                        }
                    });
                    row_start = row_end;
                }
            } else {
                for (idx, track) in self.tracks.iter_mut().enumerate() {
                    if idx > 0 {
                        ui.add_space(SPACE_2);
                    }
                    let ev = render_audio_track_cell(ui, track, inner_w);
                    track_drag_started |= ev.drag_started;
                    track_drag_stopped |= ev.drag_stopped;
                    track_double_clicked |= ev.double_clicked;
                    track_mute_toggled |= ev.mute_toggled;
                }
            }
        });

        // Coalesce continuous master/track slider drags into single undo entries.
        if master_drag_started && self.active_master_drag_snapshot.is_none() {
            self.active_master_drag_snapshot = Some(pre_panel_snapshot.clone());
        }
        if master_drag_stopped {
            if let Some(before) = self.active_master_drag_snapshot.take() {
                let after = self.capture_snapshot();
                self.history.push_change(before, &after);
            }
        }
        if track_drag_started && self.active_track_drag_snapshot.is_none() {
            self.active_track_drag_snapshot = Some(pre_panel_snapshot.clone());
        }
        if track_drag_stopped {
            if let Some(before) = self.active_track_drag_snapshot.take() {
                let after = self.capture_snapshot();
                self.history.push_change(before, &after);
            }
        }
        if track_mute_toggled || track_double_clicked {
            let after = self.capture_snapshot();
            self.history.push_change(pre_panel_snapshot, &after);
        } else if let Some(before) = discrete_edit_before {
            let after = self.capture_snapshot();
            self.history.push_change(before, &after);
        }
        if master_changed {
            self.mark_preferences_dirty();
        }
    }

    fn render_compress_options_strip(&mut self, ui: &mut Ui, clip: &LibraryClip) {
        let before = self.capture_snapshot();
        let mut prefs_changed = false;
        let mut history_changed = false;

        Frame::NONE
            .fill(BG_SURFACE)
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .corner_radius(CORNER_PANEL)
            .inner_margin(Margin::symmetric(SPACE_3 as i8, 10))
            .shadow(Shadow::NONE)
            .show(ui, |ui| {
                let inner_w = ui.available_width().max(240.0);
                ui.set_width(inner_w);
                ui.spacing_mut().item_spacing.y = 0.0;

                // Row 1: Target size segmented presets (left) + Use trim / Mix audio toggles (right)
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = SPACE_2;
                    ui.label(
                        RichText::new("Target size")
                            .font(font_medium(12.0))
                            .color(TEXT_SECONDARY),
                    );
                    if components::segmented_control(
                        ui,
                        "editor_compress_preset",
                        &mut self.compress_preset,
                        &[
                            (EditorCompressionPreset::DiscordFree, "9.5 MB"),
                            (EditorCompressionPreset::Target25Mb, "25 MB"),
                            (EditorCompressionPreset::DiscordNitro, "48 MB"),
                        ],
                    ) {
                        self.custom_target_mb = None;
                        self.target_mb = self.compress_preset.target_mb();
                        prefs_changed = true;
                        history_changed = true;
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = SPACE_2;
                        if components::toggle_switch(ui, &mut self.compress_mix_audio)
                            .on_hover_text(
                                "Mix all active audio tracks into a single stereo track for higher video bitrate",
                            )
                            .changed()
                        {
                            history_changed = true;
                        }
                        ui.label(
                            RichText::new("Mix audio")
                                .font(font_medium(12.0))
                                .color(TEXT_SECONDARY),
                        );

                        ui.add_space(SPACE_2);

                        if components::toggle_switch(ui, &mut self.compress_use_trim)
                            .on_hover_text("Compress only the active [In, Out] trim selection")
                            .changed()
                        {
                            history_changed = true;
                        }
                        ui.label(
                            RichText::new("Use trim")
                                .font(font_medium(12.0))
                                .color(TEXT_SECONDARY),
                        );
                    });
                });

                ui.add_space(6.0);

                // Row 2: Preferred export mode (persisted in EditorPreferences)
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = SPACE_2;
                    ui.label(
                        RichText::new("Export mode")
                            .font(font_medium(12.0))
                            .color(TEXT_SECONDARY),
                    );
                    if components::segmented_control(
                        ui,
                        "editor_export_mode",
                        &mut self.export_mode,
                        &[
                            (EditorExportMode::Lossless, "Lossless"),
                            (EditorExportMode::Precise, "Precise"),
                            (EditorExportMode::Compress, "Compress"),
                        ],
                    ) {
                        match self.export_mode {
                            EditorExportMode::Lossless => self.snap_in_to_keyframe = true,
                            EditorExportMode::Precise => self.snap_in_to_keyframe = false,
                            EditorExportMode::Compress => {}
                        }
                        prefs_changed = true;
                        history_changed = true;
                    }
                });

                ui.add_space(6.0);

                // Row 3: Live `calculate_compression_plan` monospace preview
                match self.compute_live_compression_plan(clip) {
                    Ok(plan) => {
                        let audio_desc = if plan.output_audio_tracks == 0 {
                            "Muted".to_string()
                        } else {
                            format!(
                                "{} ({} trk)",
                                format_bitrate_bps(plan.audio_bitrate_bps),
                                plan.output_audio_tracks
                            )
                        };
                        let preview_line = format!(
                            "Plan: {}×{}  {:.0} fps  ·  Video {}  ·  Audio {}  ·  Est. {}",
                            plan.output_width,
                            plan.output_height,
                            plan.output_fps,
                            format_bitrate_bps(plan.video_bitrate_bps),
                            audio_desc,
                            format_bytes(plan.estimated_total_bytes)
                        );
                        ui.add(Label::new(text_mono(preview_line, 11.5, TEXT_MUTED)).truncate());
                    }
                    Err(err) => {
                        ui.label(
                            RichText::new(format!("Plan unavailable: {err}"))
                                .font(font_regular(11.5))
                                .color(DESTRUCTIVE),
                        );
                    }
                }
            });

        if history_changed {
            let after = self.capture_snapshot();
            self.history.push_change(before, &after);
        }
        if prefs_changed {
            self.mark_preferences_dirty();
        }
    }

    fn render_bottom_action_bar(
        &mut self,
        ui: &mut Ui,
        clip: &LibraryClip,
        ctx: &Context,
        upload_progress: Option<f32>,
        events: &mut Vec<EditorEvent>,
    ) {
        Frame::NONE
            .fill(BG_SURFACE)
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .corner_radius(CORNER_CARD)
            .inner_margin(Margin::symmetric(SPACE_3 as i8, 10))
            .shadow(Shadow::NONE)
            .show(ui, |ui| {
                let bar_w = ui.available_width().max(240.0);
                ui.set_width(bar_w);

                let compact_copy = bar_w < 920.0;
                let compact_upload = bar_w < 860.0;
                let compact_compress = bar_w < 800.0;
                let stacked_bar = bar_w < 660.0;

                if stacked_bar {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = SPACE_2;
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = SPACE_1;
                            self.render_transport_cluster(ui, clip, ctx);
                        });
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = SPACE_1;
                            self.render_export_cluster_ltr(
                                ui,
                                clip,
                                ctx,
                                upload_progress,
                                events,
                                true,
                                true,
                                compact_compress,
                            );
                        });
                    });
                } else {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = SPACE_1;
                        self.render_transport_cluster(ui, clip, ctx);

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = SPACE_1;
                            self.render_export_cluster_rtl(
                                ui,
                                clip,
                                ctx,
                                upload_progress,
                                events,
                                compact_copy,
                                compact_upload,
                                compact_compress,
                            );
                        });
                    });
                }
            });
    }

    fn render_transport_cluster(&mut self, ui: &mut Ui, clip: &LibraryClip, ctx: &Context) {
        let (play_icon, play_label) = if self.is_playing {
            (Icon::Pause, "Pause")
        } else {
            (Icon::Play, "Play")
        };
        if components::secondary_button(ui, Some(play_icon), play_label)
            .on_hover_text("Play or pause preview (Space)")
            .clicked()
        {
            self.toggle_play_pause(ctx);
        }

        if components::icon_button(
            ui,
            Icon::Repeat,
            "Loop trim selection (L)",
            self.loop_selection,
            false,
        )
        .clicked()
        {
            let before = self.capture_snapshot();
            self.loop_selection = !self.loop_selection;
            let after = self.capture_snapshot();
            self.history.push_change(before, &after);
            self.mark_preferences_dirty();
            self.sync_audio_params();
        }

        let speed_active = (self.playback_speed - 1.0).abs() >= 0.01;
        let speed_label = format_playback_speed(self.playback_speed);
        let speed_btn = ui
            .add(
                egui::Button::new(
                    RichText::new(speed_label)
                        .font(font_mono(11.5))
                        .color(if speed_active { ACCENT } else { TEXT_SECONDARY }),
                )
                .fill(if speed_active {
                    ACCENT_SOFT
                } else {
                    BG_CONTROL
                })
                .stroke(Stroke::new(
                    1.0,
                    if speed_active {
                        ACCENT_BORDER
                    } else {
                        BORDER_SUBTLE
                    },
                ))
                .corner_radius(CORNER_CONTROL)
                .min_size(Vec2::new(42.0, 28.0)),
            )
            .on_hover_text(
                "Playback speed — click to cycle (0.25×, 0.5×, 1×, 2×)\nTip: press , or . to step frame-by-frame",
            )
            .on_hover_cursor(CursorIcon::PointingHand);
        if speed_btn.clicked() {
            self.playback_speed = next_playback_speed(self.playback_speed);
            self.sync_audio_params();
        }

        if components::icon_button(ui, Icon::SkipBack, "Previous keyframe", false, false).clicked()
        {
            self.stop_playback();
            let target = prev_keyframe(self.playhead_secs, &clip.probe.keyframe_timestamps_secs);
            self.seek_to(target, ctx, true);
        }

        if components::icon_button(ui, Icon::SkipForward, "Next keyframe", false, false).clicked() {
            self.stop_playback();
            let target = next_keyframe(
                self.playhead_secs,
                &clip.probe.keyframe_timestamps_secs,
                clip.probe.duration_secs,
            );
            self.seek_to(target, ctx, true);
        }

        // Subtle vertical divider separating transport from quick trim markers.
        let (div_rect, _) = ui.allocate_exact_size(Vec2::new(1.0, 18.0), Sense::hover());
        ui.painter().vline(
            div_rect.center().x,
            div_rect.top()..=div_rect.bottom(),
            Stroke::new(1.0, BORDER_DIVIDER),
        );

        if components::ghost_button(ui, None, "Set In")
            .on_hover_text("Set trim In point to current playhead (I)")
            .clicked()
        {
            self.set_trim_in_at_playhead(clip, ctx);
        }

        if components::ghost_button(ui, None, "Set Out")
            .on_hover_text("Set trim Out point to current playhead (O)")
            .clicked()
        {
            self.set_trim_out_at_playhead(clip, ctx);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_export_cluster_rtl(
        &mut self,
        ui: &mut Ui,
        clip: &LibraryClip,
        ctx: &Context,
        upload_progress: Option<f32>,
        events: &mut Vec<EditorEvent>,
        compact_copy: bool,
        compact_upload: bool,
        compact_compress: bool,
    ) {
        // Rightmost-to-leftmost order for right-to-left layout.
        self.render_trim_export_cta(ui, clip, ctx);
        self.render_compress_options_toggle(ui);
        self.render_compress_action(ui, clip, ctx, compact_compress);
        self.render_folder_action(ui, clip, events);
        self.render_upload_action(ui, clip, upload_progress, events, compact_upload);
        self.render_copy_action(ui, clip, events, compact_copy);
    }

    #[allow(clippy::too_many_arguments)]
    fn render_export_cluster_ltr(
        &mut self,
        ui: &mut Ui,
        clip: &LibraryClip,
        ctx: &Context,
        upload_progress: Option<f32>,
        events: &mut Vec<EditorEvent>,
        compact_copy: bool,
        compact_upload: bool,
        compact_compress: bool,
    ) {
        self.render_copy_action(ui, clip, events, compact_copy);
        self.render_upload_action(ui, clip, upload_progress, events, compact_upload);
        self.render_folder_action(ui, clip, events);
        self.render_compress_action(ui, clip, ctx, compact_compress);
        self.render_compress_options_toggle(ui);
        self.render_trim_export_cta(ui, clip, ctx);
    }

    fn render_upload_action(
        &self,
        ui: &mut Ui,
        clip: &LibraryClip,
        upload_progress: Option<f32>,
        events: &mut Vec<EditorEvent>,
        compact_upload: bool,
    ) {
        if let Some(progress) = upload_progress {
            render_inline_upload_progress(ui, progress, compact_upload);
            return;
        }
        let upload_clicked = if compact_upload {
            components::icon_button(ui, Icon::Upload, "Upload clip to nest.rip", false, false)
                .clicked()
        } else {
            components::secondary_button(ui, Some(Icon::Upload), "Upload")
                .on_hover_text("Upload clip to nest.rip and copy shareable link")
                .clicked()
        };
        if upload_clicked {
            events.push(EditorEvent::UploadToNestrip(clip.metadata.path.clone()));
        }
    }

    fn render_copy_action(
        &self,
        ui: &mut Ui,
        clip: &LibraryClip,
        events: &mut Vec<EditorEvent>,
        compact_copy: bool,
    ) {
        let copy_clicked = if compact_copy {
            components::icon_button(ui, Icon::Copy, "Copy file to clipboard", false, false)
                .clicked()
        } else {
            components::secondary_button(ui, Some(Icon::Copy), "Copy file")
                .on_hover_text("Copy clip file to clipboard (ready to paste into Discord)")
                .clicked()
        };
        if copy_clicked {
            match copy_file_to_clipboard(&clip.metadata.path) {
                Ok(()) => events.push(EditorEvent::ToastSuccess(
                    "Copied clip file to clipboard (ready to paste)".to_string(),
                )),
                Err(err) => events.push(EditorEvent::ToastError(format!(
                    "Clipboard copy failed: {err}"
                ))),
            }
        }
    }

    fn render_folder_action(&self, ui: &mut Ui, clip: &LibraryClip, events: &mut Vec<EditorEvent>) {
        if components::icon_button(ui, Icon::Folder, "Reveal in folder", false, false).clicked() {
            if let Err(err) = open_folder_selecting(&clip.metadata.path) {
                events.push(EditorEvent::ToastError(format!(
                    "Failed to open folder: {err}"
                )));
            }
        }
    }

    fn render_compress_action(
        &mut self,
        ui: &mut Ui,
        clip: &LibraryClip,
        ctx: &Context,
        compact_compress: bool,
    ) {
        if let Some(ref job) = self.active_compress {
            let prog = f32::from_bits(job.progress_bits.load(Ordering::Acquire)).clamp(0.0, 1.0);
            let out_name = job
                .output_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            render_inline_compress_progress(ui, prog, &out_name);
        } else {
            let comp_label = if compact_compress {
                preset_compact_button_label(self.compress_preset)
            } else {
                preset_button_label(self.compress_preset)
            };
            if components::secondary_button(ui, Some(Icon::Sparkles), comp_label)
                .on_hover_text(format!(
                    "Compress clip under {:.1} MB for Discord with optimal resolution and bitrate",
                    self.target_mb
                ))
                .clicked()
            {
                self.start_compress_export(clip, ctx);
            }
        }
    }

    fn render_compress_options_toggle(&mut self, ui: &mut Ui) {
        if components::icon_button(
            ui,
            Icon::SlidersHorizontal,
            "Compression options",
            self.show_compress_options,
            false,
        )
        .clicked()
        {
            self.show_compress_options = !self.show_compress_options;
        }
    }

    fn render_trim_export_cta(&mut self, ui: &mut Ui, clip: &LibraryClip, ctx: &Context) {
        let busy = self.active_trim.is_some() || self.active_compress.is_some();
        let is_compress_mode = self.export_mode == EditorExportMode::Compress;
        let trim_label = if self.active_trim.is_some() {
            "Exporting…"
        } else if is_compress_mode {
            "Compress"
        } else {
            "Export"
        };
        let trim_tip = if let Some(ref job) = self.active_trim {
            let out_name = job
                .output_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            format!("Exporting '{out_name}'…")
        } else if is_compress_mode {
            format!(
                "Export compressed clip under {:.1} MB (preferred export mode)",
                self.target_mb
            )
        } else if self.snap_in_to_keyframe || self.export_mode == EditorExportMode::Lossless {
            "Export lossless keyframe-aligned [In, Out] trim with enabled audio tracks".to_string()
        } else {
            "Export precise [In, Out] trim with enabled audio tracks".to_string()
        };
        let trim_clicked = ui
            .add_enabled_ui(!busy, |ui| {
                components::primary_button(
                    ui,
                    Some(if is_compress_mode {
                        Icon::Sparkles
                    } else {
                        Icon::Download
                    }),
                    trim_label,
                )
                .on_hover_text(trim_tip)
                .clicked()
            })
            .inner;
        if trim_clicked {
            if is_compress_mode {
                self.start_compress_export(clip, ctx);
            } else {
                self.start_trim_export(clip, ctx);
            }
        }
    }

    fn compute_live_compression_plan(&self, clip: &LibraryClip) -> Result<CompressionPlan> {
        let effective_duration = if self.compress_use_trim {
            (self.trim_out_secs - self.trim_in_secs).max(0.1)
        } else {
            clip.probe.duration_secs.max(0.1)
        };
        let active_audio_count = self.tracks.iter().filter(|t| t.is_active()).count() as u32;
        let target = CompressionTarget {
            duration_secs: effective_duration,
            target_size_mb: self.target_mb,
            source_width: clip.probe.width.max(2),
            source_height: clip.probe.height.max(2),
            source_fps: clip.probe.fps.clamp(1.0, 240.0) as f32,
            audio_tracks: active_audio_count,
            mix_audio_to_single_track: self.compress_mix_audio,
        };
        calculate_compression_plan(&target)
    }

    fn start_trim_export(&mut self, clip: &LibraryClip, ctx: &Context) {
        let input = clip.metadata.path.clone();
        let output = unique_derived_clip_path(&input, "trim");
        let enabled_audio_tracks = enabled_audio_track_ids(&self.tracks);

        let options = TrimOptions {
            start_secs: self.trim_in_secs,
            end_secs: self.trim_out_secs,
            enabled_audio_tracks,
            align_to_keyframe: self.snap_in_to_keyframe,
        };

        let (tx, rx) = bounded::<Result<TrimReport>>(1);
        let worker_out = output.clone();
        let worker_ctx = ctx.clone();

        let _ = thread::Builder::new()
            .name("cliprs-trim".to_string())
            .spawn(move || {
                let res = trim_clip(&input, &worker_out, &options);
                let _ = tx.send(res);
                worker_ctx.request_repaint();
            });

        self.active_trim = Some(ActiveTrimJob {
            output_path: output,
            rx,
        });
    }

    fn start_compress_export(&mut self, clip: &LibraryClip, ctx: &Context) {
        let input = clip.metadata.path.clone();
        let suffix = if (self.target_mb - DISCORD_FREE_TARGET_MB).abs() < 0.6 {
            "discord".to_string()
        } else {
            format!("{}mb", self.target_mb.round() as u32)
        };
        let output = unique_derived_clip_path(&input, &suffix);

        let trim_range = if self.compress_use_trim
            && (self.trim_in_secs > 0.05 || (clip.probe.duration_secs - self.trim_out_secs) > 0.05)
        {
            Some((self.trim_in_secs, self.trim_out_secs))
        } else {
            None
        };

        let options = CompressOptions {
            target_size_mb: self.target_mb,
            mix_audio_to_single_track: self.compress_mix_audio,
            enabled_audio_tracks: enabled_audio_track_ids(&self.tracks),
            trim_range,
        };

        let progress_bits = Arc::new(AtomicU32::new(0.0f32.to_bits()));
        let worker_progress = Arc::clone(&progress_bits);
        let (tx, rx) = bounded::<Result<CompressReport>>(1);
        let worker_out = output.clone();
        let worker_ctx = ctx.clone();

        let _ = thread::Builder::new()
            .name("cliprs-compress".to_string())
            .spawn(move || {
                let res = compress_for_target(&input, &worker_out, &options, |p| {
                    worker_progress.store(p.clamp(0.0, 1.0).to_bits(), Ordering::Release);
                    worker_ctx.request_repaint();
                });
                let _ = tx.send(res);
                worker_ctx.request_repaint();
            });

        self.active_compress = Some(ActiveCompressJob {
            output_path: output,
            progress_bits,
            rx,
        });
    }
}

impl Default for ClipEditor {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================
// Private Visual Subcomponents (Zero Stock `egui` Boilerplate)
// ============================================================================

fn render_empty_editor_state(ui: &mut Ui, has_library_clips: bool, events: &mut Vec<EditorEvent>) {
    let avail = ui.available_size();
    let (full_rect, _) = ui.allocate_exact_size(
        Vec2::new(avail.x.max(280.0), avail.y.max(240.0)),
        Sense::hover(),
    );

    let block_w = 380.0f32.min(full_rect.width() - SPACE_6 * 2.0).max(240.0);
    let block_h = 200.0;
    let block_rect = Rect::from_center_size(full_rect.center(), Vec2::new(block_w, block_h));

    let mut child_ui = ui.new_child(
        UiBuilder::new()
            .max_rect(block_rect)
            .layout(Layout::top_down(Align::Center)),
    );
    {
        let ui = &mut child_ui;
        ui.spacing_mut().item_spacing.y = 0.0;

        components::icon_widget(ui, Icon::Scissors, 36.0, ACCENT);
        ui.add_space(SPACE_4);

        ui.label(
            RichText::new("Choose a clip to edit")
                .font(font_semibold(22.0))
                .color(TEXT_PRIMARY),
        );

        ui.add_space(6.0);

        ui.label(
            RichText::new("Open a saved replay to trim it or adjust the audio.")
                .font(font_regular(13.0))
                .color(TEXT_SECONDARY),
        );

        ui.add_space(SPACE_5);

        if has_library_clips {
            let open_lbl_w = ui
                .painter()
                .layout_no_wrap(
                    "Open latest clip".to_owned(),
                    font_medium(12.5),
                    TEXT_PRIMARY,
                )
                .size()
                .x;
            let back_lbl_w = ui
                .painter()
                .layout_no_wrap(
                    "Back to library".to_owned(),
                    font_medium(12.5),
                    TEXT_PRIMARY,
                )
                .size()
                .x;
            let open_btn_w = 10.0 + 14.5 + 6.0 + open_lbl_w + 13.0;
            let back_btn_w = 13.0 + back_lbl_w + 13.0;
            let total_btns_w = open_btn_w + SPACE_2 + back_btn_w;

            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = SPACE_2;
                let pad = ((ui.available_width() - total_btns_w) * 0.5).max(0.0);
                ui.add_space(pad);
                if components::primary_button(ui, Some(Icon::Film), "Open latest clip").clicked() {
                    events.push(EditorEvent::OpenLatestClip);
                }
                if components::ghost_button(ui, None, "Back to library").clicked() {
                    events.push(EditorEvent::GoToLibrary);
                }
            });
        } else if components::primary_button(ui, Some(Icon::ChevronLeft), "Back to library")
            .clicked()
        {
            events.push(EditorEvent::GoToLibrary);
        }
    }
}

fn measure_trim_badge_w(ui: &Ui, label: &str, value: &str) -> f32 {
    let lbl_w = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font_medium(11.0), TEXT_SECONDARY)
        .size()
        .x;
    let val_w = ui
        .painter()
        .layout_no_wrap(value.to_owned(), font_mono(11.5), TEXT_PRIMARY)
        .size()
        .x;
    // 8px left + 8px right padding + 6px inner gap
    16.0 + lbl_w + 6.0 + val_w
}

fn render_trim_badge(ui: &mut Ui, label: &str, value: &str, value_color: Color32, accent: bool) {
    let lbl_galley =
        ui.painter()
            .layout_no_wrap(label.to_owned(), font_medium(11.0), TEXT_SECONDARY);
    let val_galley = ui
        .painter()
        .layout_no_wrap(value.to_owned(), font_mono(11.5), value_color);
    let pad_x = 8.0;
    let gap = 6.0;
    let total_w = pad_x * 2.0 + lbl_galley.size().x + gap + val_galley.size().x;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(total_w, 24.0), Sense::hover());

    if ui.is_rect_visible(rect) {
        let (fill, border) = if accent {
            (ACCENT_SOFT, ACCENT_BORDER)
        } else {
            (BG_INPUT, BORDER_SUBTLE)
        };
        let painter = ui.painter();
        painter.rect(
            rect,
            CORNER_SM,
            fill,
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );
        let lbl_w = lbl_galley.size().x;
        let lbl_h = lbl_galley.size().y;
        let val_h = val_galley.size().y;
        painter.galley(
            Pos2::new(rect.left() + pad_x, rect.center().y - lbl_h * 0.5),
            lbl_galley,
            TEXT_SECONDARY,
        );
        painter.galley(
            Pos2::new(
                rect.left() + pad_x + lbl_w + gap,
                rect.center().y - val_h * 0.5,
            ),
            val_galley,
            value_color,
        );
    }
}

fn favorite_star_button(ui: &mut Ui, is_favorite: bool, tooltip: &str) -> egui::Response {
    let desired = Vec2::splat(28.0);
    let (rect, response) = ui.allocate_exact_size(desired, Sense::click());
    if response.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    if ui.is_rect_visible(rect) {
        let hover_t = ui
            .ctx()
            .animate_bool_responsive(response.id.with("fav_hot"), response.hovered());
        let bg = if is_favorite {
            ACCENT_SOFT
        } else {
            Color32::TRANSPARENT.lerp_to_gamma(BG_CONTROL, hover_t)
        };
        let border = if is_favorite {
            ACCENT_BORDER
        } else {
            Color32::TRANSPARENT.lerp_to_gamma(BORDER_SUBTLE, hover_t)
        };
        let painter = ui.painter();
        painter.rect(
            rect,
            CORNER_SM,
            bg,
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );
        if is_favorite {
            components::paint_star_filled(painter, rect.center(), 7.2, ACCENT);
        } else {
            let col = TEXT_SECONDARY.lerp_to_gamma(TEXT_PRIMARY, hover_t);
            let icon_rect = Rect::from_center_size(rect.center(), Vec2::splat(15.0));
            components::paint_icon(painter, icon_rect, Icon::Star, col, 1.5);
        }
    }
    response.on_hover_text(tooltip)
}

#[derive(Debug, Default, Clone, Copy)]
struct TrackCellEvents {
    drag_started: bool,
    drag_stopped: bool,
    double_clicked: bool,
    mute_toggled: bool,
}

fn render_audio_track_cell(
    ui: &mut Ui,
    track: &mut TrackMixerState,
    cell_w: f32,
) -> TrackCellEvents {
    let mut ev = TrackCellEvents::default();
    let (active_icon, muted_icon) = track_semantic_icons(track.info.kind);
    let is_active = track.is_active();
    let display_icon = if track.muted { muted_icon } else { active_icon };
    let mute_btn_icon = match (track.info.kind, track.muted) {
        (AudioTrackKind::Microphone, true) => Icon::MicMuted,
        (AudioTrackKind::Microphone, false) => Icon::Mic,
        (_, true) => Icon::VolumeMuted,
        (_, false) => Icon::Volume,
    };
    let icon_color = if track.muted {
        DESTRUCTIVE
    } else if !is_active {
        TEXT_MUTED
    } else {
        TEXT_SECONDARY
    };
    let label_color = if is_active { TEXT_PRIMARY } else { TEXT_MUTED };
    let pct_text = if track.muted {
        "Muted".to_string()
    } else {
        format!("{:.0}%", track.volume_pct)
    };
    let pct_color = if track.muted {
        DESTRUCTIVE
    } else if !is_active {
        TEXT_MUTED
    } else if track.volume_pct > 100.5 {
        STATUS_WARNING
    } else {
        TEXT_PRIMARY
    };
    let mute_tooltip = if track.muted {
        "Unmute track"
    } else {
        "Mute track"
    };
    let codec_tooltip = format!(
        "Track #{} · {} · {} kHz · {}ch",
        track.info.track_id,
        track.info.codec.as_str().to_ascii_uppercase(),
        track.info.sample_rate / 1000,
        track.info.channels
    );
    let display_name = track_display_label(&track.info).to_owned();
    let (card_fill, card_border) = if track.muted {
        (BG_INPUT, DESTRUCTIVE_BORDER.gamma_multiply(0.55))
    } else if !is_active {
        (BG_INPUT, BORDER_SUBTLE)
    } else {
        (BG_CONTROL, BORDER_SUBTLE)
    };

    Frame::NONE
        .fill(card_fill)
        .stroke(Stroke::new(1.0, card_border))
        .corner_radius(CORNER_CONTROL)
        .inner_margin(Margin::same(10))
        .shadow(Shadow::NONE)
        .show(ui, |ui| {
            // Subtract 20px inner margin + 2px stroke so cell never expands past `cell_w`.
            let inner_w = (cell_w - 22.0).max(120.0);
            ui.set_width(inner_w);
            ui.spacing_mut().item_spacing.y = 0.0;

            let (top_rect, _) = ui.allocate_exact_size(Vec2::new(inner_w, 30.0), Sense::hover());

            // Right side first: mute toggle icon button + tabular mono percentage (`100%`/`Muted`).
            let right_start_x = {
                let mut right_ui = ui.new_child(
                    UiBuilder::new()
                        .max_rect(top_rect)
                        .layout(Layout::right_to_left(Align::Center)),
                );
                right_ui.spacing_mut().item_spacing.x = 6.0;
                if components::icon_button(
                    &mut right_ui,
                    mute_btn_icon,
                    mute_tooltip,
                    track.muted,
                    !track.muted,
                )
                .clicked()
                {
                    track.muted = !track.muted;
                    ev.mute_toggled = true;
                }
                right_ui.label(text_mono(pct_text, 11.5, pct_color));
                right_ui.cursor().right()
            };

            // Left side: live status dot + semantic vector icon + truncated track label.
            let left_max_x = (right_start_x - 8.0).max(top_rect.left() + 40.0);
            let left_rect =
                Rect::from_min_max(top_rect.min, Pos2::new(left_max_x, top_rect.bottom()));
            {
                let mut left_ui = ui.new_child(
                    UiBuilder::new()
                        .max_rect(left_rect)
                        .layout(Layout::left_to_right(Align::Center)),
                );
                left_ui.spacing_mut().item_spacing.x = 6.0;
                let (dot_rect, _) =
                    left_ui.allocate_exact_size(Vec2::new(7.0, 14.0), Sense::hover());
                let dot_col = if track.muted {
                    DESTRUCTIVE
                } else if is_active {
                    STATUS_LIVE
                } else {
                    TEXT_MUTED
                };
                left_ui
                    .painter()
                    .circle_filled(dot_rect.center(), 3.0, dot_col);
                components::icon_widget(&mut left_ui, display_icon, 14.5, icon_color);
                left_ui
                    .add(
                        Label::new(
                            RichText::new(display_name)
                                .font(font_medium(12.5))
                                .color(label_color),
                        )
                        .truncate(),
                    )
                    .on_hover_text(codec_tooltip);
            }

            let slider_w = inner_w.max(80.0);
            ui.add_enabled_ui(!track.muted, |ui| {
                let resp = components::sleek_slider(
                    ui,
                    ("clip_editor_track_vol", track.info.track_id),
                    &mut track.volume_pct,
                    0.0..=200.0,
                    slider_w,
                );
                if resp.drag_started() {
                    ev.drag_started = true;
                }
                if resp.changed() {
                    track.volume_pct = track.volume_pct.round();
                }
                if resp.double_clicked() {
                    track.volume_pct = 100.0;
                    ev.double_clicked = true;
                }
                if resp.drag_stopped() {
                    ev.drag_stopped = true;
                }
            });
        });

    ev
}

fn render_inline_compress_progress(ui: &mut Ui, progress: f32, output_filename: &str) {
    let clamped = progress.clamp(0.0, 1.0);
    let label = format!("Compressing {:>3.0}%", clamped * 100.0);
    let desired = Vec2::new(152.0, 32.0);
    let (rect, response) = ui.allocate_exact_size(desired, Sense::hover());

    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        painter.rect(
            rect,
            CORNER_CONTROL,
            BG_INPUT,
            Stroke::new(1.0, ACCENT_BORDER),
            StrokeKind::Inside,
        );

        // Soft progress fill sweep + crisp 2px bottom progress bar
        let fill_w = (rect.width() * clamped).clamp(0.0, rect.width());
        if fill_w > 1.0 {
            let sweep_rect =
                Rect::from_min_max(rect.min, Pos2::new(rect.left() + fill_w, rect.bottom()));
            painter.rect_filled(sweep_rect, CORNER_CONTROL, ACCENT_SOFT);

            let bar_rect = Rect::from_min_max(
                Pos2::new(rect.left() + 2.0, rect.bottom() - 3.0),
                Pos2::new(
                    (rect.left() + fill_w - 2.0).max(rect.left() + 2.0),
                    rect.bottom() - 1.0,
                ),
            );
            painter.rect_filled(bar_rect, CORNER_PILL, ACCENT);
        }

        let icon_rect = Rect::from_center_size(
            Pos2::new(rect.left() + 17.0, rect.center().y),
            Vec2::splat(14.0),
        );
        components::paint_icon(painter, icon_rect, Icon::Sparkles, ACCENT_HOVER, 1.6);

        let galley = painter.layout_no_wrap(label, font_mono(11.5), TEXT_PRIMARY);
        painter.galley(
            Pos2::new(rect.left() + 30.0, rect.center().y - galley.size().y * 0.5),
            galley,
            TEXT_PRIMARY,
        );
    }

    if !output_filename.is_empty() {
        response.on_hover_text(format!("Writing '{output_filename}'…"));
    }
}

fn render_inline_upload_progress(ui: &mut Ui, progress: f32, compact: bool) {
    let clamped = progress.clamp(0.0, 1.0);
    let pct = (clamped * 100.0).round() as u32;
    let (label, desired_w) = if compact {
        (format!("{pct:>3}%"), 72.0)
    } else {
        (format!("Uploading {pct}%"), 132.0)
    };
    let (rect, response) = ui.allocate_exact_size(Vec2::new(desired_w, 32.0), Sense::hover());

    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        painter.rect(
            rect,
            CORNER_CONTROL,
            BG_INPUT,
            Stroke::new(1.0, ACCENT_BORDER),
            StrokeKind::Inside,
        );

        let fill_w = (rect.width() * clamped).clamp(0.0, rect.width());
        if fill_w > 1.0 {
            let sweep_rect =
                Rect::from_min_max(rect.min, Pos2::new(rect.left() + fill_w, rect.bottom()));
            painter.rect_filled(sweep_rect, CORNER_CONTROL, ACCENT_SOFT);

            let bar_rect = Rect::from_min_max(
                Pos2::new(rect.left() + 2.0, rect.bottom() - 3.0),
                Pos2::new(
                    (rect.left() + fill_w - 2.0).max(rect.left() + 2.0),
                    rect.bottom() - 1.0,
                ),
            );
            painter.rect_filled(bar_rect, CORNER_PILL, ACCENT);
        }

        let icon_rect = Rect::from_center_size(
            Pos2::new(rect.left() + 16.0, rect.center().y),
            Vec2::splat(14.0),
        );
        components::paint_icon(painter, icon_rect, Icon::Upload, ACCENT_HOVER, 1.6);

        let galley = painter.layout_no_wrap(label, font_mono(11.5), TEXT_PRIMARY);
        painter.galley(
            Pos2::new(rect.left() + 28.0, rect.center().y - galley.size().y * 0.5),
            galley,
            TEXT_PRIMARY,
        );
    }

    let _ = response.on_hover_text(format!("Uploading clip to nest.rip ({pct}%)…"));
}

fn track_semantic_icons(kind: AudioTrackKind) -> (Icon, Icon) {
    match kind {
        AudioTrackKind::GameSystem => (Icon::Headphones, Icon::VolumeMuted),
        AudioTrackKind::Microphone => (Icon::Mic, Icon::MicMuted),
        AudioTrackKind::VoiceChat => (Icon::Volume, Icon::VolumeMuted),
    }
}

fn track_display_label(info: &AudioTrackInfo) -> &str {
    if !info.label.is_empty() && info.label != "Game / System" {
        &info.label
    } else {
        match info.kind {
            AudioTrackKind::GameSystem => "Game Audio",
            AudioTrackKind::Microphone => "Microphone",
            AudioTrackKind::VoiceChat => "Voice Chat",
        }
    }
}

fn format_video_codec(codec: VideoCodec) -> &'static str {
    codec.display_label()
}

fn format_clip_spec_readout(clip: &LibraryClip) -> String {
    format!(
        "{}×{}   {:.0} fps   {}   {}",
        clip.probe.width,
        clip.probe.height,
        clip.probe.fps,
        format_video_codec(clip.probe.video_codec),
        format_bytes(clip.metadata.size_bytes)
    )
}

fn format_timestamp_tenths(secs: f64) -> String {
    let clamped = if secs.is_finite() && secs > 0.0 {
        secs
    } else {
        0.0
    };
    let total_tenths = (clamped * 10.0).round() as u64;
    let tenths = total_tenths % 10;
    let total_secs = total_tenths / 10;
    let mins = total_secs / 60;
    let rem_secs = total_secs % 60;
    format!("{mins:02}:{rem_secs:02}.{tenths}")
}

fn format_editor_clip_title(clip: &LibraryClip) -> String {
    let title = crate::ui::library::format_clip_title(clip);
    let date = clip
        .metadata
        .created_at_utc
        .with_timezone(&Local)
        .format("%b %d, %H:%M")
        .to_string();
    if title.starts_with(&date) {
        title
    } else {
        format!("{title}  ·  {date}")
    }
}

// ============================================================================
// Pure Timeline, Keyframe Snap, Track Mask & Output Path Helpers (Unit-Tested)
// ============================================================================

/// Clamp `[in_secs, out_secs]` cleanly inside `[0.0, duration]` while maintaining a
/// minimum selection span (`MIN_TRIM_SPAN_SECS`, or `duration` for ultra-short clips).
pub fn clamp_trim_range(in_secs: f64, out_secs: f64, duration: f64) -> (f64, f64) {
    let dur = if duration.is_finite() && duration > 0.0 {
        duration
    } else {
        return (0.0, 0.0);
    };
    let min_span = MIN_TRIM_SPAN_SECS.min(dur);

    let mut start = if in_secs.is_finite() {
        in_secs.clamp(0.0, dur)
    } else {
        0.0
    };
    let mut end = if out_secs.is_finite() {
        out_secs.clamp(0.0, dur)
    } else {
        dur
    };

    if end < start + min_span {
        if start + min_span <= dur {
            end = start + min_span;
        } else {
            end = dur;
            start = (dur - min_span).max(0.0);
        }
    }

    (start, end)
}

/// Snap `timestamp_secs` to the IDR keyframe at or immediately before it (matching
/// `cliprs_editor::trim_clip_lossless` semantics).
pub fn snap_to_keyframe_before(timestamp_secs: f64, keyframes: &[f64]) -> f64 {
    if keyframes.is_empty() || !timestamp_secs.is_finite() {
        return timestamp_secs.max(0.0);
    }
    let target = timestamp_secs + 0.001;
    let mut best: Option<f64> = None;
    for &kf in keyframes {
        if kf <= target {
            best = Some(kf);
        } else {
            break;
        }
    }
    best.unwrap_or(keyframes[0]).max(0.0)
}

/// Return the IDR keyframe strictly before `timestamp_secs` (with 50 ms step-back tolerance).
pub fn prev_keyframe(timestamp_secs: f64, keyframes: &[f64]) -> f64 {
    if keyframes.is_empty() {
        return 0.0;
    }
    let threshold = timestamp_secs - 0.05;
    for &kf in keyframes.iter().rev() {
        if kf < threshold {
            return kf.max(0.0);
        }
    }
    keyframes[0].max(0.0)
}

/// Return the IDR keyframe strictly after `timestamp_secs` (or `duration` if past the last).
pub fn next_keyframe(timestamp_secs: f64, keyframes: &[f64], duration: f64) -> f64 {
    let threshold = timestamp_secs + 0.05;
    for &kf in keyframes {
        if kf > threshold {
            return kf.min(duration.max(0.0));
        }
    }
    duration.max(0.0)
}

/// Build `enabled_audio_tracks` option from per-track UI mixer controls:
/// - `None` when all tracks are active (preserves every track cleanly)
/// - `Some(ids)` when one or more tracks are muted or set to `0%` volume (empty `Vec` = muted video).
pub fn enabled_audio_track_ids(tracks: &[TrackMixerState]) -> Option<Vec<u8>> {
    if tracks.is_empty() {
        return None;
    }
    let active: Vec<u8> = tracks
        .iter()
        .filter(|t| t.is_active())
        .map(|t| t.info.track_id)
        .collect();
    if active.len() == tracks.len() {
        None
    } else {
        Some(active)
    }
}

/// Generate a non-clobbering sibling `.mp4` path with `suffix` (e.g. `clip_trim.mp4`, `clip_trim-2.mp4`).
pub fn unique_derived_clip_path(input: &Path, suffix: &str) -> PathBuf {
    let parent = input.parent().unwrap_or_else(|| Path::new("."));
    let stem = input
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "clip".to_string());

    let first = parent.join(format!("{stem}_{suffix}.mp4"));
    if !first.exists() {
        return first;
    }
    for n in 2..=9999u32 {
        let candidate = parent.join(format!("{stem}_{suffix}-{n}.mp4"));
        if !candidate.exists() {
            return candidate;
        }
    }
    first
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use cliprs_common::{AudioCodec, AudioTrackKind, ClipMetadata};
    use cliprs_editor::ClipProbe;
    use tempfile::tempdir;

    use super::*;
    use crate::ui::library::ThumbnailState;

    fn make_test_clip(path: PathBuf, duration_secs: f64) -> LibraryClip {
        let filename = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "test.mp4".to_string());
        let audio_tracks = vec![
            AudioTrackInfo {
                track_id: 1,
                kind: AudioTrackKind::GameSystem,
                codec: AudioCodec::Aac,
                sample_rate: 48_000,
                channels: 2,
                label: AudioTrackKind::GameSystem.label().to_string(),
            },
            AudioTrackInfo {
                track_id: 2,
                kind: AudioTrackKind::Microphone,
                codec: AudioCodec::Aac,
                sample_rate: 48_000,
                channels: 2,
                label: AudioTrackKind::Microphone.label().to_string(),
            },
            AudioTrackInfo {
                track_id: 3,
                kind: AudioTrackKind::VoiceChat,
                codec: AudioCodec::Aac,
                sample_rate: 48_000,
                channels: 2,
                label: AudioTrackKind::VoiceChat.label().to_string(),
            },
        ];

        LibraryClip {
            metadata: ClipMetadata {
                id: "clip-test-1".to_string(),
                path,
                filename,
                created_at_utc: Utc::now(),
                duration_secs,
                width: 1280,
                height: 720,
                size_bytes: 1_677_721,
                game_tag: Some("Valorant".to_string()),
                audio_tracks: audio_tracks.clone(),
                thumbnail_path: None,
            },
            probe: ClipProbe {
                duration_secs,
                width: 1280,
                height: 720,
                fps: 30.0,
                video_codec: VideoCodec::H264,
                keyframe_timestamps_secs: vec![0.0, 2.0, 4.0, 6.0, 8.0, 10.0],
                audio_tracks,
                size_bytes: 1_677_721,
                fast_start: true,
                video_sample_count: (duration_secs * 30.0) as usize,
            },
            cache_key: "test-key".to_string(),
            thumbnail_path: PathBuf::from("thumb.png"),
            thumbnail_state: ThumbnailState::Pending,
        }
    }

    #[test]
    fn clamps_trim_range_within_duration_and_min_span() {
        assert_eq!(clamp_trim_range(-5.0, 40.0, 30.0), (0.0, 30.0));
        assert_eq!(clamp_trim_range(10.0, 20.0, 30.0), (10.0, 20.0));

        // End dragged at or before start keeps minimum span cleanly.
        let (s, e) = clamp_trim_range(10.0, 10.0, 30.0);
        assert!((s - 10.0).abs() < 1e-6);
        assert!((e - (10.0 + MIN_TRIM_SPAN_SECS)).abs() < 1e-6);

        // Near EOF start clamps back so span fits inside duration.
        let (s2, e2) = clamp_trim_range(29.95, 30.0, 30.0);
        assert!((e2 - 30.0).abs() < 1e-6);
        assert!((s2 - (30.0 - MIN_TRIM_SPAN_SECS)).abs() < 1e-6);

        // Zero duration returns (0, 0).
        assert_eq!(clamp_trim_range(1.0, 2.0, 0.0), (0.0, 0.0));
    }

    #[test]
    fn snaps_and_steps_keyframes_accurately() {
        let kfs = [0.0, 2.0, 4.0, 6.0, 8.0];
        assert_eq!(snap_to_keyframe_before(0.0, &kfs), 0.0);
        assert_eq!(snap_to_keyframe_before(1.9, &kfs), 0.0);
        assert_eq!(snap_to_keyframe_before(2.0, &kfs), 2.0);
        assert_eq!(snap_to_keyframe_before(5.5, &kfs), 4.0);
        assert_eq!(snap_to_keyframe_before(12.0, &kfs), 8.0);

        assert_eq!(prev_keyframe(4.0, &kfs), 2.0);
        assert_eq!(prev_keyframe(4.02, &kfs), 2.0);
        assert_eq!(prev_keyframe(0.0, &kfs), 0.0);

        assert_eq!(next_keyframe(2.0, &kfs, 10.0), 4.0);
        assert_eq!(next_keyframe(8.0, &kfs, 10.0), 10.0);
    }

    #[test]
    fn computes_enabled_audio_track_mask_from_mixer_state() {
        let make = |id: u8, kind: AudioTrackKind| {
            TrackMixerState::from_info(AudioTrackInfo {
                track_id: id,
                kind,
                codec: AudioCodec::Aac,
                sample_rate: 48_000,
                channels: 2,
                label: kind.label().to_string(),
            })
        };

        let mut tracks = vec![
            make(1, AudioTrackKind::GameSystem),
            make(2, AudioTrackKind::Microphone),
            make(3, AudioTrackKind::VoiceChat),
        ];
        assert_eq!(enabled_audio_track_ids(&tracks), None);

        tracks[1].muted = true;
        assert_eq!(enabled_audio_track_ids(&tracks), Some(vec![1, 3]));

        tracks[2].volume_pct = 0.0;
        assert_eq!(enabled_audio_track_ids(&tracks), Some(vec![1]));

        tracks[0].muted = true;
        assert_eq!(enabled_audio_track_ids(&tracks), Some(vec![]));
    }

    #[test]
    fn derived_clip_path_avoids_overwriting_existing_exports() {
        let dir = tempdir().expect("tempdir");
        let src = dir.path().join("2026-12-15_22-00-00_Valorant.mp4");
        let first = unique_derived_clip_path(&src, "trim");
        assert_eq!(
            first.file_name().unwrap().to_string_lossy(),
            "2026-12-15_22-00-00_Valorant_trim.mp4"
        );
        std::fs::write(&first, b"stub").expect("write");

        let second = unique_derived_clip_path(&src, "trim");
        assert_eq!(
            second.file_name().unwrap().to_string_lossy(),
            "2026-12-15_22-00-00_Valorant_trim-2.mp4"
        );
    }

    #[test]
    fn loop_selection_wraps_playhead_back_to_trim_in() {
        let mut editor = ClipEditor::new();
        editor.clip = Some(make_test_clip(PathBuf::from("sample.mp4"), 12.0));
        editor.trim_in_secs = 2.0;
        editor.trim_out_secs = 6.0;
        editor.playhead_secs = 5.95;
        editor.is_playing = true;
        editor.loop_selection = true;

        // Advancing past trim_out wraps cleanly back to trim_in + overshoot while staying playing.
        let wrapped = editor.tick_playback(0.10);
        assert!(wrapped);
        assert!(editor.is_playing());
        assert!((editor.playhead_secs - 2.05).abs() < 1e-6);

        // Mid-selection advance does not wrap.
        let wrapped_mid = editor.tick_playback(0.50);
        assert!(!wrapped_mid);
        assert!(editor.is_playing());
        assert!((editor.playhead_secs - 2.55).abs() < 1e-6);

        // Disabling loop stops playback cleanly at trim_out.
        editor.loop_selection = false;
        editor.playhead_secs = 5.95;
        let wrapped_off = editor.tick_playback(0.10);
        assert!(!wrapped_off);
        assert!(!editor.is_playing());
        assert!((editor.playhead_secs - 6.0).abs() < 1e-6);
    }

    #[test]
    fn close_if_path_clears_matching_clip_and_preserves_non_matching() {
        let mut editor = ClipEditor::new();
        let opened = PathBuf::from("/tmp/2026-12-15_22-00-00_Valorant.mp4");
        let other = PathBuf::from("/tmp/2026-12-15_22-05-00_CounterStrike.mp4");

        let clip = make_test_clip(opened.clone(), 12.0);
        editor.tracks = clip
            .probe
            .audio_tracks
            .iter()
            .cloned()
            .map(TrackMixerState::from_info)
            .collect();
        editor.clip = Some(clip);
        editor.trim_in_secs = 2.0;
        editor.trim_out_secs = 9.0;
        editor.playhead_secs = 4.5;
        editor.is_playing = true;
        editor.show_compress_options = true;

        // Non-matching path leaves active editor state untouched.
        editor.close_if_path(&other);
        assert!(editor.has_open_clip());
        assert!(editor.is_playing());
        assert_eq!(editor.tracks.len(), 3);
        assert!((editor.trim_out_secs - 9.0).abs() < 1e-6);

        // Matching path stops playback, drops clip & tracks, and resets trim state cleanly.
        editor.close_if_path(&opened);
        assert!(!editor.has_open_clip());
        assert!(!editor.is_playing());
        assert!(editor.preview_texture.is_none());
        assert!(editor.tracks.is_empty());
        assert_eq!(editor.playhead_secs, 0.0);
        assert_eq!(editor.trim_in_secs, 0.0);
        assert_eq!(editor.trim_out_secs, 0.0);
        assert!(!editor.show_compress_options);
    }

    #[test]
    fn headless_editor_fits_above_the_fold_at_1280x800_and_1024x700() {
        use crate::ui::theme::apply_cliprs_theme;

        let ctx = Context::default();
        apply_cliprs_theme(&ctx);

        // 1. Empty state renders cleanly without panicking.
        let mut empty_editor = ClipEditor::new();
        for has_clips in [false, true] {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1080.0, 800.0))),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(BG_CANVAS))
                    .show(ui, |ui| {
                        let _ = empty_editor.show(ui, has_clips, None);
                    });
            });
            out.textures_delta.clear();
            assert!(!out.shapes.is_empty());
        }

        // 2. Loaded 3-track clip fits cleanly above the fold at 1024×700, 1280×800, 1920×1080, 2560×1440
        let mut editor = ClipEditor::new();
        let clip = make_test_clip(PathBuf::from("2026-12-15_22-10-00_Valorant.mp4"), 30.0);
        editor.tracks = clip
            .probe
            .audio_tracks
            .iter()
            .cloned()
            .map(TrackMixerState::from_info)
            .collect();
        editor.trim_out_secs = 30.0;
        editor.clip = Some(clip);

        for (w, h, show_opts, upload_prog) in [
            (940.0, 620.0 - crate::ui::header::HEIGHT, false, None),
            (1024.0, 700.0 - crate::ui::header::HEIGHT, false, None),
            (1024.0, 700.0 - crate::ui::header::HEIGHT, true, None),
            (1280.0, 800.0 - crate::ui::header::HEIGHT, false, None),
            (1280.0, 800.0 - crate::ui::header::HEIGHT, true, None),
            (1920.0, 1080.0 - crate::ui::header::HEIGHT, false, None),
            (1920.0, 1080.0 - crate::ui::header::HEIGHT, true, None),
            (2560.0, 1440.0 - crate::ui::header::HEIGHT, false, None),
            (1080.0, 800.0, true, None),
            (1080.0, 800.0, false, Some(0.48)),
            (824.0, 700.0, false, None),
            (824.0, 700.0, true, None),
            (824.0, 700.0, false, Some(0.48)),
        ] {
            editor.show_compress_options = show_opts;
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h))),
                ..Default::default()
            };
            let mut used_rect = Rect::NOTHING;
            let mut out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(BG_CANVAS))
                    .show(ui, |ui| {
                        let _ = editor.show(ui, true, upload_prog);
                        used_rect = ui.min_rect();
                    });
            });
            out.textures_delta.clear();
            assert!(
                used_rect.bottom() <= h + 2.0,
                "editor overflowed vertically at {w}x{h} (opts={show_opts}, upload={upload_prog:?}): bottom={} > {h}",
                used_rect.bottom()
            );
            assert!(
                used_rect.right() <= w + 2.0,
                "editor overflowed horizontally at {w}x{h} (opts={show_opts}, upload={upload_prog:?}): right={} > {w}",
                used_rect.right()
            );
        }
    }

    #[test]
    fn editor_keyboard_shortcuts_and_rename_update_work_headlessly() {
        use crate::ui::theme::apply_cliprs_theme;

        let ctx = Context::default();
        apply_cliprs_theme(&ctx);

        let mut editor = ClipEditor::new();
        let old_path = PathBuf::from("/tmp/2026-12-15_22-10-00_Valorant.mp4");
        let clip = make_test_clip(old_path.clone(), 20.0);
        editor.tracks = clip
            .probe
            .audio_tracks
            .iter()
            .cloned()
            .map(TrackMixerState::from_info)
            .collect();
        editor.trim_out_secs = 20.0;
        editor.playhead_secs = 5.0;
        editor.snap_in_to_keyframe = false;
        editor.clip = Some(clip);

        let run_key = |editor: &mut ClipEditor, key: Key, shift: bool| -> Vec<EditorEvent> {
            let mods = egui::Modifiers {
                shift,
                ..egui::Modifiers::NONE
            };
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1080.0, 800.0))),
                events: vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: mods,
                }],
                ..Default::default()
            };
            let mut emitted = Vec::new();
            let mut out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(BG_CANVAS))
                    .show(ui, |ui| {
                        emitted = editor.show(ui, true, None);
                    });
            });
            out.textures_delta.clear();
            emitted
        };

        // ArrowRight steps +0.1s; Shift+ArrowRight steps +1.0s; ArrowLeft steps -0.1s
        let _ = run_key(&mut editor, Key::ArrowRight, false);
        assert!((editor.playhead_secs - 5.1).abs() < 1e-6);
        let _ = run_key(&mut editor, Key::ArrowRight, true);
        assert!((editor.playhead_secs - 6.1).abs() < 1e-6);
        let _ = run_key(&mut editor, Key::ArrowLeft, false);
        assert!((editor.playhead_secs - 6.0).abs() < 1e-6);

        // `I` sets trim_in at playhead (6.0s); step to 12.0s and `O` sets trim_out
        let _ = run_key(&mut editor, Key::I, false);
        assert!((editor.trim_in_secs - 6.0).abs() < 1e-6);
        editor.playhead_secs = 12.0;
        let _ = run_key(&mut editor, Key::O, false);
        assert!((editor.trim_out_secs - 12.0).abs() < 1e-6);

        // `L` toggles loop_selection
        assert!(!editor.loop_selection);
        let _ = run_key(&mut editor, Key::L, false);
        assert!(editor.loop_selection);

        // `Escape` emits GoToLibrary
        let esc_events = run_key(&mut editor, Key::Escape, false);
        assert!(esc_events
            .iter()
            .any(|e| matches!(e, EditorEvent::GoToLibrary)));

        // In-place rename updates open clip path without dropping trim range.
        let new_path = PathBuf::from("/tmp/renamed_clutch.mp4");
        let updated = make_test_clip(new_path.clone(), 20.0);
        editor.update_open_clip_after_rename(&old_path, updated);
        assert_eq!(editor.current_clip_path(), Some(new_path.as_path()));
        assert!((editor.trim_in_secs - 6.0).abs() < 1e-6);
        assert!((editor.trim_out_secs - 12.0).abs() < 1e-6);
    }

    #[test]
    fn clicking_video_viewport_toggles_playback_and_seek_restarts_stream_while_playing() {
        use crate::ui::theme::apply_cliprs_theme;

        let ctx = Context::default();
        apply_cliprs_theme(&ctx);

        let mut editor = ClipEditor::new();
        let clip = make_test_clip(PathBuf::from("2026-12-16_12-00-00_Roblox.mp4"), 20.0);
        editor.tracks = clip
            .probe
            .audio_tracks
            .iter()
            .cloned()
            .map(TrackMixerState::from_info)
            .collect();
        editor.trim_out_secs = 20.0;
        editor.clip = Some(clip);

        // Initial render; click center of video viewport region (top ~56px is header bar).
        let click_pos = Pos2::new(540.0, 220.0);
        let run = |editor: &mut ClipEditor, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1080.0, 800.0))),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(BG_CANVAS))
                    .show(ui, |ui| {
                        let _ = editor.show(ui, true, None);
                    });
            });
            out.textures_delta.clear();
        };

        run(&mut editor, vec![]);
        assert!(!editor.is_playing());

        // Click video viewport -> starts playback and continuous video stream.
        run(
            &mut editor,
            vec![
                egui::Event::PointerMoved(click_pos),
                egui::Event::PointerButton {
                    pos: click_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        run(
            &mut editor,
            vec![egui::Event::PointerButton {
                pos: click_pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(editor.is_playing());
        assert!(editor.playback_buffering);
        let gen_after_play = editor.stream_generation;
        assert!(gen_after_play > 0);

        // Seeking while playing updates playhead, bumps stream generation, and remains playing.
        editor.seek_to_timestamp(7.5, &ctx);
        assert!(editor.is_playing());
        assert!(editor.playback_buffering);
        assert!((editor.playhead_secs - 7.5).abs() < 1e-6);
        assert!(editor.stream_generation > gen_after_play);

        // Clicking video viewport again pauses playback cleanly.
        run(
            &mut editor,
            vec![egui::Event::PointerButton {
                pos: click_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        run(
            &mut editor,
            vec![egui::Event::PointerButton {
                pos: click_pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(!editor.is_playing());
        assert!(!editor.playback_buffering);
    }

    #[test]
    fn stale_preview_frames_are_strictly_rejected_across_seeks_clips_and_playback() {
        let ctx = Context::default();
        let mut editor = ClipEditor::new();
        let path_a = PathBuf::from("/tmp/clip_a.mp4");
        let path_b = PathBuf::from("/tmp/clip_b.mp4");
        editor.clip = Some(make_test_clip(path_a.clone(), 20.0));
        editor.trim_out_secs = 20.0;
        editor.seek_generation = 5;
        editor.min_valid_request_id = 10;
        editor.last_request_id = 12;

        let make_frame = |gen: u64, req_id: u64, path: &Path, ts: f64| DecodedPreview {
            generation: gen,
            request_id: req_id,
            clip_path: path.to_path_buf(),
            timestamp_secs: ts,
            image: Ok(ColorImage::filled([4, 4], Color32::WHITE)),
        };

        // 1. Outdated generation rejected.
        assert!(!editor.apply_decoded_preview(make_frame(4, 12, &path_a, 1.0), &ctx));
        assert!(!editor.has_preview_frame());

        // 2. Wrong clip path rejected.
        assert!(!editor.apply_decoded_preview(make_frame(5, 12, &path_b, 2.0), &ctx));
        assert!(!editor.has_preview_frame());

        // 3. Stale request_id below min_valid_request_id rejected.
        assert!(!editor.apply_decoded_preview(make_frame(5, 9, &path_a, 3.0), &ctx));
        assert!(!editor.has_preview_frame());

        // 4. Intermediate request_id while idle (not dragging) rejected so resting frame stays exact.
        assert!(!editor.apply_decoded_preview(make_frame(5, 11, &path_a, 4.0), &ctx));
        assert!(!editor.has_preview_frame());

        // 5. While actively playing, single-frame preview results are always rejected.
        editor.is_playing = true;
        assert!(!editor.apply_decoded_preview(make_frame(5, 12, &path_a, 5.0), &ctx));
        assert!(!editor.has_preview_frame());

        // 6. Paused + exact generation + exact latest request_id + matching clip is accepted.
        editor.is_playing = false;
        assert!(editor.apply_decoded_preview(make_frame(5, 12, &path_a, 5.25), &ctx));
        assert!(editor.has_preview_frame());
        assert!((editor.preview_timestamp_secs() - 5.25).abs() < 1e-6);

        // 7. During continuous scrub drag, newer frame within active generation is accepted,
        //    and out-of-order older frame is rejected.
        editor.drag_mode = TimelineDragMode::Playhead;
        editor.last_request_id = 15;
        assert!(editor.apply_decoded_preview(make_frame(5, 14, &path_a, 6.0), &ctx));
        assert!((editor.preview_timestamp_secs() - 6.0).abs() < 1e-6);
        assert!(!editor.apply_decoded_preview(make_frame(5, 13, &path_a, 4.5), &ctx));
        assert!((editor.preview_timestamp_secs() - 6.0).abs() < 1e-6);
    }

    #[test]
    fn rapid_seeking_restarts_short_loop_wrap_and_open_close_cycles_stay_isolated() {
        let ctx = Context::default();
        let mut editor = ClipEditor::new();
        let p1 = PathBuf::from("/tmp/loop_clip_1.mp4");
        let p2 = PathBuf::from("/tmp/loop_clip_2.mp4");

        // Rapid open/close cycles cleanly reset state and bump generations without leaking frames.
        let mut prev_gen = editor.seek_generation;
        for i in 0..5 {
            let p = if i % 2 == 0 { &p1 } else { &p2 };
            let clip = make_test_clip(p.clone(), 10.0);
            editor.open_clip(clip, &ctx);
            assert!(editor.has_open_clip());
            assert!(editor.seek_generation > prev_gen);
            prev_gen = editor.seek_generation;
            assert!(!editor.can_undo());
            assert!(!editor.can_redo());

            editor.close_if_path(p);
            assert!(!editor.has_open_clip());
            assert!(editor.preview_texture.is_none());
            assert!(editor.seek_generation > prev_gen);
            prev_gen = editor.seek_generation;
        }

        // Ultra-short trim loop (0.25s): generation-tagged frame poll never leaks pre-wrap frames.
        let clip = make_test_clip(p1.clone(), 10.0);
        editor.clip = Some(clip);
        editor.trim_in_secs = 2.0;
        editor.trim_out_secs = 2.25;
        editor.playhead_secs = 2.22;
        editor.loop_selection = true;
        editor.is_playing = true;
        assert!(editor.tick_playback(0.05));
        assert!((editor.playhead_secs - 2.02).abs() < 1e-6);

        // Rapid seeks bump both seek_generation and stream_generation monotonically.
        let mut last_stream_gen = editor.stream_generation;
        for ts in [1.0, 5.5, 2.0, 9.9, 0.0, 4.2] {
            editor.seek_to_timestamp(ts, &ctx);
            assert!(editor.stream_generation > last_stream_gen);
            last_stream_gen = editor.stream_generation;
            assert!((editor.playhead_secs - ts).abs() < 1e-6);
            assert!(editor.playback_buffering);
        }

        // Repeated play/pause restarts stay clean and never advance while buffering.
        for _ in 0..4 {
            editor.stop_playback();
            assert!(!editor.is_playing());
            editor.toggle_play_pause(&ctx);
            assert!(editor.is_playing());
            assert!(editor.playback_buffering);
            assert!(editor.stream_generation > last_stream_gen);
            last_stream_gen = editor.stream_generation;
        }

        // Verify worker rejects frames tagged with old generation even for short 0.25s loops.
        let (tx, rx) = bounded::<StreamedVideoFrame>(8);
        let old_gen = last_stream_gen - 1;
        tx.send(StreamedVideoFrame::Frame {
            generation: old_gen,
            timestamp_secs: 2.24,
            image: ColorImage::filled([2, 2], Color32::RED),
        })
        .unwrap();
        tx.send(StreamedVideoFrame::Frame {
            generation: last_stream_gen,
            timestamp_secs: 2.01,
            image: ColorImage::filled([2, 2], Color32::GREEN),
        })
        .unwrap();
        editor.playback_worker.rx = rx;
        editor.playback_worker.failed = false;
        editor.playback_worker.queued = None;
        let polled =
            editor
                .playback_worker
                .poll_frame_for_timestamp(last_stream_gen, 2.20, true, None);
        let (ts, img) = polled.expect("current generation frame should pass");
        assert!((ts - 2.01).abs() < 1e-6);
        assert_eq!(img[(0, 0)], Color32::GREEN);

        // Verify PlaybackStreamParams publishes live playhead + buffering state atomically.
        let params = PlaybackStreamParams::new(1.0, 5.0, true);
        assert!(params.is_buffering());
        params.update_playhead(3.25, false);
        assert!(!params.is_buffering());
        assert!((params.playhead_secs() - 3.25).abs() < 1e-6);
    }

    #[test]
    fn undo_redo_history_tracks_edits_caps_at_100_coalesces_drags_and_resets_on_clip_switch() {
        let ctx = Context::default();
        let mut editor = ClipEditor::new();
        let clip = make_test_clip(PathBuf::from("/tmp/hist_1.mp4"), 120.0);
        editor.open_clip(clip, &ctx);
        assert!(!editor.can_undo());
        assert!(!editor.can_redo());

        // No-op push is ignored.
        let s0 = editor.capture_snapshot();
        editor.history.push_change(s0.clone(), &s0);
        assert_eq!(editor.history.undo_len(), 0);

        // Trim edit + track mute + undo + redo.
        editor.set_trim_range(10.0, 50.0);
        let s1 = editor.capture_snapshot();
        editor.history.push_change(s0, &s1);
        editor.tracks[1].muted = true;
        let s2 = editor.capture_snapshot();
        editor.history.push_change(s1, &s2);
        assert_eq!(editor.history.undo_len(), 2);

        assert!(editor.undo(&ctx));
        assert!(!editor.tracks[1].muted);
        assert!((editor.trim_in_secs - 10.0).abs() < 1e-6);
        assert_eq!(editor.history.redo_len(), 1);

        assert!(editor.undo(&ctx));
        assert!((editor.trim_in_secs - 0.0).abs() < 1e-6);
        assert_eq!(editor.history.redo_len(), 2);

        assert!(editor.redo(&ctx));
        assert!((editor.trim_in_secs - 10.0).abs() < 1e-6);

        // New edit clears redo stack.
        let before_new = editor.capture_snapshot();
        editor.tracks[0].volume_pct = 150.0;
        let after_new = editor.capture_snapshot();
        editor.history.push_change(before_new, &after_new);
        assert_eq!(editor.history.redo_len(), 0);
        assert!(!editor.can_redo());

        // Drag coalescing produces ONE entry for multiple intermediate values.
        let before_len = editor.history.undo_len();
        editor.history.begin_drag(editor.capture_snapshot());
        for v in [12.0, 14.0, 16.0, 18.0, 20.0] {
            editor.set_trim_range(v, 50.0);
        }
        let after_drag = editor.capture_snapshot();
        editor.history.commit_drag(&after_drag);
        assert_eq!(editor.history.undo_len(), before_len + 1);
        assert!(editor.undo(&ctx));
        assert!((editor.trim_in_secs - 10.0).abs() < 1e-6);

        // Cap at MAX_UNDO_HISTORY (100).
        editor.history.reset();
        for i in 1..=130 {
            let before = editor.capture_snapshot();
            editor.set_trim_range(i as f64 * 0.5, 110.0);
            let after = editor.capture_snapshot();
            editor.history.push_change(before, &after);
        }
        assert_eq!(editor.history.undo_len(), MAX_UNDO_HISTORY);

        // Switching clips resets undo/redo history completely.
        editor.open_clip(make_test_clip(PathBuf::from("/tmp/hist_2.mp4"), 30.0), &ctx);
        assert!(!editor.can_undo());
        assert!(!editor.can_redo());
        assert_eq!(editor.history.undo_len(), 0);
        assert_eq!(editor.history.redo_len(), 0);
    }

    #[test]
    fn shortcuts_for_undo_redo_favorite_info_and_text_input_isolation() {
        use crate::ui::theme::apply_cliprs_theme;

        let ctx = Context::default();
        apply_cliprs_theme(&ctx);

        let mut editor = ClipEditor::new();
        let path = PathBuf::from("/tmp/shortcuts_test.mp4");
        editor.open_clip(make_test_clip(path.clone(), 20.0), &ctx);
        editor.snap_in_to_keyframe = false;

        let run_shortcut =
            |editor: &mut ClipEditor, key: Key, mods: egui::Modifiers| -> Vec<EditorEvent> {
                let input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
                    events: vec![
                        egui::Event::Key {
                            key,
                            physical_key: None,
                            pressed: true,
                            repeat: false,
                            modifiers: mods,
                        },
                        egui::Event::Key {
                            key,
                            physical_key: None,
                            pressed: false,
                            repeat: false,
                            modifiers: mods,
                        },
                    ],
                    ..Default::default()
                };
                let mut emitted = Vec::new();
                let mut out = ctx.run_ui(input, |ui| {
                    egui::CentralPanel::default()
                        .frame(Frame::NONE.fill(BG_CANVAS))
                        .show(ui, |ui| {
                            emitted = editor.show(ui, true, None);
                        });
                });
                out.textures_delta.clear();
                emitted
            };

        let primary_mods = egui::Modifiers {
            command: true,
            ctrl: !cfg!(target_os = "macos"),
            mac_cmd: cfg!(target_os = "macos"),
            ..egui::Modifiers::NONE
        };
        let redo_shift_mods = egui::Modifiers {
            shift: true,
            ..primary_mods
        };

        // `I` sets trim_in at 4.0s; Ctrl/Cmd+Z undoes; Ctrl/Cmd+Shift+Z redoes.
        editor.playhead_secs = 4.0;
        let _ = run_shortcut(&mut editor, Key::I, egui::Modifiers::NONE);
        assert!((editor.trim_in_secs - 4.0).abs() < 1e-6);

        let _ = run_shortcut(&mut editor, Key::Z, primary_mods);
        assert!((editor.trim_in_secs - 0.0).abs() < 1e-6);

        let _ = run_shortcut(&mut editor, Key::Z, redo_shift_mods);
        assert!((editor.trim_in_secs - 4.0).abs() < 1e-6);

        #[cfg(not(target_os = "macos"))]
        {
            let _ = run_shortcut(&mut editor, Key::Z, primary_mods);
            assert!((editor.trim_in_secs - 0.0).abs() < 1e-6);
            let _ = run_shortcut(&mut editor, Key::Y, primary_mods);
            assert!((editor.trim_in_secs - 4.0).abs() < 1e-6);
        }

        // `F` toggles favorite.
        let fav_ev = run_shortcut(&mut editor, Key::F, egui::Modifiers::NONE);
        assert!(fav_ev
            .iter()
            .any(|e| matches!(e, EditorEvent::ToggleFavorite(p) if p == &path)));
        assert!(editor.is_current_favorite);

        // `Ctrl+I` / `Cmd+I` emits OpenClipInfo without changing trim_in.
        editor.playhead_secs = 9.0;
        let info_ev = run_shortcut(&mut editor, Key::I, primary_mods);
        assert!(info_ev
            .iter()
            .any(|e| matches!(e, EditorEvent::OpenClipInfo(p) if p == &path)));
        assert!((editor.trim_in_secs - 4.0).abs() < 1e-6);

        // Text input focus (rename modal open) suppresses ALL shortcuts (`F`, `Ctrl+Z`, `Ctrl+I`).
        editor.pending_rename = Some((path.clone(), "typing".to_string()));
        let blocked_f = run_shortcut(&mut editor, Key::F, egui::Modifiers::NONE);
        let blocked_i = run_shortcut(&mut editor, Key::I, primary_mods);
        let _ = run_shortcut(&mut editor, Key::Z, primary_mods);
        assert!(!blocked_f
            .iter()
            .any(|e| matches!(e, EditorEvent::ToggleFavorite(_))));
        assert!(!blocked_i
            .iter()
            .any(|e| matches!(e, EditorEvent::OpenClipInfo(_))));
        assert!((editor.trim_in_secs - 4.0).abs() < 1e-6);
    }

    #[test]
    fn editor_preferences_apply_without_carrying_temp_state_and_debounce_saves() {
        let ctx = Context::default();
        let mut editor = ClipEditor::new();
        let prefs = EditorPreferences {
            compression_preset: EditorCompressionPreset::Target25Mb,
            custom_target_mb: None,
            export_mode: EditorExportMode::Precise,
            keyframe_snapping: false,
            loop_selection: true,
            preview_volume_pct: 65.0,
        };
        editor.apply_preferences(&prefs);
        assert_eq!(editor.compress_preset, EditorCompressionPreset::Target25Mb);
        assert_eq!(editor.export_mode, EditorExportMode::Precise);
        assert!(!editor.snap_in_to_keyframe);
        assert!(editor.loop_selection);
        assert!((editor.master_volume_pct - 65.0).abs() < 1e-6);
        assert!((editor.target_mb - 25.0).abs() < 1e-6);

        // Temporary trim and per-track mutes do NOT carry over across clips, while preferences do.
        editor.open_clip(make_test_clip(PathBuf::from("/tmp/pref_a.mp4"), 30.0), &ctx);
        editor.set_trim_range(5.0, 15.0);
        editor.tracks[0].muted = true;
        editor.open_clip(make_test_clip(PathBuf::from("/tmp/pref_b.mp4"), 40.0), &ctx);
        assert_eq!(editor.trim_in_secs, 0.0);
        assert_eq!(editor.trim_out_secs, 40.0);
        assert!(!editor.tracks[0].muted);
        assert!(editor.loop_selection);
        assert!(!editor.snap_in_to_keyframe);
        assert!((editor.master_volume_pct - 65.0).abs() < 1e-6);

        // Debounce prevents immediate config write on rapid edits.
        editor.master_volume_pct = 80.0;
        editor.mark_preferences_dirty();
        let immediate = editor.poll_background(&ctx);
        assert!(!immediate
            .iter()
            .any(|e| matches!(e, EditorEvent::SaveEditorPreferences(_))));

        // Force flush once debounce window has elapsed.
        editor.prefs_dirty_since =
            Some(Instant::now() - PREF_SAVE_DEBOUNCE - Duration::from_millis(10));
        let flushed = editor.poll_background(&ctx);
        assert!(flushed.iter().any(|e| matches!(
            e,
            EditorEvent::SaveEditorPreferences(p) if (p.preview_volume_pct - 80.0).abs() < 1e-6
        )));
    }

    #[test]
    fn playback_speed_cycles_scales_wall_clock_and_computes_frame_step() {
        assert_eq!(next_playback_speed(1.0), 0.5);
        assert_eq!(next_playback_speed(0.5), 0.25);
        assert_eq!(next_playback_speed(0.25), 2.0);
        assert_eq!(next_playback_speed(2.0), 1.0);
        assert_eq!(format_playback_speed(0.25), "0.25×");
        assert_eq!(format_playback_speed(0.5), "0.5×");
        assert_eq!(format_playback_speed(1.0), "1×");
        assert_eq!(format_playback_speed(2.0), "2×");
        assert!((frame_step_secs(60.0) - (1.0 / 60.0)).abs() < 1e-9);
        assert!((frame_step_secs(0.0) - (1.0 / 60.0)).abs() < 1e-9);

        let ctx = Context::default();
        let mut editor = ClipEditor::new();
        editor.open_clip(make_test_clip(PathBuf::from("/tmp/speed.mp4"), 20.0), &ctx);
        editor.is_playing = true;

        editor.playback_speed = 0.5;
        assert!(!editor.tick_playback(2.0));
        assert!((editor.playhead_secs - 1.0).abs() < 1e-6);

        editor.playback_speed = 2.0;
        assert!(!editor.tick_playback(1.5));
        assert!((editor.playhead_secs - 4.0).abs() < 1e-6);

        // Opening a new clip resets playback speed back to 1.0x cleanly.
        editor.open_clip(make_test_clip(PathBuf::from("/tmp/speed2.mp4"), 10.0), &ctx);
        assert!((editor.playback_speed - 1.0).abs() < 1e-6);
    }
}
