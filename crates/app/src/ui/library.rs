//! Asynchronous clip library scanner, 320px PNG thumbnail cache, filtering/sorting,
//! and responsive 16:9 card grid for `cliprs`.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::UNIX_EPOCH;

use chrono::Local;
use cliprs_common::ClipMetadata;
use cliprs_editor::{extract_thumbnail, probe_clip, ClipProbe};
use crossbeam_channel::{unbounded, Receiver, Sender};
use directories::BaseDirs;
use egui::epaint::RectShape;
use egui::{
    Align, Align2, Color32, ColorImage, Context, CornerRadius, CursorIcon, Frame, Key, Layout,
    Margin, Pos2, Rect, RichText, ScrollArea, Sense, Shadow, Shape, Stroke, StrokeKind,
    TextureHandle, TextureOptions, Ui, UiBuilder, Vec2,
};

use crate::ui::components::{self, Icon};
use crate::ui::theme::{
    font_medium, font_mono, font_regular, font_semibold, format_bytes, format_duration_short,
    text_secondary, ACCENT, BG_CANVAS, BG_INPUT, BG_LETTERBOX, BG_SURFACE, BORDER_SUBTLE,
    CORNER_CARD, CORNER_CONTROL, CORNER_PANEL, DESTRUCTIVE, DESTRUCTIVE_BORDER, DESTRUCTIVE_SOFT,
    OVERLAY_PILL_BG, SPACE_1, SPACE_2, SPACE_3, SPACE_4, SPACE_5, SPACE_6, TEXT_MUTED,
    TEXT_PRIMARY, TEXT_SECONDARY,
};

/// Maximum pixel width for cached library card thumbnails.
pub const THUMBNAIL_MAX_WIDTH: u32 = 320;
/// Maximum number of decoded thumbnail GPU textures kept resident in RAM/VRAM simultaneously.
const MAX_CACHED_THUMB_TEXTURES: usize = 64;

const TOP_BAR_HEIGHT: f32 = 76.0;
const GRID_GAP: f32 = SPACE_4;
const GRID_MIN_CARD_WIDTH: f32 = 264.0;
const CARD_FOOTER_HEIGHT: f32 = 56.0;
const TARGET_THUMB_ASPECT: f32 = 16.0 / 9.0;

/// Sort order options for the clip library grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibrarySort {
    Newest,
    Oldest,
    Largest,
    Longest,
}

impl LibrarySort {
    pub const ALL: [Self; 4] = [Self::Newest, Self::Oldest, Self::Largest, Self::Longest];

    pub fn label(self) -> &'static str {
        match self {
            Self::Newest => "Newest",
            Self::Oldest => "Oldest",
            Self::Largest => "Largest",
            Self::Longest => "Longest",
        }
    }
}

/// Thumbnail loading lifecycle for a single clip card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThumbnailState {
    Pending,
    Ready,
    Failed,
}

/// Indexed clip entry combining filesystem metadata and pure-Rust MP4 probe info.
#[derive(Debug, Clone)]
pub struct LibraryClip {
    pub metadata: ClipMetadata,
    pub probe: ClipProbe,
    pub cache_key: String,
    pub thumbnail_path: PathBuf,
    pub thumbnail_state: ThumbnailState,
}

/// Active background job progress overlays shown on matching cards in the clip library grid.
#[derive(Debug, Clone, Copy, Default)]
pub struct ActiveClipJobs<'a> {
    pub compressing: Option<(&'a Path, f32)>,
    pub uploading: Option<(&'a Path, f32)>,
}

/// User actions emitted from the clip library view to the root application shell.
#[derive(Debug, Clone)]
pub enum LibraryAction {
    ToggleFavorite(PathBuf),
    BulkSetFavorite { paths: Vec<PathBuf>, favorite: bool },
    ShowClipInfo(Box<LibraryClip>),
    OpenInEditor(Box<LibraryClip>),
    CopyToClipboard(PathBuf),
    UploadToNestrip(Box<LibraryClip>),
    OpenFolder(PathBuf),
    QuickCompressDiscord(Box<LibraryClip>),
    RenameClip { old_path: PathBuf, new_stem: String },
    DeleteClip(PathBuf),
    DeleteClips(Vec<PathBuf>),
    OpenClipsFolder,
    Refresh,
}

/// Build a [`components::ClipInfoData`] snapshot reusing an indexed clip's cached probe metadata
/// (avoiding unnecessary re-probing on unchanged files).
pub fn build_clip_info(clip: &LibraryClip, is_favorite: bool) -> components::ClipInfoData {
    let avg_bitrate_bps = if clip.probe.duration_secs.is_finite() && clip.probe.duration_secs > 0.05
    {
        Some(((clip.metadata.size_bytes as f64 * 8.0) / clip.probe.duration_secs).round() as u64)
    } else {
        None
    };
    let recorded_at_label = clip
        .metadata
        .created_at_utc
        .with_timezone(&Local)
        .format("%b %d, %Y %H:%M:%S")
        .to_string();
    let audio_tracks = clip
        .probe
        .audio_tracks
        .iter()
        .map(|t| components::ClipInfoAudioTrack {
            index: t.track_id,
            name: t.label.clone(),
            codec: t.codec.as_str().to_ascii_uppercase(),
            sample_rate_hz: (t.sample_rate > 0).then_some(t.sample_rate),
            channels: (t.channels > 0).then_some(t.channels),
            bitrate_bps: None,
        })
        .collect();
    components::ClipInfoData {
        filename: clip.metadata.filename.clone(),
        game_name: clip.metadata.game_tag.clone(),
        recorded_at_label,
        duration_secs: (clip.probe.duration_secs.is_finite() && clip.probe.duration_secs > 0.0)
            .then_some(clip.probe.duration_secs),
        width: (clip.probe.width > 0).then_some(clip.probe.width),
        height: (clip.probe.height > 0).then_some(clip.probe.height),
        fps: (clip.probe.fps.is_finite() && clip.probe.fps > 0.0).then_some(clip.probe.fps),
        video_codec: Some(clip.probe.video_codec.display_label().to_string()),
        container: components::container_label_for_path(&clip.metadata.path),
        average_bitrate_bps: avg_bitrate_bps,
        file_size_bytes: clip.metadata.size_bytes,
        file_path: clip.metadata.path.clone(),
        is_favorite,
        audio_tracks,
    }
}

/// Enrich a [`components::ClipInfoData`] snapshot with detailed container/track probe results
/// when available (e.g. from `cliprs_editor::probe_clip_details`).
pub fn enrich_clip_info_with_details(
    info: &mut components::ClipInfoData,
    container: &str,
    avg_bitrate_bps: Option<u64>,
    audio_bitrates_bps: &[Option<u64>],
) {
    if !container.trim().is_empty() {
        info.container = Some(container.trim().to_string());
    }
    if avg_bitrate_bps.is_some() {
        info.average_bitrate_bps = avg_bitrate_bps;
    }
    for (track, br) in info.audio_tracks.iter_mut().zip(audio_bitrates_bps.iter()) {
        if br.is_some() {
            track.bitrate_bps = *br;
        }
    }
}

// Cache the probe only, never paths, tags or mutable UI state. An unreadable or
// obsolete entry is a cache miss. Nanosecond timestamps invalidate same-second edits.
fn modified_stamp(meta: &fs::Metadata) -> Option<u64> {
    meta.modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos()
        .try_into()
        .ok()
}

fn index_clip(
    path: &Path,
    meta: &fs::Metadata,
    cache: &Path,
) -> cliprs_common::Result<LibraryClip> {
    let stamp = modified_stamp(meta);
    let key = thumbnail_cache_key(path, meta.len(), stamp.unwrap_or_default());
    let record = cache.join(format!("{key}.probe-v1.json"));
    let cached = stamp
        .and_then(|_| fs::read(&record).ok())
        .and_then(|bytes| serde_json::from_slice::<ClipProbe>(&bytes).ok())
        .filter(|probe| probe.size_bytes == meta.len());
    let probe = if let Some(hit) = cached {
        hit
    } else {
        let fresh = probe_clip(path)?;
        if stamp.is_some() && fresh.size_bytes == meta.len() {
            if let Ok(bytes) = serde_json::to_vec(&fresh) {
                let _ = fs::create_dir_all(cache);
                let _ = fs::write(record, bytes);
            }
        }
        fresh
    };
    let mut metadata = probe.to_clip_metadata(path, infer_game_tag_from_filename(path));
    let thumbnail_path = cache.join(format!("{key}.png"));
    if thumbnail_path.is_file() {
        metadata.thumbnail_path = Some(thumbnail_path.clone());
    }
    Ok(LibraryClip {
        metadata,
        probe,
        cache_key: key,
        thumbnail_path,
        thumbnail_state: ThumbnailState::Pending,
    })
}

enum ScanMessage {
    Saved {
        generation: u64,
        clip: Box<LibraryClip>,
    },
    Started {
        generation: u64,
    },
    ClipFound {
        generation: u64,
        clip: Box<LibraryClip>,
    },
    Finished {
        generation: u64,
        error: Option<String>,
    },
}

struct ThumbJob {
    cache_key: String,
    clip_path: PathBuf,
    thumb_path: PathBuf,
    seek_secs: f64,
    ctx: Context,
}

struct ThumbResult {
    cache_key: String,
    thumb_path: PathBuf,
    image: Option<ColorImage>,
}

enum CardOutcome {
    Action(LibraryAction),
    ToggleSelect { path: PathBuf, range: bool },
    RequestRename(PathBuf, String),
    RequestDelete(PathBuf, String),
}

/// Asynchronous clip library manager and UI state.
pub struct ClipLibrary {
    favorites_only: bool,
    pub(super) pending_trash: Vec<super::PendingTrash>,
    clips: Vec<LibraryClip>,
    textures: HashMap<String, TextureHandle>,
    texture_lru: VecDeque<String>,
    requested_thumbs: HashSet<String>,
    search_query: String,
    focus_search_next_frame: bool,
    selected_tag: Option<String>,
    sort: LibrarySort,
    selected_paths: HashSet<PathBuf>,
    last_selected_path: Option<PathBuf>,
    pending_delete: Option<(PathBuf, String)>,
    pending_bulk_delete: Option<Vec<PathBuf>>,
    pending_rename: Option<(PathBuf, String)>,
    is_scanning: bool,
    last_scan_error: Option<String>,
    scan_generation: Arc<AtomicU64>,
    active_generation: u64,
    stream_during_scan: bool,
    pending_scan_clips: Vec<LibraryClip>,
    scan_tx: Sender<ScanMessage>,
    scan_rx: Receiver<ScanMessage>,
    thumb_job_tx: Option<Sender<ThumbJob>>,
    thumb_res_rx: Receiver<ThumbResult>,
    thumb_worker: Option<JoinHandle<()>>,
    thumb_cache_dir: PathBuf,
}

impl ClipLibrary {
    /// Create a new clip library with its persistent background thumbnail worker.
    pub fn new() -> Self {
        let (scan_tx, scan_rx) = unbounded();
        let (thumb_job_tx, thumb_job_rx) = unbounded::<ThumbJob>();
        let (thumb_res_tx, thumb_res_rx) = unbounded::<ThumbResult>();

        let thumb_cache_dir = default_thumbnail_cache_dir();

        let thumb_worker = thread::Builder::new()
            .name("cliprs-thumbs".to_string())
            .spawn(move || run_thumbnail_worker(thumb_job_rx, thumb_res_tx))
            .ok();

        Self {
            favorites_only: false,
            pending_trash: Vec::new(),
            clips: Vec::new(),
            textures: HashMap::new(),
            texture_lru: VecDeque::new(),
            requested_thumbs: HashSet::new(),
            search_query: String::new(),
            focus_search_next_frame: false,
            selected_tag: None,
            sort: LibrarySort::Newest,
            selected_paths: HashSet::new(),
            last_selected_path: None,
            pending_delete: None,
            pending_bulk_delete: None,
            pending_rename: None,
            is_scanning: false,
            last_scan_error: None,
            scan_generation: Arc::new(AtomicU64::new(0)),
            active_generation: 0,
            stream_during_scan: true,
            pending_scan_clips: Vec::new(),
            scan_tx,
            scan_rx,
            thumb_job_tx: Some(thumb_job_tx),
            thumb_res_rx,
            thumb_worker,
            thumb_cache_dir,
        }
    }

    /// Borrow all currently indexed clips.
    pub fn clips(&self) -> &[LibraryClip] {
        &self.clips
    }

    /// Total number of clips currently indexed in the library.
    pub fn clip_count(&self) -> usize {
        self.clips.len()
    }

    /// Total disk usage in bytes across all currently indexed clips.
    pub fn total_size_bytes(&self) -> u64 {
        self.clips.iter().map(|c| c.metadata.size_bytes).sum()
    }

    /// Focus the library search input on the next frame (triggered by `Cmd/Ctrl+K` or `/`).
    pub fn focus_search(&mut self) {
        self.focus_search_next_frame = true;
    }

    /// Returns `true` when a library modal dialog (delete or rename) is currently open.
    pub fn has_modal_open(&self) -> bool {
        self.pending_delete.is_some()
            || self.pending_bulk_delete.is_some()
            || self.pending_rename.is_some()
    }

    /// Number of currently selected clips in multi-select mode.
    pub fn selected_count(&self) -> usize {
        self.selected_paths.len()
    }

    /// Clear all multi-select state.
    pub fn clear_selection(&mut self) {
        self.selected_paths.clear();
        self.last_selected_path = None;
    }

    /// Toggle or range-select a clip path within the current visible ordering.
    fn apply_selection_click(&mut self, path: PathBuf, range: bool, visible_paths: &[PathBuf]) {
        if range {
            if let Some(anchor) = self.last_selected_path.as_ref() {
                if let (Some(a), Some(b)) = (
                    visible_paths.iter().position(|p| p == anchor),
                    visible_paths.iter().position(|p| p == &path),
                ) {
                    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                    for p in &visible_paths[lo..=hi] {
                        self.selected_paths.insert(p.clone());
                    }
                    self.last_selected_path = Some(path);
                    return;
                }
            }
        }
        if self.selected_paths.remove(&path) {
            if self.selected_paths.is_empty() {
                self.last_selected_path = None;
            }
        } else {
            self.selected_paths.insert(path.clone());
            self.last_selected_path = Some(path);
        }
    }

    /// Clear in-memory thumbnail textures and in-flight flags so missing or cleared thumbnails
    /// regenerate automatically on the next visible frame.
    pub fn invalidate_thumbnails(&mut self) {
        self.textures.clear();
        self.texture_lru.clear();
        self.requested_thumbs.clear();
        for clip in self
            .clips
            .iter_mut()
            .chain(self.pending_scan_clips.iter_mut())
        {
            clip.thumbnail_state = ThumbnailState::Pending;
            clip.metadata.thumbnail_path = None;
        }
    }

    /// Reset thumbnail/probe state and trigger a fresh asynchronous directory scan.
    pub fn rebuild_metadata(&mut self, output_dir: PathBuf, ctx: Context) {
        self.invalidate_thumbnails();
        self.request_scan(output_dir, ctx);
    }

    /// Count how many currently indexed (non-pending-trash) clips are marked as favorites.
    pub fn favorite_count(&self, favorites: &BTreeSet<PathBuf>) -> usize {
        self.clips
            .iter()
            .filter(|c| {
                favorites.contains(&c.metadata.path)
                    && self
                        .pending_trash
                        .iter()
                        .all(|item| item.path != c.metadata.path)
            })
            .count()
    }

    /// Update an indexed clip in place after a safe on-disk rename, preserving its already-loaded
    /// GPU thumbnail texture so the card updates instantaneously without blinking.
    pub fn apply_renamed_clip(&mut self, old_path: &Path, new_path: &Path) -> Option<LibraryClip> {
        let new_filename = new_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())?;
        let new_tag = infer_game_tag_from_filename(new_path);
        let mtime_secs = fs::metadata(new_path)
            .ok()
            .and_then(|m| modified_stamp(&m))
            .unwrap_or_default();
        let mut updated: Option<LibraryClip> = None;
        let mut key_moves: Vec<(String, String)> = Vec::new();

        for clip in self
            .clips
            .iter_mut()
            .chain(self.pending_scan_clips.iter_mut())
        {
            if clip.metadata.path == old_path {
                let old_key = clip.cache_key.clone();
                let new_key = thumbnail_cache_key(new_path, clip.probe.size_bytes, mtime_secs);
                let new_thumb_path = self.thumb_cache_dir.join(format!("{new_key}.png"));
                if clip.thumbnail_path.is_file() && !new_thumb_path.exists() {
                    let _ = fs::rename(&clip.thumbnail_path, &new_thumb_path);
                }

                clip.metadata.id = new_filename.clone();
                clip.metadata.path = new_path.to_path_buf();
                clip.metadata.filename = new_filename.clone();
                clip.metadata.game_tag = new_tag.clone();
                clip.cache_key = new_key.clone();
                clip.thumbnail_path = new_thumb_path.clone();
                if new_thumb_path.is_file() {
                    clip.metadata.thumbnail_path = Some(new_thumb_path);
                }

                key_moves.push((old_key, new_key));
                if updated.is_none() {
                    updated = Some(clip.clone());
                }
            }
        }

        for (old_key, new_key) in key_moves {
            if old_key != new_key {
                if let Some(tex) = self.textures.remove(&old_key) {
                    self.textures.insert(new_key.clone(), tex);
                }
                // The worker still reports the old key. Allow a fresh request after rename.
                self.requested_thumbs.remove(&old_key);
                let _ = fs::rename(
                    self.thumb_cache_dir
                        .join(format!("{old_key}.probe-v1.json")),
                    self.thumb_cache_dir
                        .join(format!("{new_key}.probe-v1.json")),
                );
            }
        }

        if self
            .pending_rename
            .as_ref()
            .is_some_and(|(p, _)| p == old_path)
        {
            self.pending_rename = None;
        }
        if self
            .pending_delete
            .as_ref()
            .is_some_and(|(p, _)| p == old_path)
        {
            self.pending_delete = None;
        }
        if self.selected_paths.remove(old_path) {
            self.selected_paths.insert(new_path.to_path_buf());
        }
        if self
            .last_selected_path
            .as_deref()
            .is_some_and(|p| p == old_path)
        {
            self.last_selected_path = Some(new_path.to_path_buf());
        }

        self.prune_selected_tag();
        updated
    }

    /// Lookup a clip by exact filesystem path.
    pub fn find_by_path(&self, path: &Path) -> Option<&LibraryClip> {
        self.clips.iter().find(|c| c.metadata.path == path)
    }

    /// Return the newest clip in the library (if any).
    pub fn latest_clip(&self) -> Option<&LibraryClip> {
        self.clips.iter().max_by_key(|c| c.metadata.created_at_utc)
    }

    /// Remove a clip matching `path` from the library, drop its cached thumbnail texture if unused,
    /// and clear any matching pending delete confirmation state.
    pub fn remove_clip_by_path(&mut self, path: &Path) {
        let mut removed_keys: Vec<String> = Vec::new();
        self.clips.retain(|clip| {
            if clip.metadata.path == path {
                removed_keys.push(clip.cache_key.clone());
                false
            } else {
                true
            }
        });
        self.pending_scan_clips.retain(|clip| {
            if clip.metadata.path == path {
                removed_keys.push(clip.cache_key.clone());
                false
            } else {
                true
            }
        });

        for key in removed_keys {
            let still_referenced = self.clips.iter().any(|c| c.cache_key == key)
                || self.pending_scan_clips.iter().any(|c| c.cache_key == key);
            if !still_referenced {
                self.textures.remove(&key);
                self.requested_thumbs.remove(&key);
                let _ = fs::remove_file(self.thumb_cache_dir.join(format!("{key}.probe-v1.json")));
            }
        }

        if self
            .pending_delete
            .as_ref()
            .is_some_and(|(pending_path, _)| pending_path == path)
        {
            self.pending_delete = None;
        }
        self.selected_paths.remove(path);
        if self
            .last_selected_path
            .as_deref()
            .is_some_and(|p| p == path)
        {
            self.last_selected_path = None;
        }
        if let Some(ref mut bulk) = self.pending_bulk_delete {
            bulk.retain(|p| p != path);
            if bulk.is_empty() {
                self.pending_bulk_delete = None;
            }
        }
        if self
            .pending_rename
            .as_ref()
            .is_some_and(|(pending_path, _)| pending_path == path)
        {
            self.pending_rename = None;
        }

        self.prune_selected_tag();
    }

    /// Index a newly exported replay without walking the clips directory.
    pub fn index_saved(&mut self, path: PathBuf, output_dir: &Path, ctx: Context) {
        if path.parent() != Some(output_dir) {
            return;
        }
        let generation = self.active_generation;
        let tx = self.scan_tx.clone();
        let cache = self.thumb_cache_dir.clone();
        let _ = thread::Builder::new()
            .name("cliprs-index-save".into())
            .spawn(move || {
                match fs::metadata(&path)
                    .map_err(cliprs_common::ClipError::from)
                    .and_then(|meta| index_clip(&path, &meta, &cache))
                {
                    Ok(clip) => {
                        let _ = tx.send(ScanMessage::Saved {
                            generation,
                            clip: Box::new(clip),
                        });
                    }
                    Err(err) => tracing::warn!(%err,"Could not index saved clip"),
                }
                ctx.request_repaint();
            });
    }

    pub fn request_scan(&mut self, output_dir: PathBuf, ctx: Context) {
        let next_gen = self.scan_generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.active_generation = next_gen;
        self.is_scanning = true;
        self.last_scan_error = None;
        self.pending_scan_clips.clear();

        let latest_gen = Arc::clone(&self.scan_generation);
        let scan_tx = self.scan_tx.clone();
        let thumb_cache_dir = self.thumb_cache_dir.clone();

        let _ = thread::Builder::new()
            .name("cliprs-scanner".to_string())
            .spawn(move || {
                let _ = scan_tx.send(ScanMessage::Started {
                    generation: next_gen,
                });

                if !output_dir.exists() {
                    let _ = scan_tx.send(ScanMessage::Finished {
                        generation: next_gen,
                        error: None,
                    });
                    ctx.request_repaint();
                    return;
                }

                let entries = match fs::read_dir(&output_dir) {
                    Ok(rd) => rd,
                    Err(err) => {
                        let _ = scan_tx.send(ScanMessage::Finished {
                            generation: next_gen,
                            error: Some(format!(
                                "Failed to read clips folder '{}': {err}",
                                output_dir.display()
                            )),
                        });
                        ctx.request_repaint();
                        return;
                    }
                };

                let mut files: Vec<_> = entries
                    .flatten()
                    .filter_map(|entry| {
                        let path = entry.path();
                        if !indexable_name(&path) {
                            return None;
                        }
                        let meta = entry.metadata().ok()?;
                        meta.is_file().then_some((path, meta))
                    })
                    .collect();
                files.sort_unstable_by(|(a, ma), (b, mb)| {
                    mb.modified()
                        .ok()
                        .cmp(&ma.modified().ok())
                        .then_with(|| b.cmp(a))
                });
                for (path, meta) in files {
                    if latest_gen.load(Ordering::Acquire) != next_gen {
                        return;
                    }
                    match index_clip(&path, &meta, &thumb_cache_dir) {
                        Ok(clip) => {
                            if scan_tx
                                .send(ScanMessage::ClipFound {
                                    generation: next_gen,
                                    clip: Box::new(clip),
                                })
                                .is_err()
                            {
                                return;
                            }
                            ctx.request_repaint();
                        }
                        Err(err) => {
                            tracing::debug!(
                                path = %path.display(),
                                error = %err,
                                "skipping non-playable or partial MP4 during library scan"
                            );
                        }
                    }
                }

                let _ = scan_tx.send(ScanMessage::Finished {
                    generation: next_gen,
                    error: None,
                });
                ctx.request_repaint();
            });
    }

    /// Poll background scan and thumbnail worker queues without blocking.
    pub fn poll_background(&mut self, ctx: &Context) {
        while let Ok(msg) = self.scan_rx.try_recv() {
            match msg {
                ScanMessage::Saved { generation, clip } => {
                    if generation != self.active_generation || !clip.metadata.path.is_file() {
                        continue;
                    }
                    self.clips.retain(|c| c.metadata.path != clip.metadata.path);
                    self.clips.push(*clip.clone());
                    if self.is_scanning {
                        self.pending_scan_clips
                            .retain(|c| c.metadata.path != clip.metadata.path);
                        self.pending_scan_clips.push(*clip);
                    }
                }
                ScanMessage::Started { generation } => {
                    if generation == self.active_generation {
                        self.stream_during_scan = self.clips.is_empty();
                    }
                }
                ScanMessage::ClipFound {
                    generation,
                    mut clip,
                } => {
                    if generation != self.active_generation {
                        continue;
                    }
                    if self.textures.contains_key(&clip.cache_key) {
                        clip.thumbnail_state = ThumbnailState::Ready;
                    }
                    if self.stream_during_scan {
                        self.pending_scan_clips.push(*clip.clone());
                        self.clips.push(*clip);
                    } else {
                        self.pending_scan_clips.push(*clip);
                    }
                }
                ScanMessage::Finished { generation, error } => {
                    if generation != self.active_generation {
                        continue;
                    }
                    self.is_scanning = false;
                    self.last_scan_error = error;
                    let mut seen = HashSet::new();
                    self.pending_scan_clips
                        .retain(|c| seen.insert(c.metadata.path.clone()));
                    self.clips = std::mem::take(&mut self.pending_scan_clips);

                    // Drop orphaned textures for deleted/replaced clips to keep RAM lean.
                    let valid_keys: HashSet<&str> =
                        self.clips.iter().map(|c| c.cache_key.as_str()).collect();
                    self.textures.retain(|k, _| valid_keys.contains(k.as_str()));
                    self.texture_lru.retain(|k| valid_keys.contains(k.as_str()));
                    self.requested_thumbs
                        .retain(|k| valid_keys.contains(k.as_str()));

                    if self
                        .pending_delete
                        .as_ref()
                        .is_some_and(|(pending_path, _)| {
                            !self.clips.iter().any(|c| c.metadata.path == *pending_path)
                        })
                    {
                        self.pending_delete = None;
                    }

                    self.prune_selected_tag();
                }
            }
        }

        while let Ok(res) = self.thumb_res_rx.try_recv() {
            // Always clear in-flight tracking on completion so failed thumbnails retry on Refresh
            // (ready thumbnails remain guarded by `self.textures.contains_key`).
            self.requested_thumbs.remove(&res.cache_key);
            match res.image {
                Some(color_img) => {
                    let handle = ctx.load_texture(
                        format!("clip-thumb-{}", res.cache_key),
                        color_img,
                        TextureOptions::LINEAR,
                    );
                    self.textures.insert(res.cache_key.clone(), handle);
                    touch_lru(&mut self.texture_lru, &res.cache_key);
                    evict_lru_textures(
                        &mut self.textures,
                        &mut self.texture_lru,
                        MAX_CACHED_THUMB_TEXTURES,
                    );
                    for clip in self
                        .clips
                        .iter_mut()
                        .chain(self.pending_scan_clips.iter_mut())
                    {
                        if clip.cache_key == res.cache_key {
                            clip.thumbnail_state = ThumbnailState::Ready;
                            clip.metadata.thumbnail_path = Some(res.thumb_path.clone());
                        }
                    }
                }
                None => {
                    for clip in self
                        .clips
                        .iter_mut()
                        .chain(self.pending_scan_clips.iter_mut())
                    {
                        if clip.cache_key == res.cache_key {
                            clip.thumbnail_state = ThumbnailState::Failed;
                        }
                    }
                }
            }
        }
    }

    fn prune_selected_tag(&mut self) {
        if let Some(ref tag) = self.selected_tag {
            let exists = self.clips.iter().any(|c| {
                c.metadata
                    .game_tag
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case(tag))
            });
            if !exists {
                self.selected_tag = None;
            }
        }
    }

    fn enqueue_thumbnail(&mut self, idx: usize, ctx: &Context) {
        let clip = &self.clips[idx];
        if clip.thumbnail_state == ThumbnailState::Failed
            || self.requested_thumbs.contains(&clip.cache_key)
            || self.textures.contains_key(&clip.cache_key)
        {
            return;
        }
        let Some(ref tx) = self.thumb_job_tx else {
            return;
        };
        let seek_secs = if clip.probe.duration_secs > 1.5 {
            (clip.probe.duration_secs * 0.2).min(1.0)
        } else {
            0.0
        };
        self.requested_thumbs.insert(clip.cache_key.clone());
        let _ = tx.send(ThumbJob {
            cache_key: clip.cache_key.clone(),
            clip_path: clip.metadata.path.clone(),
            thumb_path: clip.thumbnail_path.clone(),
            seek_secs,
            ctx: ctx.clone(),
        });
    }

    /// Render the clip library top bar, game filter, responsive 16:9 card grid,
    /// empty states, and delete/rename modals.
    pub fn show(
        &mut self,
        ui: &mut Ui,
        save_hotkey: &str,
        output_dir: &Path,
        favorites: &BTreeSet<PathBuf>,
        active_jobs: ActiveClipJobs<'_>,
    ) -> Option<LibraryAction> {
        let mut action: Option<LibraryAction> = None;
        let modal_open = self.has_modal_open();

        // Escape clears active multi-selection when no modal or text field owns focus.
        if !modal_open
            && !self.selected_paths.is_empty()
            && !ui.ctx().egui_wants_keyboard_input()
            && ui.input(|i| i.key_pressed(Key::Escape))
        {
            self.clear_selection();
        }

        // Prune selected paths that are no longer in the indexed library or are pending trash.
        if !self.selected_paths.is_empty() {
            let valid: HashSet<&Path> = self
                .clips
                .iter()
                .map(|c| c.metadata.path.as_path())
                .filter(|p| self.pending_trash.iter().all(|t| t.path.as_path() != *p))
                .collect();
            self.selected_paths.retain(|p| valid.contains(p.as_path()));
            if self.selected_paths.is_empty() {
                self.last_selected_path = None;
            }
        }

        ui.spacing_mut().item_spacing = Vec2::ZERO;

        if let Some(bar_action) = self.render_top_bar(ui, favorites) {
            action = Some(bar_action);
        }

        // Optional scan error banner
        if let Some(ref err) = self.last_scan_error {
            Frame::NONE
                .inner_margin(Margin {
                    left: SPACE_6 as i8,
                    right: SPACE_6 as i8,
                    top: SPACE_3 as i8,
                    bottom: 0,
                })
                .show(ui, |ui| {
                    Frame::NONE
                        .fill(DESTRUCTIVE_SOFT)
                        .stroke(Stroke::new(1.0, DESTRUCTIVE_BORDER))
                        .corner_radius(CORNER_CONTROL)
                        .inner_margin(Margin::symmetric(SPACE_3 as i8, SPACE_2 as i8))
                        .shadow(Shadow::NONE)
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = SPACE_2;
                                components::icon_widget(ui, Icon::AlertCircle, 15.0, DESTRUCTIVE);
                                ui.label(
                                    RichText::new(err)
                                        .font(font_regular(12.5))
                                        .color(TEXT_PRIMARY),
                                );
                            });
                        });
                });
        }

        if self.clips.is_empty() && !self.is_scanning {
            if let Some(empty_action) = render_empty_library_state(ui, save_hotkey, output_dir) {
                action = Some(empty_action);
            }
        } else if self.clips.is_empty() && self.is_scanning {
            render_scanning_library_state(ui);
        } else {
            let mut visible_indices = filter_and_sort_clips(
                &self.clips,
                &self.search_query,
                self.selected_tag.as_deref(),
                self.sort,
            );

            visible_indices.retain(|&i| {
                let path = &self.clips[i].metadata.path;
                (!self.favorites_only || favorites.contains(path))
                    && self.pending_trash.iter().all(|item| &item.path != path)
            });
            if visible_indices.is_empty() {
                if render_filtered_empty_state(ui) {
                    self.favorites_only = false;
                    self.search_query.clear();
                    self.selected_tag = None;
                }
            } else {
                let grid_top_margin = SPACE_1;
                let mut delete_request: Option<(PathBuf, String)> = None;
                let mut rename_request: Option<(PathBuf, String)> = None;
                let mut select_request: Option<(PathBuf, bool)> = None;
                let visible_paths: Vec<PathBuf> = visible_indices
                    .iter()
                    .map(|&i| self.clips[i].metadata.path.clone())
                    .collect();
                let any_selected = !self.selected_paths.is_empty();
                let bulk_bar_height = if any_selected { 56.0 } else { 0.0 };
                let scroll_max_h = (ui.available_height() - bulk_bar_height).max(120.0);

                ScrollArea::vertical()
                    .id_salt("clip_library_grid_scroll")
                    .max_height(scroll_max_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        Frame::NONE
                            .inner_margin(Margin {
                                left: SPACE_6 as i8,
                                right: SPACE_6 as i8,
                                top: grid_top_margin as i8,
                                bottom: SPACE_6 as i8,
                            })
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing = Vec2::ZERO;
                                let avail_width = (ui.available_width() - 1.0).max(1.0);
                                let (cols, card_width) = compute_grid_layout(avail_width);

                                for (row_idx, row_indices) in
                                    visible_indices.chunks(cols).enumerate()
                                {
                                    if row_idx > 0 {
                                        ui.add_space(GRID_GAP);
                                    }
                                    ui.horizontal_top(|ui| {
                                        ui.spacing_mut().item_spacing = Vec2::new(GRID_GAP, 0.0);
                                        for &clip_idx in row_indices {
                                            let card = Rect::from_min_size(
                                                ui.next_widget_position(),
                                                Vec2::new(
                                                    card_width,
                                                    card_width / TARGET_THUMB_ASPECT
                                                        + CARD_FOOTER_HEIGHT,
                                                ),
                                            );
                                            if ui.is_rect_visible(card) {
                                                self.enqueue_thumbnail(clip_idx, ui.ctx());
                                            }
                                            let clip = &self.clips[clip_idx];
                                            let texture = self.textures.get(&clip.cache_key);
                                            if texture.is_some() {
                                                touch_lru(&mut self.texture_lru, &clip.cache_key);
                                            }
                                            let compress_progress = active_jobs
                                                .compressing
                                                .filter(|(p, _)| *p == clip.metadata.path.as_path())
                                                .map(|(_, prog)| prog);
                                            let upload_progress = active_jobs
                                                .uploading
                                                .filter(|(p, _)| *p == clip.metadata.path.as_path())
                                                .map(|(_, prog)| prog);

                                            ui.allocate_ui_with_layout(
                                                Vec2::new(card_width, 0.0),
                                                Layout::top_down(Align::Min),
                                                |ui| {
                                                    ui.set_width(card_width);
                                                    ui.set_max_width(card_width);
                                                    if let Some(outcome) = render_clip_card(
                                                        ui,
                                                        clip,
                                                        texture,
                                                        card_width,
                                                        (compress_progress, upload_progress),
                                                        favorites.contains(&clip.metadata.path),
                                                        self.selected_paths
                                                            .contains(&clip.metadata.path),
                                                        any_selected,
                                                        modal_open,
                                                    ) {
                                                        match outcome {
                                                            CardOutcome::Action(a) => {
                                                                action = Some(a);
                                                            }
                                                            CardOutcome::ToggleSelect {
                                                                path,
                                                                range,
                                                            } => {
                                                                select_request =
                                                                    Some((path, range));
                                                            }
                                                            CardOutcome::RequestRename(
                                                                path,
                                                                stem,
                                                            ) => {
                                                                rename_request = Some((path, stem));
                                                            }
                                                            CardOutcome::RequestDelete(
                                                                path,
                                                                title,
                                                            ) => {
                                                                delete_request =
                                                                    Some((path, title));
                                                            }
                                                        }
                                                    }
                                                },
                                            );
                                        }
                                    });
                                }
                            });
                    });

                if let Some((path, range)) = select_request {
                    self.apply_selection_click(path, range, &visible_paths);
                }
                if let Some(req) = delete_request {
                    self.pending_delete = Some(req);
                }
                if let Some(req) = rename_request {
                    self.pending_rename = Some(req);
                }

                // Floating/sticky bottom bulk selection bar when one or more clips are selected.
                if !self.selected_paths.is_empty() {
                    if let Some(bulk_action) =
                        self.render_bulk_action_bar(ui, &visible_paths, favorites)
                    {
                        action = Some(bulk_action);
                    }
                }
            }
        }

        // 4. Delete Confirmation Modal (single)
        if let Some((path, filename)) = self.pending_delete.clone() {
            let is_favorite = favorites.contains(&path);
            match components::confirm_delete_modal_with_favorite(ui.ctx(), &filename, is_favorite) {
                Some(true) => {
                    self.pending_delete = None;
                    action = Some(LibraryAction::DeleteClip(path));
                }
                Some(false) => {
                    self.pending_delete = None;
                }
                None => {}
            }
        }

        // 4b. Bulk Delete Confirmation Modal
        if let Some(paths) = self.pending_bulk_delete.clone() {
            let fav_in_sel = paths.iter().filter(|p| favorites.contains(*p)).count();
            let total_bytes: u64 = self
                .clips
                .iter()
                .filter(|c| paths.contains(&c.metadata.path))
                .map(|c| c.metadata.size_bytes)
                .sum();
            let summary = format!(
                "{} clips ({}){}",
                paths.len(),
                format_bytes(total_bytes),
                if fav_in_sel > 0 {
                    format!(" — includes {fav_in_sel} favorite")
                } else {
                    String::new()
                }
            );
            match components::confirm_delete_modal_with_favorite(ui.ctx(), &summary, fav_in_sel > 0)
            {
                Some(true) => {
                    self.pending_bulk_delete = None;
                    self.clear_selection();
                    action = Some(LibraryAction::DeleteClips(paths));
                }
                Some(false) => {
                    self.pending_bulk_delete = None;
                }
                None => {}
            }
        }

        // 5. Rename Clip Modal
        if let Some((old_path, mut stem)) = self.pending_rename.take() {
            let validation_err = crate::ui::sanitize_clip_rename_stem(&stem).err();
            match components::rename_clip_modal(ui.ctx(), &mut stem, validation_err.as_deref()) {
                Some(true) => {
                    action = Some(LibraryAction::RenameClip {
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

        action
    }

    fn render_top_bar(
        &mut self,
        ui: &mut Ui,
        favorites: &BTreeSet<PathBuf>,
    ) -> Option<LibraryAction> {
        let mut action = None;
        let fav_count = self.favorite_count(favorites);
        Frame::NONE
            .inner_margin(Margin::symmetric(24, 0))
            .show(ui, |ui| {
                ui.allocate_ui_with_layout(
                    Vec2::new(ui.available_width(), TOP_BAR_HEIGHT),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = SPACE_2;
                        if !self.clips.is_empty() {
                            ui.label(RichText::new("Clips").font(font_semibold(22.0)));
                            ui.add_space(SPACE_1);
                            if ui.available_width() > 900.0 {
                                ui.label(text_secondary(format_library_stats(
                                    self.clips.len(),
                                    self.total_size_bytes(),
                                )));
                            }
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if !self.clips.is_empty()
                                && components::icon_button(
                                    ui,
                                    Icon::Folder,
                                    "Open clips folder",
                                    false,
                                    false,
                                )
                                .clicked()
                            {
                                action = Some(LibraryAction::OpenClipsFolder);
                            }
                            if ui
                                .add_enabled_ui(!self.is_scanning, |ui| {
                                    components::icon_button(
                                        ui,
                                        Icon::Refresh,
                                        "Refresh library",
                                        false,
                                        false,
                                    )
                                })
                                .inner
                                .clicked()
                            {
                                action = Some(LibraryAction::Refresh);
                            }
                            if self.clips.is_empty() {
                                self.focus_search_next_frame = false;
                                return;
                            }
                            let fav_label = format_favorites_filter_label(fav_count);
                            let fav_btn_text = if self.favorites_only {
                                RichText::new(fav_label)
                                    .font(font_medium(12.5))
                                    .color(ACCENT)
                            } else {
                                RichText::new(fav_label)
                                    .font(font_medium(12.5))
                                    .color(TEXT_SECONDARY)
                            };
                            let fav_resp = ui
                                .add(
                                    egui::Button::new(fav_btn_text)
                                        .selected(self.favorites_only)
                                        .corner_radius(CORNER_CONTROL),
                                )
                                .on_hover_text(if self.favorites_only {
                                    "Show all clips"
                                } else {
                                    "Show favorite clips only"
                                })
                                .on_hover_cursor(CursorIcon::PointingHand);
                            if fav_resp.clicked() {
                                self.favorites_only = !self.favorites_only;
                            }
                            let sorts =
                                LibrarySort::ALL.map(|sort| (sort, sort.label().to_owned()));
                            let label = self.sort.label();
                            components::dropdown_select(
                                ui,
                                "library_sort_dropdown",
                                &mut self.sort,
                                label,
                                &sorts,
                                108.0,
                            );
                            let tags = available_game_tags(&self.clips);
                            if !tags.is_empty() {
                                let mut games = vec![(None, "All games".to_owned())];
                                games.extend(tags.into_iter().map(|tag| (Some(tag.clone()), tag)));
                                let label = self
                                    .selected_tag
                                    .as_deref()
                                    .unwrap_or("All games")
                                    .to_owned();
                                components::dropdown_select(
                                    ui,
                                    "library_games",
                                    &mut self.selected_tag,
                                    &label,
                                    &games,
                                    148.0,
                                );
                            }
                            let width = ui.available_width().clamp(120.0, 260.0);
                            let search = components::search_input(
                                ui,
                                &mut self.search_query,
                                "Search clips or games",
                                width,
                            );
                            if self.focus_search_next_frame {
                                search.request_focus();
                                self.focus_search_next_frame = false;
                            }
                        });
                    },
                );
            });
        action
    }

    fn render_bulk_action_bar(
        &mut self,
        ui: &mut Ui,
        visible_paths: &[PathBuf],
        favorites: &BTreeSet<PathBuf>,
    ) -> Option<LibraryAction> {
        let mut action = None;
        let selected_count = self.selected_paths.len();
        let selected_bytes: u64 = self
            .clips
            .iter()
            .filter(|c| self.selected_paths.contains(&c.metadata.path))
            .map(|c| c.metadata.size_bytes)
            .sum();
        let all_favorites = self.selected_paths.iter().all(|p| favorites.contains(p));
        let all_visible_selected = !visible_paths.is_empty()
            && visible_paths
                .iter()
                .all(|p| self.selected_paths.contains(p));

        Frame::NONE
            .fill(BG_SURFACE)
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .corner_radius(CORNER_PANEL)
            .inner_margin(Margin::symmetric(16, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = SPACE_2;
                    let clip_word = if selected_count == 1 { "clip" } else { "clips" };
                    ui.label(
                        RichText::new(format!(
                            "{selected_count} {clip_word} selected · {}",
                            format_bytes(selected_bytes)
                        ))
                        .font(font_medium(13.0))
                        .color(TEXT_PRIMARY),
                    );

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = SPACE_2;
                        if components::ghost_button(ui, None, "Clear")
                            .on_hover_text("Clear selection (Esc)")
                            .clicked()
                        {
                            self.clear_selection();
                        }

                        let del_resp = ui
                            .add(
                                egui::Button::new(
                                    RichText::new("Delete")
                                        .font(font_medium(12.5))
                                        .color(DESTRUCTIVE),
                                )
                                .fill(DESTRUCTIVE_SOFT)
                                .stroke(Stroke::new(1.0, DESTRUCTIVE_BORDER))
                                .corner_radius(CORNER_CONTROL),
                            )
                            .on_hover_text("Delete all selected clips")
                            .on_hover_cursor(CursorIcon::PointingHand);
                        if del_resp.clicked() {
                            let mut paths: Vec<PathBuf> =
                                self.selected_paths.iter().cloned().collect();
                            paths.sort();
                            self.pending_bulk_delete = Some(paths);
                        }

                        let fav_label = if all_favorites {
                            "Unfavorite"
                        } else {
                            "Favorite"
                        };
                        if components::secondary_button(ui, Some(Icon::Star), fav_label)
                            .on_hover_text(if all_favorites {
                                "Remove all selected clips from favorites"
                            } else {
                                "Add all selected clips to favorites"
                            })
                            .clicked()
                        {
                            let mut paths: Vec<PathBuf> =
                                self.selected_paths.iter().cloned().collect();
                            paths.sort();
                            action = Some(LibraryAction::BulkSetFavorite {
                                paths,
                                favorite: !all_favorites,
                            });
                        }

                        let sel_all_label = if all_visible_selected {
                            "Deselect all"
                        } else {
                            "Select all"
                        };
                        if components::ghost_button(ui, None, sel_all_label)
                            .on_hover_text(if all_visible_selected {
                                "Clear current selection"
                            } else {
                                "Select all visible clips"
                            })
                            .clicked()
                        {
                            if all_visible_selected {
                                self.clear_selection();
                            } else {
                                for p in visible_paths {
                                    self.selected_paths.insert(p.clone());
                                }
                                self.last_selected_path = visible_paths.last().cloned();
                            }
                        }
                    });
                });
            });
        action
    }
}

impl Default for ClipLibrary {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ClipLibrary {
    fn drop(&mut self) {
        self.thumb_job_tx.take();
        if let Some(handle) = self.thumb_worker.take() {
            let _ = handle.join();
        }
    }
}

/// Compute `(columns, card_width)` for a responsive 16:9 grid without horizontal overflow.
pub fn compute_grid_layout(available_width: f32) -> (usize, f32) {
    let avail = available_width.max(GRID_MIN_CARD_WIDTH);
    let cols = ((avail + GRID_GAP) / (GRID_MIN_CARD_WIDTH + GRID_GAP))
        .floor()
        .clamp(1.0, 6.0) as usize;
    let total_gaps = GRID_GAP * cols.saturating_sub(1) as f32;
    let card_width = ((avail - total_gaps) / cols as f32).floor().max(1.0);
    (cols, card_width)
}

fn render_empty_library_state(
    ui: &mut Ui,
    save_hotkey: &str,
    output_dir: &Path,
) -> Option<LibraryAction> {
    ui.add_space(((ui.available_height() - 212.0) * 0.42).max(12.0));
    ui.vertical_centered(|ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        components::icon_widget(ui, Icon::Film, 32.0, TEXT_MUTED);
        ui.add_space(SPACE_4);
        ui.label(RichText::new("Save your first clip").font(font_semibold(22.0)));
        ui.add_space(SPACE_2);
        let hint = if save_hotkey.is_empty() {
            "Use Save clip to keep your latest replay.".to_owned()
        } else {
            format!("Press {save_hotkey} to save your latest replay.")
        };
        ui.label(
            RichText::new(hint)
                .font(font_regular(14.0))
                .color(TEXT_SECONDARY),
        );
        ui.add_space(SPACE_5);
        components::secondary_button(ui, Some(Icon::Folder), "Open clips folder")
            .on_hover_text(output_dir.display().to_string())
            .clicked()
            .then_some(LibraryAction::OpenClipsFolder)
    })
    .inner
}

/// Format compact library count & total disk usage (e.g. `"3 clips · 4.6 MB"`).
pub fn format_library_stats(clip_count: usize, total_bytes: u64) -> String {
    let word = if clip_count == 1 { "clip" } else { "clips" };
    format!("{clip_count} {word} · {}", format_bytes(total_bytes))
}

/// Format the Library favorites filter button label with live favorite count.
pub fn format_favorites_filter_label(favorite_count: usize) -> String {
    if favorite_count > 0 {
        format!("Favorites ({favorite_count})")
    } else {
        "Favorites".to_string()
    }
}

/// Fixed hit-target rectangle for the favorite star button in the top-right corner of a thumbnail.
fn favorite_star_rect(thumb_rect: Rect) -> Rect {
    Align2::RIGHT_TOP.anchor_size(
        Pos2::new(thumb_rect.right() - SPACE_2, thumb_rect.top() + SPACE_2),
        Vec2::splat(26.0),
    )
}

/// Fixed hit-target rectangle for the multi-select checkbox immediately left of the favorite star.
fn select_checkbox_rect(thumb_rect: Rect) -> Rect {
    let star = favorite_star_rect(thumb_rect);
    Align2::RIGHT_TOP.anchor_size(
        Pos2::new(star.left() - SPACE_1, star.top()),
        Vec2::splat(26.0),
    )
}

fn render_scanning_library_state(ui: &mut Ui) {
    ui.add_space((ui.available_height() - 60.0).max(0.0) * 0.42);
    ui.vertical_centered(|ui| {
        ui.spinner();
        ui.add_space(SPACE_3);
        ui.label(text_secondary("Scanning clips…"));
    });
}

fn render_filtered_empty_state(ui: &mut Ui) -> bool {
    ui.add_space((ui.available_height() - 136.0).max(0.0) * 0.42);
    ui.vertical_centered(|ui| {
        components::icon_widget(ui, Icon::Search, 32.0, TEXT_SECONDARY);
        ui.add_space(SPACE_4);
        ui.label(RichText::new("No matching clips").font(font_semibold(20.0)));
        ui.add_space(SPACE_4);
        components::secondary_button(ui, None, "Clear filters").clicked()
    })
    .inner
}

#[allow(clippy::too_many_arguments)]
fn render_clip_card(
    ui: &mut Ui,
    clip: &LibraryClip,
    texture: Option<&TextureHandle>,
    card_width: f32,
    (compress_progress, upload_progress): (Option<f32>, Option<f32>),
    favorite: bool,
    selected: bool,
    any_selected: bool,
    modal_open: bool,
) -> Option<CardOutcome> {
    let thumb_height = (card_width / TARGET_THUMB_ASPECT).round();
    let card_size = Vec2::new(card_width, thumb_height + CARD_FOOTER_HEIGHT);
    let (card_rect, _) = ui.allocate_exact_size(card_size, Sense::hover());

    if !ui.is_rect_visible(card_rect) {
        return None;
    }

    let card_id = ui.make_persistent_id(("clip_card", &clip.cache_key));
    let card_resp = ui.interact(card_rect, card_id, Sense::click());
    let card_hovered = !modal_open && ui.rect_contains_pointer(card_rect);
    let hover_t = ui
        .ctx()
        .animate_bool_responsive(card_id.with("hover"), card_hovered);

    if card_hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }

    let thumb_rect = Rect::from_min_size(card_rect.min, Vec2::new(card_width, thumb_height));
    let top_radius = CORNER_CARD;
    {
        let thumb_painter = ui.painter_at(thumb_rect);
        if let Some(tex) = texture {
            let uv = compute_cover_uv(tex.resolution(), TARGET_THUMB_ASPECT);
            thumb_painter.add(Shape::Rect(
                RectShape::filled(thumb_rect, top_radius, Color32::WHITE)
                    .with_texture(tex.id(), uv),
            ));
        } else {
            thumb_painter.rect_filled(thumb_rect, top_radius, BG_INPUT);
            let icon_col = match clip.thumbnail_state {
                ThumbnailState::Failed => TEXT_MUTED.gamma_multiply(0.40),
                ThumbnailState::Pending | ThumbnailState::Ready => TEXT_MUTED.gamma_multiply(0.58),
            };
            components::paint_icon(
                &thumb_painter,
                Rect::from_center_size(thumb_rect.center(), Vec2::splat(24.0)),
                Icon::Film,
                icon_col,
                1.55,
            );
        }

        // Crisp 1px inset pure-white 10% image outline
        components::paint_image_outline(&thumb_painter, thumb_rect, top_radius);

        let job_overlay = upload_progress
            .map(|p| ("Uploading", p))
            .or_else(|| compress_progress.map(|p| ("Compressing", p)));

        let bottom_pill_y =
            thumb_rect.bottom() - SPACE_2 - if job_overlay.is_some() { 3.0 } else { 0.0 };

        // Bottom-right tabular mono duration pill
        let dur_text = format_duration_short(clip.probe.duration_secs);
        components::overlay_pill(
            &thumb_painter,
            Pos2::new(thumb_rect.right() - SPACE_2, bottom_pill_y),
            Align2::RIGHT_BOTTOM,
            &dur_text,
            font_mono(11.0),
            TEXT_PRIMARY,
            OVERLAY_PILL_BG,
        );

        // Top-left codec · resolution · fps pill (e.g. `AV1 · 1080p60`).
        if clip.probe.height > 0 {
            let fps = clip.probe.fps.round().clamp(1.0, 240.0) as u32;
            let codec_label = match clip.probe.video_codec {
                cliprs_common::VideoCodec::Av1 => "AV1",
                cliprs_common::VideoCodec::Hevc => "HEVC",
                cliprs_common::VideoCodec::H264 => "H.264",
            };
            let spec_label = format!("{codec_label} · {}p{fps}", clip.probe.height);
            components::overlay_pill(
                &thumb_painter,
                Pos2::new(thumb_rect.left() + SPACE_2, thumb_rect.top() + SPACE_2),
                Align2::LEFT_TOP,
                &spec_label,
                font_mono(10.0),
                TEXT_SECONDARY,
                OVERLAY_PILL_BG,
            );
        }

        // Bottom-left upload / compression progress bar + pill, or multi-track audio badge (> 1 track)
        if let Some((verb, progress)) = job_overlay {
            let clamped = progress.clamp(0.0, 1.0);
            let bar_rect = Rect::from_min_max(
                Pos2::new(thumb_rect.left(), thumb_rect.bottom() - 3.0),
                thumb_rect.max,
            );
            thumb_painter.rect_filled(bar_rect, CornerRadius::ZERO, BG_LETTERBOX);
            if clamped > 0.001 {
                let fill_rect = Rect::from_min_max(
                    bar_rect.min,
                    Pos2::new(
                        bar_rect.left() + bar_rect.width() * clamped,
                        bar_rect.bottom(),
                    ),
                );
                thumb_painter.rect_filled(fill_rect, CornerRadius::ZERO, ACCENT);
            }
            let pct = (clamped * 100.0).round() as u32;
            let status_label = format!("{verb} {pct}%");
            components::overlay_pill(
                &thumb_painter,
                Pos2::new(thumb_rect.left() + SPACE_2, bottom_pill_y),
                Align2::LEFT_BOTTOM,
                &status_label,
                font_mono(10.5),
                TEXT_PRIMARY,
                OVERLAY_PILL_BG,
            );
        } else if clip.probe.audio_tracks.len() > 1 {
            let trk_label = format!("{} trk", clip.probe.audio_tracks.len());
            components::overlay_pill(
                &thumb_painter,
                Pos2::new(thumb_rect.left() + SPACE_2, bottom_pill_y),
                Align2::LEFT_BOTTOM,
                &trk_label,
                font_mono(10.5),
                TEXT_SECONDARY,
                OVERLAY_PILL_BG,
            );
        }
    }

    if selected {
        ui.painter().rect_stroke(
            thumb_rect,
            CORNER_CARD,
            Stroke::new(2.0, ACCENT),
            StrokeKind::Inside,
        );
    } else if hover_t > 0.01 {
        ui.painter().rect_stroke(
            thumb_rect,
            CORNER_CARD,
            Stroke::new(1.5, ACCENT.gamma_multiply(hover_t)),
            StrokeKind::Inside,
        );
    }

    // Multi-select checkbox (to the left of the favorite star): visible when selected, when
    // selection mode is active, or smoothly on card hover. Clicking never opens the clip.
    let check_rect = select_checkbox_rect(thumb_rect);
    let check_resp = ui
        .interact(check_rect, card_id.with("select_check"), Sense::click())
        .on_hover_text(if selected {
            "Deselect clip (Ctrl+Click)"
        } else {
            "Select clip (Ctrl+Click, Shift+Click for range)"
        })
        .on_hover_cursor(CursorIcon::PointingHand);
    let check_hovered = !modal_open && check_resp.hovered();
    let check_alpha = if selected || any_selected || check_hovered {
        1.0
    } else {
        hover_t
    };
    let mut check_clicked = false;
    if check_alpha > 0.01 {
        let (bg, border_col) = if selected {
            (ACCENT, ACCENT)
        } else if check_hovered {
            (
                OVERLAY_PILL_BG.lerp_to_gamma(Color32::from_rgb(38, 42, 46), 0.55),
                ACCENT.gamma_multiply(0.65),
            )
        } else {
            (OVERLAY_PILL_BG, super::theme::IMAGE_OUTLINE)
        };
        ui.painter().rect(
            check_rect,
            CornerRadius::same(13),
            bg.gamma_multiply(check_alpha),
            Stroke::new(1.0, border_col.gamma_multiply(check_alpha)),
            StrokeKind::Inside,
        );
        if selected {
            components::paint_icon(
                ui.painter(),
                Rect::from_center_size(check_rect.center(), Vec2::splat(13.0)),
                Icon::Check,
                BG_CANVAS.gamma_multiply(check_alpha),
                2.0,
            );
        }
    }
    if !modal_open && check_resp.clicked() {
        check_clicked = true;
    }

    // Top-right favorite star toggle button: always visible (filled accent) for favorites,
    // revealed smoothly on card hover for non-favorites. Clicking MUST NOT open the clip.
    let star_rect = favorite_star_rect(thumb_rect);
    let star_resp = ui
        .interact(star_rect, card_id.with("fav_star"), Sense::click())
        .on_hover_text(if favorite {
            "Remove from favorites"
        } else {
            "Add to favorites"
        })
        .on_hover_cursor(CursorIcon::PointingHand);
    let star_hovered = !modal_open && star_resp.hovered();
    let star_alpha = if favorite || star_hovered {
        1.0
    } else {
        hover_t
    };
    let mut star_clicked = false;
    if star_alpha > 0.01 {
        let bg = if star_hovered {
            OVERLAY_PILL_BG.lerp_to_gamma(Color32::from_rgb(38, 42, 46), 0.55)
        } else {
            OVERLAY_PILL_BG
        };
        let border_col = if favorite {
            ACCENT.gamma_multiply(0.55)
        } else {
            super::theme::IMAGE_OUTLINE
        };
        ui.painter().rect(
            star_rect,
            CornerRadius::same(13),
            bg.gamma_multiply(star_alpha),
            Stroke::new(1.0, border_col.gamma_multiply(star_alpha)),
            StrokeKind::Inside,
        );
        if favorite {
            components::paint_star_filled(
                ui.painter(),
                star_rect.center(),
                6.5,
                ACCENT.gamma_multiply(star_alpha),
            );
        } else {
            components::paint_icon(
                ui.painter(),
                Rect::from_center_size(star_rect.center(), Vec2::splat(13.5)),
                Icon::Star,
                TEXT_PRIMARY.gamma_multiply(star_alpha),
                1.6,
            );
        }
    }
    if !modal_open && star_resp.clicked() {
        star_clicked = true;
    }

    let display_title = format_clip_title(clip);
    let mut title_clicked = false;
    let footer_inner = Rect::from_min_max(
        Pos2::new(card_rect.left(), thumb_rect.bottom() + 10.0),
        Pos2::new(card_rect.right() - 34.0, card_rect.bottom() - 10.0),
    );

    ui.scope_builder(
        UiBuilder::new()
            .max_rect(footer_inner)
            .layout(Layout::top_down(Align::Min)),
        |ui| {
            ui.set_width(footer_inner.width());
            ui.set_max_width(footer_inner.width());
            ui.spacing_mut().item_spacing = Vec2::new(0.0, SPACE_1);

            // Row 1: Readable formatted clip title (full filename on hover tooltip)
            let title_resp = ui.add(
                egui::Label::new(
                    RichText::new(&display_title)
                        .font(font_medium(14.0))
                        .color(TEXT_PRIMARY),
                )
                .truncate()
                .selectable(false)
                .sense(Sense::click()),
            );
            if title_resp.on_hover_text(&clip.metadata.filename).clicked() {
                title_clicked = true;
            }

            let local_time = clip
                .metadata
                .created_at_utc
                .with_timezone(&Local)
                .format("%b %d, %H:%M")
                .to_string();
            let size = format_bytes(clip.metadata.size_bytes);
            let meta = if display_title.starts_with(&local_time) {
                size
            } else {
                format!("{local_time}  ·  {size}")
            };
            ui.add(
                egui::Label::new(text_secondary(meta))
                    .truncate()
                    .selectable(false),
            )
            .on_hover_text(format!(
                "{}p · {:.0} fps · {} audio tracks",
                clip.probe.height,
                clip.probe.fps,
                clip.probe.audio_tracks.len()
            ));
        },
    );

    let menu_rect = Align2::RIGHT_TOP.anchor_size(
        Pos2::new(card_rect.right(), thumb_rect.bottom() + 4.0),
        Vec2::splat(30.0),
    );
    let more = ui
        .interact(menu_rect, card_id.with("actions"), Sense::click())
        .on_hover_text("Clip actions")
        .on_hover_cursor(CursorIcon::PointingHand);
    let color = if more.hovered() || more.has_focus() {
        TEXT_PRIMARY
    } else {
        TEXT_MUTED
    };
    for offset in [-5.0, 0.0, 5.0] {
        ui.painter()
            .circle_filled(menu_rect.center() + Vec2::new(offset, 0.0), 1.5, color);
    }
    let mut outcome = if check_clicked {
        let shift = ui.input(|i| i.modifiers.shift);
        Some(CardOutcome::ToggleSelect {
            path: clip.metadata.path.clone(),
            range: shift,
        })
    } else if star_clicked {
        Some(CardOutcome::Action(LibraryAction::ToggleFavorite(
            clip.metadata.path.clone(),
        )))
    } else {
        None
    };
    egui::Popup::menu(&more).width(196.0).show(|ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        if ui
            .button(if favorite {
                "Remove from favorites"
            } else {
                "Add to favorites"
            })
            .clicked()
        {
            outcome = Some(CardOutcome::Action(LibraryAction::ToggleFavorite(
                clip.metadata.path.clone(),
            )));
            ui.close();
        }
        if ui.button("Clip information").clicked() {
            outcome = Some(CardOutcome::Action(LibraryAction::ShowClipInfo(Box::new(
                clip.clone(),
            ))));
            ui.close();
        }
        if ui.button("Copy clip").clicked() {
            outcome = Some(CardOutcome::Action(LibraryAction::CopyToClipboard(
                clip.metadata.path.clone(),
            )));
        }
        if ui.button("Rename…").clicked() {
            let stem = clip
                .metadata
                .path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            outcome = Some(CardOutcome::RequestRename(clip.metadata.path.clone(), stem));
        }
        if ui.button("Show in folder").clicked() {
            outcome = Some(CardOutcome::Action(LibraryAction::OpenFolder(
                clip.metadata.path.clone(),
            )));
        }
        ui.separator();
        if ui
            .add_enabled(
                compress_progress.is_none(),
                egui::Button::new("Compress for Discord"),
            )
            .clicked()
        {
            outcome = Some(CardOutcome::Action(LibraryAction::QuickCompressDiscord(
                Box::new(clip.clone()),
            )));
        }
        if ui
            .add_enabled(
                upload_progress.is_none(),
                egui::Button::new("Upload to nest.rip"),
            )
            .clicked()
        {
            outcome = Some(CardOutcome::Action(LibraryAction::UploadToNestrip(
                Box::new(clip.clone()),
            )));
        }
        ui.separator();
        if ui
            .button(RichText::new("Delete…").color(DESTRUCTIVE))
            .clicked()
        {
            outcome = Some(CardOutcome::RequestDelete(
                clip.metadata.path.clone(),
                display_title,
            ));
        }
        if outcome.is_some() {
            ui.close();
        }
    });

    if !modal_open
        && !more.clicked()
        && !star_clicked
        && !check_clicked
        && (card_resp.clicked() || title_clicked)
    {
        let (ctrl_or_cmd, shift) = ui.input(|i| (i.modifiers.command, i.modifiers.shift));
        if ctrl_or_cmd || shift || any_selected {
            return Some(CardOutcome::ToggleSelect {
                path: clip.metadata.path.clone(),
                range: shift,
            });
        }
        return Some(CardOutcome::Action(LibraryAction::OpenInEditor(Box::new(
            clip.clone(),
        ))));
    }
    outcome
}

/// Compute exact center-crop UV rectangle so any source texture aspect ratio fills a container of
/// `target_aspect` (e.g. `16.0 / 9.0`) cleanly without stretching or distortion.
pub fn compute_cover_uv(tex_size: [usize; 2], target_aspect: f32) -> Rect {
    if tex_size[0] == 0 || tex_size[1] == 0 || !target_aspect.is_finite() || target_aspect <= 0.0 {
        return Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
    }

    let src_aspect = tex_size[0] as f32 / tex_size[1] as f32;
    if (src_aspect - target_aspect).abs() < 1e-3 {
        return Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
    }

    if src_aspect > target_aspect {
        let crop_w = target_aspect / src_aspect;
        let inset_x = (1.0 - crop_w) * 0.5;
        Rect::from_min_max(Pos2::new(inset_x, 0.0), Pos2::new(1.0 - inset_x, 1.0))
    } else {
        let crop_h = src_aspect / target_aspect;
        let inset_y = (1.0 - crop_h) * 0.5;
        Rect::from_min_max(Pos2::new(0.0, inset_y), Pos2::new(1.0, 1.0 - inset_y))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DerivedClipKind {
    Trim,
    Discord,
}

fn detect_derived_kind(stem: &str) -> Option<DerivedClipKind> {
    let mut cur = stem.trim().to_string();
    loop {
        let stripped = strip_numeric_counter_suffix(&cur);
        for suffix in [
            "_discord",
            "-discord",
            "_compressed",
            "-compressed",
            "_10mb",
            "-10mb",
        ] {
            if strip_suffix_ignore_ascii_case(&stripped, suffix).is_some() {
                return Some(DerivedClipKind::Discord);
            }
        }
        for suffix in ["_trim", "-trim"] {
            if strip_suffix_ignore_ascii_case(&stripped, suffix).is_some() {
                return Some(DerivedClipKind::Trim);
            }
        }
        if stripped == cur {
            break;
        }
        cur = stripped;
    }
    None
}

/// Format a clean, readable display title for a clip card without raw filename timestamps
/// or underscores (e.g. `"Valorant"`, `"Valorant · Discord"`, `"Dec 15, 22:10"`, or clean stem).
pub fn format_clip_title(clip: &LibraryClip) -> String {
    let stem = Path::new(&clip.metadata.filename)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(clip.metadata.filename.as_str())
        .trim();

    let suffix_tag = match detect_derived_kind(stem) {
        Some(DerivedClipKind::Discord) => " · Discord",
        Some(DerivedClipKind::Trim) => " · Trim",
        None => "",
    };

    if let Some(tag) = clip
        .metadata
        .game_tag
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        return format!("{tag}{suffix_tag}");
    }

    let formatted_date = || {
        clip.metadata
            .created_at_utc
            .with_timezone(&Local)
            .format("%b %d, %H:%M")
            .to_string()
    };

    if has_cliprs_timestamp_prefix(stem) {
        let remainder = clean_clip_remainder(&stem[20..]);
        if is_generic_clip_tag(&remainder) {
            return format!("{}{suffix_tag}", formatted_date());
        }
        return format!("{remainder}{suffix_tag}");
    }

    let cleaned_stem = normalize_underscores(stem);
    if is_generic_clip_tag(&cleaned_stem) {
        formatted_date()
    } else {
        cleaned_stem
    }
}

// ============================================================================
// Pure Filtering, Sorting, Tag Inference & Cache Helpers (Unit-Tested)
// ============================================================================

/// Default thumbnail cache directory (`<cache_dir>/cliprs/thumbnails`).
pub fn default_thumbnail_cache_dir() -> PathBuf {
    if let Some(base) = BaseDirs::new() {
        return base.cache_dir().join("cliprs").join("thumbnails");
    }
    std::env::temp_dir().join("cliprs").join("thumbnails")
}

/// Returns `true` when `path` is a normal visible `.mp4` or `.webm` clip file (ignoring hidden/temp `.part` files).
pub fn is_indexable_mp4(path: &Path) -> bool {
    path.is_file() && indexable_name(path)
}

fn indexable_name(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if name.starts_with('.') {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".part.mp4")
        || lower.ends_with(".compress.part.mp4")
        || lower.ends_with(".part.webm")
    {
        return false;
    }
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4") || ext.eq_ignore_ascii_case("webm"))
}

/// Deterministic filename-safe cache key for a clip's 320px PNG thumbnail.
pub fn thumbnail_cache_key(path: &Path, size_bytes: u64, mtime_secs: u64) -> String {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "clip".to_string());
    let clean_stem: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(48)
        .collect();
    // Lightweight FNV-1a hash of the full path avoids collisions across directories.
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in path.to_string_lossy().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{clean_stem}_{hash:016x}_{size_bytes}_{mtime_secs}")
}

/// Infer the game/application tag from a `cliprs` clip filename.
///
/// Recognizes `cliprs` naming patterns such as:
/// - `2026-12-15_22-00-00_Valorant.mp4` -> `Some("Valorant")`
/// - `2026-12-15_22-00-00_Counter-Strike_2-2.mp4` -> `Some("Counter-Strike 2")`
/// - `2026-12-15_22-00-00_Valorant_trim.mp4` -> `Some("Valorant")`
/// - `2026-12-15_22-00-00_Valorant_discord.mp4` -> `Some("Valorant")`
/// - `2026-12-15_22-00-00_cliprs.mp4` -> `None`
pub fn infer_game_tag_from_filename(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?.trim();
    if stem.is_empty() {
        return None;
    }

    // Check for leading `YYYY-MM-DD_HH-MM-SS_` timestamp prefix (20 bytes).
    let raw_tag = if has_cliprs_timestamp_prefix(stem) {
        &stem[20..]
    } else {
        return None;
    };

    let cleaned = clean_clip_remainder(raw_tag);
    if is_generic_clip_tag(&cleaned) {
        return None;
    }

    Some(cleaned)
}

fn clean_clip_remainder(raw: &str) -> String {
    let mut tag = raw.to_string();

    // Repeatedly strip known export/collision suffixes from the right.
    loop {
        let before = tag.clone();
        tag = strip_numeric_counter_suffix(&tag);
        for suffix in [
            "_trim",
            "-trim",
            "_discord",
            "-discord",
            "_compressed",
            "-compressed",
            "_10mb",
            "-10mb",
        ] {
            if let Some(stripped) = strip_suffix_ignore_ascii_case(&tag, suffix) {
                tag = stripped.to_string();
            }
        }
        if tag == before {
            break;
        }
    }

    normalize_underscores(&tag)
}

fn normalize_underscores(s: &str) -> String {
    s.replace('_', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_generic_clip_tag(s: &str) -> bool {
    s.is_empty()
        || s.eq_ignore_ascii_case("cliprs")
        || s.eq_ignore_ascii_case("clip")
        || s.eq_ignore_ascii_case("desktop")
        || s.eq_ignore_ascii_case("test")
}

fn has_cliprs_timestamp_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() <= 20 {
        return false;
    }
    let digits = [0, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15, 17, 18];
    digits.iter().all(|&i| b[i].is_ascii_digit())
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b'_'
        && b[13] == b'-'
        && b[16] == b'-'
        && b[19] == b'_'
}

fn strip_numeric_counter_suffix(s: &str) -> String {
    if let Some((prefix, num_part)) = s.rsplit_once('-') {
        if !prefix.is_empty()
            && !num_part.is_empty()
            && num_part.len() <= 3
            && num_part.bytes().all(|b| b.is_ascii_digit())
        {
            return prefix.to_string();
        }
    }
    s.to_string()
}

fn strip_suffix_ignore_ascii_case<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    if s.len() >= suffix.len() {
        let split = s.len() - suffix.len();
        if s.is_char_boundary(split) && s[split..].eq_ignore_ascii_case(suffix) {
            return Some(&s[..split]);
        }
    }
    None
}

/// Collect a sorted, deduplicated list of detected game tags across `clips`.
pub fn available_game_tags(clips: &[LibraryClip]) -> Vec<String> {
    let mut unique = BTreeSet::new();
    for clip in clips {
        if let Some(ref tag) = clip.metadata.game_tag {
            let trimmed = tag.trim();
            if !trimmed.is_empty() {
                unique.insert(trimmed.to_string());
            }
        }
    }
    unique.into_iter().collect()
}

/// Filter `clips` by case-insensitive search query & optional game tag, then sort into indices.
pub fn filter_and_sort_clips(
    clips: &[LibraryClip],
    search_query: &str,
    selected_tag: Option<&str>,
    sort: LibrarySort,
) -> Vec<usize> {
    let query = search_query.trim().to_ascii_lowercase();
    let tag_filter = selected_tag.map(|t| t.trim()).filter(|t| !t.is_empty());

    let mut indices: Vec<usize> = clips
        .iter()
        .enumerate()
        .filter(|(_, clip)| {
            if let Some(tag) = tag_filter {
                let matches_tag = clip
                    .metadata
                    .game_tag
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case(tag));
                if !matches_tag {
                    return false;
                }
            }

            if !query.is_empty() {
                let in_name = clip.metadata.filename.to_ascii_lowercase().contains(&query);
                let in_tag = clip
                    .metadata
                    .game_tag
                    .as_deref()
                    .is_some_and(|t| t.to_ascii_lowercase().contains(&query));
                if !in_name && !in_tag {
                    return false;
                }
            }

            true
        })
        .map(|(i, _)| i)
        .collect();

    indices.sort_by(|&a, &b| {
        let ca = &clips[a];
        let cb = &clips[b];
        match sort {
            LibrarySort::Newest => cb
                .metadata
                .created_at_utc
                .cmp(&ca.metadata.created_at_utc)
                .then_with(|| cb.metadata.filename.cmp(&ca.metadata.filename)),
            LibrarySort::Oldest => ca
                .metadata
                .created_at_utc
                .cmp(&cb.metadata.created_at_utc)
                .then_with(|| ca.metadata.filename.cmp(&cb.metadata.filename)),
            LibrarySort::Largest => cb
                .metadata
                .size_bytes
                .cmp(&ca.metadata.size_bytes)
                .then_with(|| cb.metadata.created_at_utc.cmp(&ca.metadata.created_at_utc)),
            LibrarySort::Longest => cb
                .probe
                .duration_secs
                .total_cmp(&ca.probe.duration_secs)
                .then_with(|| cb.metadata.created_at_utc.cmp(&ca.metadata.created_at_utc)),
        }
    });

    indices
}

// ============================================================================
// Persistent Background Thumbnail Worker
// ============================================================================

fn run_thumbnail_worker(job_rx: Receiver<ThumbJob>, res_tx: Sender<ThumbResult>) {
    while let Ok(job) = job_rx.recv() {
        let image = load_or_extract_thumbnail(&job.clip_path, &job.thumb_path, job.seek_secs);
        let _ = res_tx.send(ThumbResult {
            cache_key: job.cache_key,
            thumb_path: job.thumb_path,
            image,
        });
        job.ctx.request_repaint();
    }
}

fn load_or_extract_thumbnail(
    clip_path: &Path,
    thumb_path: &Path,
    seek_secs: f64,
) -> Option<ColorImage> {
    if !thumb_path.is_file() {
        if let Err(err) = extract_thumbnail(clip_path, thumb_path, seek_secs, THUMBNAIL_MAX_WIDTH) {
            tracing::debug!(
                clip = %clip_path.display(),
                error = %err,
                "failed to extract 320px PNG thumbnail"
            );
            return None;
        }
    }

    match image::open(thumb_path) {
        Ok(dyn_img) => {
            let rgba = dyn_img.to_rgba8();
            let size = [rgba.width() as usize, rgba.height() as usize];
            Some(ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()))
        }
        Err(err) => {
            // Corrupt cached PNG: remove and retry extraction once.
            tracing::debug!(
                thumb = %thumb_path.display(),
                error = %err,
                "cached thumbnail unreadable; regenerating"
            );
            let _ = fs::remove_file(thumb_path);
            extract_thumbnail(clip_path, thumb_path, seek_secs, THUMBNAIL_MAX_WIDTH).ok()?;
            let rgba = image::open(thumb_path).ok()?.to_rgba8();
            let size = [rgba.width() as usize, rgba.height() as usize];
            Some(ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()))
        }
    }
}

fn touch_lru(lru: &mut VecDeque<String>, key: &str) {
    if lru.back().is_some_and(|back| back == key) {
        return;
    }
    if let Some(pos) = lru.iter().position(|k| k == key) {
        lru.remove(pos);
    }
    lru.push_back(key.to_string());
}

fn evict_lru_textures<V>(
    textures: &mut HashMap<String, V>,
    lru: &mut VecDeque<String>,
    max_entries: usize,
) {
    while textures.len() > max_entries {
        let Some(oldest) = lru.pop_front() else {
            break;
        };
        textures.remove(&oldest);
    }
}

#[cfg(test)]
mod tests {
    use crate::ui::theme::BG_CANVAS;
    use chrono::{TimeZone, Utc};
    use cliprs_common::VideoCodec;
    use egui::RawInput;

    use super::*;
    use crate::ui::theme::apply_cliprs_theme;

    fn mock_clip(
        filename: &str,
        tag: Option<&str>,
        created_ts: i64,
        size_bytes: u64,
        duration_secs: f64,
    ) -> LibraryClip {
        let path = PathBuf::from("/clips").join(filename);
        let probe = ClipProbe {
            duration_secs,
            width: 1920,
            height: 1080,
            fps: 60.0,
            video_codec: VideoCodec::H264,
            keyframe_timestamps_secs: vec![0.0, 2.0, 4.0],
            audio_tracks: Vec::new(),
            size_bytes,
            fast_start: true,
            video_sample_count: 1800,
        };
        let metadata = ClipMetadata {
            id: filename.to_string(),
            path: path.clone(),
            filename: filename.to_string(),
            created_at_utc: Utc.timestamp_opt(created_ts, 0).unwrap(),
            duration_secs,
            width: 1920,
            height: 1080,
            size_bytes,
            game_tag: tag.map(ToOwned::to_owned),
            audio_tracks: Vec::new(),
            thumbnail_path: None,
        };
        LibraryClip {
            metadata,
            probe,
            cache_key: thumbnail_cache_key(&path, size_bytes, created_ts as u64),
            thumbnail_path: PathBuf::from("/tmp/thumb.png"),
            thumbnail_state: ThumbnailState::Pending,
        }
    }

    #[test]
    fn probe_cache_requires_matching_file_and_survives_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clip.webm");
        fs::write(&path, b"invalid").unwrap();
        let meta = fs::metadata(&path).unwrap();
        let key = thumbnail_cache_key(&path, meta.len(), modified_stamp(&meta).unwrap());
        let cache = dir.path().join(format!("{key}.probe-v1.json"));
        let probe = mock_clip("clip.webm", None, 0, meta.len(), 3.0).probe;
        fs::write(&cache, serde_json::to_vec(&probe).unwrap()).unwrap();
        assert_eq!(index_clip(&path, &meta, dir.path()).unwrap().probe, probe);
        fs::write(&cache, b"{broken").unwrap();
        assert!(index_clip(&path, &meta, dir.path()).is_err());
        fs::write(&cache, serde_json::to_vec(&probe).unwrap()).unwrap();
        fs::write(&path, b"replacement").unwrap();
        assert!(index_clip(&path, &fs::metadata(&path).unwrap(), dir.path()).is_err());
    }

    #[test]
    fn saved_clip_during_scan_is_indexed_once_and_stale_results_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let mut library = ClipLibrary::new();
        library.thumb_cache_dir = dir.path().to_owned();
        library.active_generation = 2;
        library.is_scanning = true;
        let mut clip = mock_clip("clip.mp4", None, 0, 1, 1.0);
        clip.metadata.path = dir.path().join("clip.mp4");
        fs::write(&clip.metadata.path, [1]).unwrap();
        let clip = Box::new(clip);
        let ctx = Context::default();
        library
            .scan_tx
            .send(ScanMessage::Saved {
                generation: 1,
                clip: clip.clone(),
            })
            .unwrap();
        library.poll_background(&ctx);
        assert!(library.clips.is_empty());
        library
            .scan_tx
            .send(ScanMessage::Saved {
                generation: 2,
                clip: clip.clone(),
            })
            .unwrap();
        library
            .scan_tx
            .send(ScanMessage::ClipFound {
                generation: 2,
                clip,
            })
            .unwrap();
        library
            .scan_tx
            .send(ScanMessage::Finished {
                generation: 2,
                error: None,
            })
            .unwrap();
        library.poll_background(&ctx);
        assert_eq!(library.clip_count(), 1);
        assert!(library.requested_thumbs.is_empty());
    }

    #[test]
    fn clip_menu_opens_without_starting_playback_and_requests_confirmation() {
        use egui::{Event, Modifiers, PointerButton, RawInput};
        let ctx = Context::default();
        apply_cliprs_theme(&ctx);
        let clip = mock_clip("test.mp4", None, 0, 100, 4.0);
        let render = |events| {
            let mut outcome = None;
            let mut output = ctx.run_ui(
                RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
                    events,
                    ..Default::default()
                },
                |ui| {
                    outcome = render_clip_card(
                        ui,
                        &clip,
                        None,
                        320.0,
                        (None, None),
                        false,
                        false,
                        false,
                        false,
                    );
                },
            );
            output.textures_delta.clear();
            (output.shapes, outcome)
        };
        let click = |pos| {
            let button = |pressed| Event::PointerButton {
                pos,
                pressed,
                button: PointerButton::Primary,
                modifiers: Modifiers::NONE,
            };
            render(vec![Event::PointerMoved(pos), button(true)]);
            render(vec![button(false)]).1
        };
        render(vec![]);
        assert!(click(Pos2::new(305.0, 199.0)).is_none());
        let (shapes, _) = render(vec![]);
        let favorite = shapes
            .iter()
            .find_map(|s| match &s.shape {
                Shape::Text(text) if text.galley.text() == "Add to favorites" => {
                    Some(s.shape.visual_bounding_rect().center())
                }
                _ => None,
            })
            .expect("favorite action in clip menu");
        assert!(
            matches!(click(favorite), Some(CardOutcome::Action(LibraryAction::ToggleFavorite(path))) if path==clip.metadata.path)
        );
        render(vec![]);
        assert!(click(Pos2::new(305.0, 199.0)).is_none());
        let (shapes, _) = render(vec![]);
        let delete = shapes
            .iter()
            .find_map(|s| match &s.shape {
                Shape::Text(text) if text.galley.text() == "Delete…" => {
                    Some(s.shape.visual_bounding_rect().center())
                }
                _ => None,
            })
            .expect("delete action in clip menu");
        assert!(
            matches!(click(delete), Some(CardOutcome::RequestDelete(path,_)) if path==clip.metadata.path)
        );
    }

    #[test]
    fn infers_game_tags_from_cliprs_filenames() {
        assert_eq!(
            infer_game_tag_from_filename(Path::new("2026-12-15_22-00-00_Valorant.mp4")),
            Some("Valorant".to_string())
        );
        assert_eq!(
            infer_game_tag_from_filename(Path::new("2026-12-15_22-00-00_Counter-Strike_2-2.mp4")),
            Some("Counter-Strike 2".to_string())
        );
        assert_eq!(
            infer_game_tag_from_filename(Path::new("2026-12-15_22-00-00_Valorant_trim-3.mp4")),
            Some("Valorant".to_string())
        );
        assert_eq!(
            infer_game_tag_from_filename(Path::new("2026-12-15_22-00-00_Apex_Legends_discord.mp4")),
            Some("Apex Legends".to_string())
        );
        assert_eq!(
            infer_game_tag_from_filename(Path::new("2026-12-15_22-00-00_cliprs.mp4")),
            None
        );
        assert_eq!(
            infer_game_tag_from_filename(Path::new("random_video.mp4")),
            None
        );
    }

    #[test]
    fn filters_by_search_and_tag_and_sorts_accurately() {
        let clips = vec![
            mock_clip(
                "2026-12-15_20-00-00_Valorant.mp4",
                Some("Valorant"),
                1_700_000_100,
                15_000_000,
                30.0,
            ),
            mock_clip(
                "2026-12-15_21-00-00_CS2.mp4",
                Some("CS2"),
                1_700_000_300,
                40_000_000,
                15.0,
            ),
            mock_clip(
                "2026-12-15_22-00-00_Valorant_ace.mp4",
                Some("Valorant"),
                1_700_000_200,
                8_000_000,
                60.0,
            ),
            mock_clip(
                "2026-12-15_23-00-00_cliprs.mp4",
                None,
                1_700_000_400,
                25_000_000,
                20.0,
            ),
        ];

        assert_eq!(available_game_tags(&clips), vec!["CS2", "Valorant"]);

        // Newest first
        assert_eq!(
            filter_and_sort_clips(&clips, "", None, LibrarySort::Newest),
            vec![3, 1, 2, 0]
        );
        // Oldest first
        assert_eq!(
            filter_and_sort_clips(&clips, "", None, LibrarySort::Oldest),
            vec![0, 2, 1, 3]
        );
        // Largest first
        assert_eq!(
            filter_and_sort_clips(&clips, "", None, LibrarySort::Largest),
            vec![1, 3, 0, 2]
        );
        // Longest first
        assert_eq!(
            filter_and_sort_clips(&clips, "", None, LibrarySort::Longest),
            vec![2, 0, 3, 1]
        );

        // Tag filter (case-insensitive)
        assert_eq!(
            filter_and_sort_clips(&clips, "", Some("valorant"), LibrarySort::Newest),
            vec![2, 0]
        );

        // Search matching filename & tag case-insensitively
        assert_eq!(
            filter_and_sort_clips(&clips, "ACE", None, LibrarySort::Newest),
            vec![2]
        );
        assert_eq!(
            filter_and_sort_clips(&clips, "cs2", None, LibrarySort::Newest),
            vec![1]
        );
        assert_eq!(
            filter_and_sort_clips(&clips, "valorant", Some("CS2"), LibrarySort::Newest),
            Vec::<usize>::new()
        );
    }

    #[test]
    fn thumbnail_cache_key_is_deterministic_and_sensitive_to_changes() {
        let p = Path::new("/Users/test/Videos/cliprs/2026-12-15_20-00-00_Valorant.mp4");
        let k1 = thumbnail_cache_key(p, 1024, 100);
        let k2 = thumbnail_cache_key(p, 1024, 100);
        let k3 = thumbnail_cache_key(p, 2048, 100);
        let k4 = thumbnail_cache_key(
            Path::new("/other/2026-12-15_20-00-00_Valorant.mp4"),
            1024,
            100,
        );
        assert_eq!(k1, k2);
        assert_ne!(k1, k3);
        assert_ne!(k1, k4);
    }

    #[test]
    fn remove_clip_by_path_updates_clips_count_pending_delete_and_tag_filter() {
        let mut library = ClipLibrary::new();
        let val_clip = mock_clip(
            "2026-12-15_20-00-00_Valorant.mp4",
            Some("Valorant"),
            1_700_000_100,
            15_000_000,
            30.0,
        );
        let cs_clip = mock_clip(
            "2026-12-15_21-00-00_CS2.mp4",
            Some("CS2"),
            1_700_000_200,
            20_000_000,
            15.0,
        );
        let val_path = val_clip.metadata.path.clone();
        let val_key = val_clip.cache_key.clone();
        let cs_path = cs_clip.metadata.path.clone();

        library.clips = vec![val_clip.clone(), cs_clip];
        library.pending_scan_clips = vec![val_clip];
        library.requested_thumbs.insert(val_key.clone());
        library.selected_tag = Some("Valorant".to_string());
        library.pending_delete = Some((val_path.clone(), "Valorant".to_string()));

        assert_eq!(library.clip_count(), 2);

        library.remove_clip_by_path(&val_path);

        assert_eq!(library.clip_count(), 1);
        assert!(library.find_by_path(&val_path).is_none());
        assert!(library.find_by_path(&cs_path).is_some());
        assert!(library.pending_scan_clips.is_empty());
        assert!(!library.requested_thumbs.contains(&val_key));
        assert!(library.pending_delete.is_none());
        assert!(library.selected_tag.is_none());
    }

    #[test]
    fn formats_readable_clip_titles() {
        let tagged = mock_clip(
            "2026-12-15_22-10-00_Valorant.mp4",
            Some("Valorant"),
            1_700_000_100,
            1_600_000,
            12.0,
        );
        assert_eq!(format_clip_title(&tagged), "Valorant");

        let discord = mock_clip(
            "2026-12-15_22-10-00_Valorant_discord.mp4",
            Some("Valorant"),
            1_700_000_100,
            8_000_000,
            12.0,
        );
        assert_eq!(format_clip_title(&discord), "Valorant · Discord");

        let trimmed = mock_clip(
            "2026-12-15_22-10-00_Counter-Strike_2_trim-2.mp4",
            Some("Counter-Strike 2"),
            1_700_000_100,
            5_000_000,
            8.0,
        );
        assert_eq!(format_clip_title(&trimmed), "Counter-Strike 2 · Trim");

        let generic = mock_clip(
            "2026-12-15_22-10-00_cliprs.mp4",
            None,
            1_700_000_100,
            2_000_000,
            10.0,
        );
        let expected_local_date = generic
            .metadata
            .created_at_utc
            .with_timezone(&Local)
            .format("%b %d, %H:%M")
            .to_string();
        assert_eq!(format_clip_title(&generic), expected_local_date);

        let custom = mock_clip(
            "my_insane__clutch_1v5.mp4",
            None,
            1_700_000_100,
            3_000_000,
            15.0,
        );
        assert_eq!(format_clip_title(&custom), "my insane clutch 1v5");
    }

    #[test]
    fn computes_16_by_9_cover_uv_without_distortion() {
        // Exact 16:9 -> full UV
        let exact = compute_cover_uv([1920, 1080], TARGET_THUMB_ASPECT);
        assert_eq!(exact, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)));

        // Ultrawide 2560x1080 -> symmetrical horizontal center crop
        let ultra = compute_cover_uv([2560, 1080], TARGET_THUMB_ASPECT);
        assert!((ultra.min.x - 0.125).abs() < 1e-4);
        assert!((ultra.max.x - 0.875).abs() < 1e-4);
        assert_eq!(ultra.min.y, 0.0);
        assert_eq!(ultra.max.y, 1.0);
        let ultra_eff_aspect = (ultra.width() * 2560.0) / (ultra.height() * 1080.0);
        assert!((ultra_eff_aspect - TARGET_THUMB_ASPECT).abs() < 1e-4);

        // 4:3 (1280x960) -> symmetrical vertical center crop
        let four_three = compute_cover_uv([1280, 960], TARGET_THUMB_ASPECT);
        assert_eq!(four_three.min.x, 0.0);
        assert_eq!(four_three.max.x, 1.0);
        assert!((four_three.min.y - 0.125).abs() < 1e-4);
        assert!((four_three.max.y - 0.875).abs() < 1e-4);
        let ft_eff_aspect = (four_three.width() * 1280.0) / (four_three.height() * 960.0);
        assert!((ft_eff_aspect - TARGET_THUMB_ASPECT).abs() < 1e-4);

        // Vertical 9:16 (1080x1920) -> vertical center crop matching 16:9
        let portrait = compute_cover_uv([1080, 1920], TARGET_THUMB_ASPECT);
        assert_eq!(portrait.min.x, 0.0);
        assert_eq!(portrait.max.x, 1.0);
        let port_eff_aspect = (portrait.width() * 1080.0) / (portrait.height() * 1920.0);
        assert!((port_eff_aspect - TARGET_THUMB_ASPECT).abs() < 1e-4);

        // Degenerate dimensions safely return full UV
        assert_eq!(
            compute_cover_uv([0, 1080], TARGET_THUMB_ASPECT),
            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0))
        );
        assert_eq!(
            compute_cover_uv([1920, 0], TARGET_THUMB_ASPECT),
            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0))
        );
    }

    #[test]
    fn grid_layout_fits_cleanly_across_target_viewports() {
        for (avail, expected_cols) in [(776.0, 2usize), (891.0, 3), (1231.0, 4), (1391.0, 5)] {
            let (cols, card_w) = compute_grid_layout(avail);
            assert_eq!(cols, expected_cols, "avail={avail}");
            let used = cols as f32 * card_w + (cols - 1) as f32 * GRID_GAP;
            assert!(
                used <= avail,
                "grid overflowed: used={used} > avail={avail}"
            );
            assert!(card_w >= GRID_MIN_CARD_WIDTH);
        }
    }

    #[test]
    fn headless_smoke_renders_library_states_without_panics() {
        let ctx = Context::default();
        apply_cliprs_theme(&ctx);

        let mut library = ClipLibrary::new();
        let output_dir = PathBuf::from("/clips");

        // 1. Empty state
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1080.0, 800.0))),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input.clone(), |ui| {
            egui::CentralPanel::default()
                .frame(Frame::NONE.fill(BG_CANVAS))
                .show(ui, |ui| {
                    let _ = library.show(
                        ui,
                        "F8",
                        &output_dir,
                        &Default::default(),
                        ActiveClipJobs::default(),
                    );
                });
        });
        assert!(!out.shapes.is_empty());
        out.textures_delta.clear();

        // 2. Populated grid + compressing clip + uploading clip + delete modal
        let clip_a = mock_clip(
            "2026-12-15_22-10-00_Valorant.mp4",
            Some("Valorant"),
            1_700_000_200,
            4_500_000,
            24.0,
        );
        let clip_b = mock_clip(
            "2026-12-15_22-15-00_cliprs.mp4",
            None,
            1_700_000_300,
            1_600_000,
            3.0,
        );
        let compress_path = clip_a.metadata.path.clone();
        let upload_path = clip_b.metadata.path.clone();
        library.clips = vec![clip_a, clip_b];
        library.pending_delete = Some((compress_path.clone(), "Valorant".to_string()));

        let mut out2 = ctx.run_ui(input.clone(), |ui| {
            egui::CentralPanel::default()
                .frame(Frame::NONE.fill(BG_CANVAS))
                .show(ui, |ui| {
                    let _ = library.show(
                        ui,
                        "F8",
                        &output_dir,
                        &Default::default(),
                        ActiveClipJobs {
                            compressing: Some((&compress_path, 0.45)),
                            uploading: Some((&upload_path, 0.62)),
                        },
                    );
                });
        });
        assert!(!out2.shapes.is_empty());
        out2.textures_delta.clear();

        // 3. Filtered empty state
        library.pending_delete = None;
        library.search_query = "nonexistent-game".to_string();
        let mut out3 = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default()
                .frame(Frame::NONE.fill(BG_CANVAS))
                .show(ui, |ui| {
                    let _ = library.show(
                        ui,
                        "F8",
                        &output_dir,
                        &Default::default(),
                        ActiveClipJobs::default(),
                    );
                });
        });
        assert!(!out3.shapes.is_empty());
        out3.textures_delta.clear();
    }

    #[test]
    fn formats_library_stats_and_updates_clip_in_place_on_rename() {
        assert_eq!(format_library_stats(1, 1_677_721), "1 clip · 1.6 MB");
        assert_eq!(format_library_stats(3, 4_823_449), "3 clips · 4.6 MB");

        let mut library = ClipLibrary::new();
        let orig = mock_clip(
            "2026-12-15_22-10-00_Valorant.mp4",
            Some("Valorant"),
            1_700_000_200,
            4_500_000,
            24.0,
        );
        let old_path = orig.metadata.path.clone();
        let new_path = PathBuf::from("/clips/insane_clutch.mp4");
        library.clips = vec![orig];
        library.focus_search();
        assert!(library.focus_search_next_frame);
        assert_eq!(library.total_size_bytes(), 4_500_000);

        let updated = library
            .apply_renamed_clip(&old_path, &new_path)
            .expect("renamed clip");
        assert_eq!(updated.metadata.path, new_path);
        assert_eq!(updated.metadata.filename, "insane_clutch.mp4");
        assert!(library.find_by_path(&old_path).is_none());
        assert!(library.find_by_path(&new_path).is_some());
    }

    #[test]
    fn indexes_mp4_and_webm_while_ignoring_temp_part_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mp4 = dir.path().join("clip.mp4");
        let webm = dir.path().join("clip.webm");
        let part_mp4 = dir.path().join("clip.part.mp4");
        let part_webm = dir.path().join("clip.part.webm");
        let dot_webm = dir.path().join(".clip.webm");
        for p in [&mp4, &webm, &part_mp4, &part_webm, &dot_webm] {
            fs::write(p, b"x").expect("write dummy");
        }
        assert!(is_indexable_mp4(&mp4));
        assert!(is_indexable_mp4(&webm));
        assert!(!is_indexable_mp4(&part_mp4));
        assert!(!is_indexable_mp4(&part_webm));
        assert!(!is_indexable_mp4(&dot_webm));
    }

    #[test]
    fn lru_eviction_caps_cache_and_refreshes_touched_keys() {
        let mut map: HashMap<String, usize> = HashMap::new();
        let mut lru: VecDeque<String> = VecDeque::new();
        for (idx, k) in ["a", "b", "c"].into_iter().enumerate() {
            map.insert(k.to_string(), idx);
            touch_lru(&mut lru, k);
        }
        // Refresh "a" so "b" becomes least recently used.
        touch_lru(&mut lru, "a");
        map.insert("d".to_string(), 3);
        touch_lru(&mut lru, "d");
        evict_lru_textures(&mut map, &mut lru, 3);
        assert_eq!(map.len(), 3);
        assert!(map.contains_key("a"));
        assert!(!map.contains_key("b"));
        assert!(map.contains_key("c"));
        assert!(map.contains_key("d"));
    }

    #[test]
    fn clicking_thumbnail_star_toggles_favorite_without_opening_clip() {
        use egui::{Event, Modifiers, PointerButton, RawInput};
        let ctx = Context::default();
        apply_cliprs_theme(&ctx);
        let clip = mock_clip("ace.mp4", Some("Valorant"), 1_700_000_100, 5_000_000, 12.0);
        let card_w = 320.0;
        let thumb_h = (card_w / TARGET_THUMB_ASPECT).round();
        let thumb_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(card_w, thumb_h));
        let star_pos = favorite_star_rect(thumb_rect).center();

        for is_fav in [false, true] {
            let render = |events| {
                let mut outcome = None;
                let mut output = ctx.run_ui(
                    RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
                        events,
                        ..Default::default()
                    },
                    |ui| {
                        outcome = render_clip_card(
                            ui,
                            &clip,
                            None,
                            card_w,
                            (None, None),
                            is_fav,
                            false,
                            false,
                            false,
                        );
                    },
                );
                output.textures_delta.clear();
                outcome
            };
            render(vec![]);
            let press = |pressed| Event::PointerButton {
                pos: star_pos,
                pressed,
                button: PointerButton::Primary,
                modifiers: Modifiers::NONE,
            };
            render(vec![Event::PointerMoved(star_pos), press(true)]);
            let outcome = render(vec![press(false)]);
            assert!(
                matches!(
                    outcome,
                    Some(CardOutcome::Action(LibraryAction::ToggleFavorite(ref p)))
                        if p == &clip.metadata.path
                ),
                "expected ToggleFavorite for is_fav={is_fav}, got {:?}",
                outcome.as_ref().map(|o| match o {
                    CardOutcome::Action(a) => format!("{a:?}"),
                    CardOutcome::RequestRename(_, _) => "RequestRename".to_string(),
                    CardOutcome::RequestDelete(_, _) => "RequestDelete".to_string(),
                    CardOutcome::ToggleSelect { .. } => "ToggleSelect".to_string(),
                })
            );
        }
    }

    #[test]
    fn clip_menu_opens_clip_information_without_starting_playback() {
        use egui::{Event, Modifiers, PointerButton, RawInput};
        let ctx = Context::default();
        apply_cliprs_theme(&ctx);
        let clip = mock_clip("info_test.mp4", Some("CS2"), 1_700_000_100, 8_000_000, 20.0);
        let render = |events| {
            let mut outcome = None;
            let mut output = ctx.run_ui(
                RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
                    events,
                    ..Default::default()
                },
                |ui| {
                    outcome = render_clip_card(
                        ui,
                        &clip,
                        None,
                        320.0,
                        (None, None),
                        false,
                        false,
                        false,
                        false,
                    );
                },
            );
            output.textures_delta.clear();
            (output.shapes, outcome)
        };
        let click = |pos| {
            let button = |pressed| Event::PointerButton {
                pos,
                pressed,
                button: PointerButton::Primary,
                modifiers: Modifiers::NONE,
            };
            render(vec![Event::PointerMoved(pos), button(true)]);
            render(vec![button(false)]).1
        };
        render(vec![]);
        assert!(click(Pos2::new(305.0, 199.0)).is_none());
        let (shapes, _) = render(vec![]);
        let info_pos = shapes
            .iter()
            .find_map(|s| match &s.shape {
                Shape::Text(text) if text.galley.text() == "Clip information" => {
                    Some(s.shape.visual_bounding_rect().center())
                }
                _ => None,
            })
            .expect("Clip information action in clip menu");
        assert!(matches!(
            click(info_pos),
            Some(CardOutcome::Action(LibraryAction::ShowClipInfo(ref c)))
                if c.metadata.path == clip.metadata.path
        ));
    }

    #[test]
    fn favorites_count_filter_label_and_thumbnail_invalidation_work() {
        assert_eq!(format_favorites_filter_label(0), "Favorites");
        assert_eq!(format_favorites_filter_label(3), "Favorites (3)");

        let mut library = ClipLibrary::new();
        let c1 = mock_clip(
            "2026-12-15_20-00-00_Valorant.mp4",
            Some("Valorant"),
            1_700_000_100,
            1_000_000,
            10.0,
        );
        let c2 = mock_clip(
            "2026-12-15_21-00-00_CS2.mp4",
            Some("CS2"),
            1_700_000_200,
            2_000_000,
            20.0,
        );
        let p1 = c1.metadata.path.clone();
        let p2 = c2.metadata.path.clone();
        let mut favs = BTreeSet::new();
        favs.insert(p1.clone());
        favs.insert(PathBuf::from("/clips/missing_deleted.mp4"));

        library.clips = vec![c1, c2];
        library.clips[0].thumbnail_state = ThumbnailState::Failed;
        library.clips[0].metadata.thumbnail_path = Some(PathBuf::from("/tmp/old.png"));
        library
            .requested_thumbs
            .insert(library.clips[0].cache_key.clone());

        assert_eq!(library.favorite_count(&favs), 1);

        // Favorites filter combines cleanly with search/sort/tag
        let filtered =
            filter_and_sort_clips(&library.clips, "", Some("Valorant"), LibrarySort::Newest);
        assert_eq!(filtered.len(), 1);
        assert!(favs.contains(&library.clips[filtered[0]].metadata.path));
        assert!(!favs.contains(&p2));

        // Invalidating thumbnails resets Failed/Pending/path/in-flight state so cleared caches regenerate
        library.invalidate_thumbnails();
        assert_eq!(library.clips[0].thumbnail_state, ThumbnailState::Pending);
        assert!(library.clips[0].metadata.thumbnail_path.is_none());
        assert!(library.requested_thumbs.is_empty());

        // build_clip_info reuses cached probe data and computes average bitrate
        let info = build_clip_info(&library.clips[0], true);
        assert_eq!(info.container.as_deref(), Some("MP4"));
        assert_eq!(info.video_codec.as_deref(), Some("H.264"));
        assert_eq!(info.average_bitrate_bps, Some(800_000));
        assert!(info.is_favorite);
        assert_eq!(info.game_name.as_deref(), Some("Valorant"));

        let mut enriched = info.clone();
        enrich_clip_info_with_details(&mut enriched, "MP4 (isom)", Some(950_000), &[]);
        assert_eq!(enriched.container.as_deref(), Some("MP4 (isom)"));
        assert_eq!(enriched.average_bitrate_bps, Some(950_000));
    }

    #[test]
    fn library_renders_without_overflow_across_target_resolutions() {
        let ctx = Context::default();
        apply_cliprs_theme(&ctx);
        let mut library = ClipLibrary::new();
        let clips = vec![
            mock_clip(
                "2026-12-15_20-00-00_Valorant.mp4",
                Some("Valorant"),
                1_700_000_100,
                10_000_000,
                15.0,
            ),
            mock_clip(
                "2026-12-15_21-00-00_Counter-Strike_2.webm",
                Some("Counter-Strike 2"),
                1_700_000_200,
                20_000_000,
                30.0,
            ),
            mock_clip(
                "2026-12-15_22-00-00_Apex_Legends.mp4",
                Some("Apex Legends"),
                1_700_000_300,
                30_000_000,
                45.0,
            ),
        ];
        let mut favs = BTreeSet::new();
        favs.insert(clips[0].metadata.path.clone());
        library.clips = clips;
        let output_dir = PathBuf::from("/clips");

        for (w, h) in [
            (1024.0, 700.0),
            (1280.0, 800.0),
            (1920.0, 1080.0),
            (2560.0, 1440.0),
        ] {
            let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h));
            let mut out = ctx.run_ui(
                RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default()
                        .frame(Frame::NONE.fill(BG_CANVAS))
                        .show(ui, |ui| {
                            let _ = library.show(
                                ui,
                                "F8",
                                &output_dir,
                                &favs,
                                ActiveClipJobs::default(),
                            );
                        });
                },
            );
            assert!(!out.shapes.is_empty());
            out.textures_delta.clear();
        }
    }

    #[test]
    fn multi_select_toggle_range_rename_and_remove_stay_consistent() {
        let mut library = ClipLibrary::new();
        let c1 = mock_clip(
            "2026-12-15_20-00-00_A.mp4",
            Some("A"),
            1_700_000_100,
            1000,
            10.0,
        );
        let c2 = mock_clip(
            "2026-12-15_21-00-00_B.mp4",
            Some("B"),
            1_700_000_200,
            2000,
            10.0,
        );
        let c3 = mock_clip(
            "2026-12-15_22-00-00_C.mp4",
            Some("C"),
            1_700_000_300,
            3000,
            10.0,
        );
        let p1 = c1.metadata.path.clone();
        let p2 = c2.metadata.path.clone();
        let p3 = c3.metadata.path.clone();
        library.clips = vec![c1, c2, c3];
        let visible = vec![p1.clone(), p2.clone(), p3.clone()];

        // Toggle p1 on, then Shift+Click p3 -> selects p1, p2, p3.
        library.apply_selection_click(p1.clone(), false, &visible);
        assert_eq!(library.selected_count(), 1);
        library.apply_selection_click(p3.clone(), true, &visible);
        assert_eq!(library.selected_count(), 3);

        // Removing p2 prunes it cleanly from selection.
        library.remove_clip_by_path(&p2);
        assert_eq!(library.selected_count(), 2);
        assert!(!library.selected_paths.contains(&p2));

        // Clearing resets everything.
        library.clear_selection();
        assert_eq!(library.selected_count(), 0);
        assert!(library.last_selected_path.is_none());
    }
}
