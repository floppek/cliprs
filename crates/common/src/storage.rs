//! Free-space checks, safe cache scanning/cleanup, latest-clip discovery, and collision-safe
//! screenshot path helpers for `cliprs`.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::Local;
use directories::BaseDirs;

use crate::{ClipError, Result};

/// Threshold below which free disk space triggers a low-space warning (1 GiB).
pub const LOW_SPACE: u64 = 1024 * 1024 * 1024;

/// Suffix used by `cliprs` for cached clip probe metadata JSON files.
pub const METADATA_CACHE_SUFFIX: &str = ".probe-v1.json";

/// Return available free bytes on the volume backing `folder` (walking ancestors if `folder`
/// does not exist yet).
pub fn available(folder: &Path) -> Option<u64> {
    let path = std::path::absolute(folder).ok()?;
    for ancestor in path.ancestors() {
        match ancestor.try_exists() {
            Ok(true) => return fs2::available_space(ancestor).ok(),
            Ok(false) => continue,
            Err(_) => return None,
        }
    }
    None
}

/// Verify there is enough free space on the destination volume before creating an export file.
pub fn check_export(output: &Path, estimate: u64) -> Result<()> {
    // Network filesystems can lack free-space reporting. Let the writer
    // handle those rather than disabling export altogether.
    let folder = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    check_bytes(available(folder), estimate)
}

fn check_bytes(free: Option<u64>, estimate: u64) -> Result<()> {
    let required = estimate.saturating_add(1024 * 1024);
    if let Some(bytes) = free.filter(|b| *b < required) {
        return Err(ClipError::Io(io::Error::new(
            io::ErrorKind::StorageFull,
            format!(
                "Not enough space. Need about {} MiB, {} MiB free. Free space or change the clips folder.",
                required.div_ceil(1024 * 1024),
                bytes / (1024 * 1024)
            ),
        )));
    }
    Ok(())
}

// ============================================================================
// Cache Paths & Safety Helpers
// ============================================================================

/// Root per-user `cliprs` cache directory (`<cache_dir>/cliprs`).
pub fn default_cache_root() -> PathBuf {
    if let Some(base) = BaseDirs::new() {
        return base.cache_dir().join("cliprs");
    }
    std::env::temp_dir().join("cliprs")
}

/// Default thumbnail cache directory (`<cache_dir>/cliprs/thumbnails`).
///
/// Matches the exact directory used by the clip library for both `.png` thumbnails and
/// `.probe-v1.json` probe metadata records.
pub fn default_thumbnail_cache_dir() -> PathBuf {
    default_cache_root().join("thumbnails")
}

/// Default metadata cache directory (`<cache_dir>/cliprs/thumbnails`).
///
/// Probe metadata files (`*.probe-v1.json`) are stored alongside thumbnails inside
/// `<cache_dir>/cliprs/thumbnails`.
pub fn default_metadata_cache_dir() -> PathBuf {
    default_thumbnail_cache_dir()
}

/// Deterministic filename-safe cache key matching `library::thumbnail_cache_key`.
pub fn clip_cache_key(path: &Path, size_bytes: u64, mtime_nanos: u64) -> String {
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
    format!("{clean_stem}_{hash:016x}_{size_bytes}_{mtime_nanos}")
}

/// Returns `true` when `path` is a symbolic link or (on Windows) an NTFS reparse point /
/// filesystem junction.
pub fn is_symlink_or_reparse_point(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) => metadata_is_symlink_or_reparse(&meta),
        Err(_) => false,
    }
}

fn metadata_is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(target_os = "windows"))]
    {
        meta.file_type().is_symlink()
    }
}

fn is_thumbnail_filename(name: &str) -> bool {
    name.len() > 4 && name[name.len() - 4..].eq_ignore_ascii_case(".png")
}

fn is_metadata_filename(name: &str) -> bool {
    let suffix_len = METADATA_CACHE_SUFFIX.len();
    name.len() > suffix_len
        && name[name.len() - suffix_len..].eq_ignore_ascii_case(METADATA_CACHE_SUFFIX)
}

fn cache_key_from_filename(name: &str) -> Option<&str> {
    if is_metadata_filename(name) {
        Some(&name[..name.len() - METADATA_CACHE_SUFFIX.len()])
    } else if is_thumbnail_filename(name) {
        Some(&name[..name.len() - 4])
    } else {
        None
    }
}

/// Validate that `cache_dir` is strictly inside `allowed_root`, contains no symlinks or Windows
/// reparse points/junctions along the checked path, and is a regular directory.
///
/// Returns `Ok(None)` when `cache_dir` does not exist yet (and is not a dangling symlink).
fn validate_safe_cache_dir(cache_dir: &Path, allowed_root: &Path) -> Result<Option<PathBuf>> {
    // Reject missing or unsafe allowed_root immediately if it exists as a symlink/junction.
    match fs::symlink_metadata(allowed_root) {
        Ok(root_meta) => {
            if metadata_is_symlink_or_reparse(&root_meta) {
                return Err(ClipError::InvalidArgument(format!(
                    "refusing to touch symlink or junction cache root: {}",
                    allowed_root.display()
                )));
            }
            if !root_meta.is_dir() {
                return Err(ClipError::InvalidArgument(format!(
                    "cache root is not a directory: {}",
                    allowed_root.display()
                )));
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            // Even if allowed_root doesn't exist, check whether cache_dir is a symlink/junction
            // pointing somewhere outside.
            if let Ok(meta) = fs::symlink_metadata(cache_dir) {
                if metadata_is_symlink_or_reparse(&meta) {
                    return Err(ClipError::InvalidArgument(format!(
                        "refusing to touch symlink or junction cache directory: {}",
                        cache_dir.display()
                    )));
                }
            }
            return Ok(None);
        }
        Err(err) => return Err(err.into()),
    }

    match fs::symlink_metadata(cache_dir) {
        Ok(meta) => {
            if metadata_is_symlink_or_reparse(&meta) {
                return Err(ClipError::InvalidArgument(format!(
                    "refusing to touch symlink or junction cache directory: {}",
                    cache_dir.display()
                )));
            }
            if !meta.is_dir() {
                return Err(ClipError::InvalidArgument(format!(
                    "cache path is not a directory: {}",
                    cache_dir.display()
                )));
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    }

    let canon_root = fs::canonicalize(allowed_root)?;
    let canon_dir = fs::canonicalize(cache_dir)?;
    if !canon_dir.starts_with(&canon_root) {
        return Err(ClipError::InvalidArgument(format!(
            "refusing to access cache path outside cliprs cache root: {}",
            cache_dir.display()
        )));
    }

    // Walk every relative segment inside `canon_root` up to `canon_dir` and refuse reparse points.
    if let Ok(rel) = canon_dir.strip_prefix(&canon_root) {
        let mut cursor = canon_root.clone();
        for comp in rel.components() {
            cursor.push(comp);
            let meta = fs::symlink_metadata(&cursor)?;
            if metadata_is_symlink_or_reparse(&meta) {
                return Err(ClipError::InvalidArgument(format!(
                    "refusing to traverse symlink or junction in cache path: {}",
                    cursor.display()
                )));
            }
        }
    }

    // Also inspect the raw path components relative to allowed_root (catches non-canonical symlinks).
    if let Ok(rel) = cache_dir.strip_prefix(allowed_root) {
        let mut cursor = allowed_root.to_path_buf();
        for comp in rel.components() {
            cursor.push(comp);
            let meta = fs::symlink_metadata(&cursor)?;
            if metadata_is_symlink_or_reparse(&meta) {
                return Err(ClipError::InvalidArgument(format!(
                    "refusing to traverse symlink or junction in cache path: {}",
                    cursor.display()
                )));
            }
        }
    }

    Ok(Some(canon_dir))
}

fn cache_dirs_to_visit(cache_root: &Path, thumb_cache_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![thumb_cache_dir.to_path_buf()];
    let sibling_meta = cache_root.join("metadata");
    if sibling_meta != thumb_cache_dir && sibling_meta.exists() {
        dirs.push(sibling_meta);
    }
    dirs
}

/// Summary of saved clip storage, cache sizes, and free disk space.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StorageUsageReport {
    pub clips_bytes: u64,
    pub clips_count: usize,
    pub thumbnail_cache_bytes: u64,
    pub thumbnail_cache_count: usize,
    pub metadata_cache_bytes: u64,
    pub metadata_cache_count: usize,
    pub total_cache_bytes: u64,
    pub total_cache_count: usize,
    pub available_disk_bytes: Option<u64>,
}

/// Scope for cache clearing operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheClearScope {
    Thumbnails,
    Metadata,
    All,
}

impl CacheClearScope {
    fn matches(self, filename: &str) -> bool {
        match self {
            Self::Thumbnails => is_thumbnail_filename(filename),
            Self::Metadata => is_metadata_filename(filename),
            Self::All => is_thumbnail_filename(filename) || is_metadata_filename(filename),
        }
    }
}

/// Outcome of a safe cache clearing or orphan cleanup operation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CacheCleanupReport {
    pub removed_files: usize,
    pub reclaimed_bytes: u64,
    pub skipped_unsafe: usize,
}

/// Scan saved clip storage, thumbnail/metadata cache sizes, and free disk space using the
/// default `cliprs` cache directories.
pub fn scan_storage_usage(clips_dir: &Path) -> StorageUsageReport {
    scan_storage_usage_in(
        clips_dir,
        &default_cache_root(),
        &default_thumbnail_cache_dir(),
    )
}

/// Scan saved clip storage, thumbnail/metadata cache sizes, and free disk space for explicit
/// cache directories (used by tests and custom setups).
pub fn scan_storage_usage_in(
    clips_dir: &Path,
    cache_root: &Path,
    thumb_cache_dir: &Path,
) -> StorageUsageReport {
    let mut report = StorageUsageReport {
        available_disk_bytes: available(clips_dir),
        ..StorageUsageReport::default()
    };

    if let Ok(entries) = fs::read_dir(clips_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata_is_symlink_or_reparse(&meta) || !meta.is_file() {
                continue;
            }
            if is_completed_clip_name(&path) {
                report.clips_count = report.clips_count.saturating_add(1);
                report.clips_bytes = report.clips_bytes.saturating_add(meta.len());
            }
        }
    }

    for dir in cache_dirs_to_visit(cache_root, thumb_cache_dir) {
        let Ok(Some(safe_dir)) = validate_safe_cache_dir(&dir, cache_root) else {
            continue;
        };
        let Ok(entries) = fs::read_dir(&safe_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata_is_symlink_or_reparse(&meta) || !meta.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if is_thumbnail_filename(name) {
                report.thumbnail_cache_count = report.thumbnail_cache_count.saturating_add(1);
                report.thumbnail_cache_bytes =
                    report.thumbnail_cache_bytes.saturating_add(meta.len());
            } else if is_metadata_filename(name) {
                report.metadata_cache_count = report.metadata_cache_count.saturating_add(1);
                report.metadata_cache_bytes =
                    report.metadata_cache_bytes.saturating_add(meta.len());
            }
        }
    }

    report.total_cache_count = report
        .thumbnail_cache_count
        .saturating_add(report.metadata_cache_count);
    report.total_cache_bytes = report
        .thumbnail_cache_bytes
        .saturating_add(report.metadata_cache_bytes);
    report
}

/// Safely clear thumbnail, metadata, or all cache files from the default `cliprs` cache root.
///
/// Never deletes clips, exports, screenshots, config, or credentials.
pub fn clear_cache(scope: CacheClearScope) -> Result<CacheCleanupReport> {
    clear_cache_in(&default_cache_root(), &default_thumbnail_cache_dir(), scope)
}

/// Safely clear cache files matching `scope` inside `thumb_cache_dir` (and optional sibling
/// `<cache_root>/metadata`), refusing symlinks, Windows junctions, and out-of-root paths.
pub fn clear_cache_in(
    cache_root: &Path,
    thumb_cache_dir: &Path,
    scope: CacheClearScope,
) -> Result<CacheCleanupReport> {
    let mut report = CacheCleanupReport::default();
    for dir in cache_dirs_to_visit(cache_root, thumb_cache_dir) {
        let Some(safe_dir) = validate_safe_cache_dir(&dir, cache_root)? else {
            continue;
        };
        let canon_root = fs::canonicalize(cache_root)?;
        for entry in fs::read_dir(&safe_dir)? {
            let entry = entry?;
            let path = entry.path();
            let meta = match fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(_) => {
                    report.skipped_unsafe = report.skipped_unsafe.saturating_add(1);
                    continue;
                }
            };
            if metadata_is_symlink_or_reparse(&meta) {
                report.skipped_unsafe = report.skipped_unsafe.saturating_add(1);
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !scope.matches(name) {
                continue;
            }
            if !parent_strictly_matches(&path, &safe_dir, &canon_root) {
                report.skipped_unsafe = report.skipped_unsafe.saturating_add(1);
                continue;
            }
            let len = meta.len();
            fs::remove_file(&path)?;
            report.removed_files = report.removed_files.saturating_add(1);
            report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(len);
        }
    }
    Ok(report)
}

/// Remove orphaned/stale thumbnail and metadata cache entries that no longer match any existing
/// clip in `clips_dir`.
pub fn clean_orphaned_cache(clips_dir: &Path) -> Result<CacheCleanupReport> {
    clean_orphaned_cache_in(
        clips_dir,
        &default_cache_root(),
        &default_thumbnail_cache_dir(),
    )
}

/// Remove orphaned/stale cache entries inside `thumb_cache_dir` (and optional sibling
/// `<cache_root>/metadata`) that do not match any completed clip currently in `clips_dir`.
///
/// Refuses to run when `clips_dir` does not exist or cannot be read (so a temporarily
/// disconnected drive never wipes valid cache entries), and refuses symlinks, Windows
/// junctions/reparse points, and out-of-root paths.
pub fn clean_orphaned_cache_in(
    clips_dir: &Path,
    cache_root: &Path,
    thumb_cache_dir: &Path,
) -> Result<CacheCleanupReport> {
    let clips_meta = fs::symlink_metadata(clips_dir).map_err(|err| {
        ClipError::InvalidArgument(format!(
            "cannot inspect clips folder before orphan cleanup ({}): {err}",
            clips_dir.display()
        ))
    })?;
    if !clips_meta.is_dir() && !clips_dir.is_dir() {
        return Err(ClipError::InvalidArgument(format!(
            "clips folder is not a directory: {}",
            clips_dir.display()
        )));
    }

    let mut active_keys = HashSet::new();
    for entry in fs::read_dir(clips_dir)? {
        let entry = entry?;
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata_is_symlink_or_reparse(&meta) || !meta.is_file() {
            continue;
        }
        if !is_completed_clip_name(&path) {
            continue;
        }
        let stamp = modified_nanos(&meta).unwrap_or_default();
        active_keys.insert(clip_cache_key(&path, meta.len(), stamp));
    }

    let mut report = CacheCleanupReport::default();
    for dir in cache_dirs_to_visit(cache_root, thumb_cache_dir) {
        let Some(safe_dir) = validate_safe_cache_dir(&dir, cache_root)? else {
            continue;
        };
        let canon_root = fs::canonicalize(cache_root)?;
        for entry in fs::read_dir(&safe_dir)? {
            let entry = entry?;
            let path = entry.path();
            let meta = match fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(_) => {
                    report.skipped_unsafe = report.skipped_unsafe.saturating_add(1);
                    continue;
                }
            };
            if metadata_is_symlink_or_reparse(&meta) {
                report.skipped_unsafe = report.skipped_unsafe.saturating_add(1);
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(key) = cache_key_from_filename(name) else {
                continue;
            };
            if active_keys.contains(key) {
                continue;
            }
            if !parent_strictly_matches(&path, &safe_dir, &canon_root) {
                report.skipped_unsafe = report.skipped_unsafe.saturating_add(1);
                continue;
            }
            let len = meta.len();
            fs::remove_file(&path)?;
            report.removed_files = report.removed_files.saturating_add(1);
            report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(len);
        }
    }
    Ok(report)
}

fn parent_strictly_matches(path: &Path, expected_dir: &Path, allowed_root: &Path) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    let Ok(canon_parent) = fs::canonicalize(parent) else {
        return false;
    };
    canon_parent == expected_dir && canon_parent.starts_with(allowed_root)
}

fn modified_nanos(meta: &fs::Metadata) -> Option<u64> {
    meta.modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos()
        .try_into()
        .ok()
}

// ============================================================================
// Completed Clip Discovery (#4)
// ============================================================================

/// Returns `true` when `path`'s filename denotes a visible, completed `.mp4` or `.webm` clip
/// (excluding hidden files and `.part` / `.tmp` / `.temp` staging files).
fn is_completed_clip_name(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if name.starts_with('.') {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".part")
        || lower.ends_with(".part.mp4")
        || lower.ends_with(".compress.part.mp4")
        || lower.ends_with(".part.webm")
        || lower.ends_with(".tmp")
        || lower.ends_with(".temp")
    {
        return false;
    }
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4") || ext.eq_ignore_ascii_case("webm"))
}

/// Returns `true` when `path` is an existing, non-empty completed `.mp4` or `.webm` clip file.
pub fn is_completed_clip_file(path: &Path) -> bool {
    if !is_completed_clip_name(path) {
        return false;
    }
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() > 0)
}

/// Find the newest completed `.mp4` or `.webm` clip in `output_dir`.
///
/// Ignores hidden files, `.part` / incomplete / temp staging files, empty (0-byte) files,
/// directories, and missing/deleted files. Returns `None` when the folder is missing or empty.
pub fn find_latest_completed_clip(output_dir: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(output_dir).ok()?;
    let mut best: Option<(SystemTime, String, PathBuf)> = None;

    for entry in entries.flatten() {
        let path = entry.path();
        if !is_completed_clip_name(&path) {
            continue;
        }
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() || meta.len() == 0 {
            continue;
        }
        let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();

        let is_newer = match &best {
            None => true,
            Some((best_time, best_name, _)) => (mtime, &name) > (*best_time, best_name),
        };
        if is_newer {
            best = Some((mtime, name, path));
        }
    }

    best.map(|(_, _, path)| path)
}

// ============================================================================
// Screenshot Naming Helpers (#2)
// ============================================================================

/// Sanitize a clip/source stem into a safe cross-platform filename component.
pub fn sanitize_filename_stem(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(64));
    let mut prev_underscore = false;

    for ch in raw.trim().chars() {
        let unsafe_char = ch.is_control()
            || ch.is_whitespace()
            || matches!(
                ch,
                '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' | '\0'
            );
        if unsafe_char {
            if !prev_underscore && !out.is_empty() {
                out.push('_');
                prev_underscore = true;
            }
        } else {
            out.push(ch);
            prev_underscore = ch == '_';
        }
        if out.chars().count() >= 64 {
            break;
        }
    }

    let trimmed = out.trim_matches(|c: char| c == ' ' || c == '.' || c == '_');
    if trimmed.is_empty() {
        "clip".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Build a collision-protected timestamped screenshot path (`<dir>/<stem>_YYYYMMDD_HHMMSS.png`,
/// appending `_1`, `_2`, ... if that filename already exists).
pub fn build_screenshot_path(screenshots_dir: &Path, source_stem: &str) -> PathBuf {
    let stamp = Local::now().format("%Y%m%d_%H%M%S").to_string();
    build_screenshot_path_with_stamp(screenshots_dir, source_stem, &stamp)
}

/// Build a collision-protected screenshot path using an explicit timestamp string.
pub fn build_screenshot_path_with_stamp(
    screenshots_dir: &Path,
    source_stem: &str,
    stamp: &str,
) -> PathBuf {
    let stem = sanitize_filename_stem(source_stem);
    let safe_stamp = sanitize_filename_stem(stamp);
    let base = format!("{stem}_{safe_stamp}");
    let first = screenshots_dir.join(format!("{base}.png"));
    if !first.exists() {
        return first;
    }
    let mut idx = 1u32;
    loop {
        let candidate = screenshots_dir.join(format!("{base}_{idx}.png"));
        if !candidate.exists() {
            return candidate;
        }
        idx = idx.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn checks_space_before_creating_output() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("not-created");
        assert!(available(&folder).is_some());
        assert!(check_export(&folder.join("clip.mp4"), u64::MAX).is_err());
        assert!(!folder.exists());
        assert!(check_bytes(None, 10).is_ok());
        assert!(check_bytes(Some(1024 * 1024 + 10), 10).is_ok());
        assert!(check_bytes(Some(10), 10)
            .unwrap_err()
            .to_string()
            .contains("change the clips folder"));
    }

    #[test]
    fn find_latest_completed_clip_skips_part_temp_empty_and_missing_dirs() {
        let missing = Path::new("/nonexistent/cliprs_missing_output_dir");
        assert_eq!(find_latest_completed_clip(missing), None);

        let dir = tempfile::tempdir().unwrap();
        assert_eq!(find_latest_completed_clip(dir.path()), None);

        let older = dir.path().join("older.mp4");
        fs::write(&older, b"older-mp4-data").unwrap();
        thread::sleep(Duration::from_millis(30));

        let newer = dir.path().join("newer.webm");
        fs::write(&newer, b"newer-webm-data").unwrap();
        thread::sleep(Duration::from_millis(30));

        // Ignored incomplete / hidden / temp / empty files written AFTER `newer.webm`.
        fs::write(dir.path().join("in_progress.mp4.part"), b"partial").unwrap();
        fs::write(dir.path().join("in_progress.part.mp4"), b"partial").unwrap();
        fs::write(dir.path().join("compress.compress.part.mp4"), b"partial").unwrap();
        fs::write(dir.path().join("in_progress.part.webm"), b"partial").unwrap();
        fs::write(dir.path().join(".hidden.mp4"), b"hidden").unwrap();
        fs::write(dir.path().join("empty.mp4"), b"").unwrap();
        fs::write(dir.path().join("notes.txt"), b"hello").unwrap();
        fs::create_dir(dir.path().join("subdir.mp4")).unwrap();

        assert_eq!(find_latest_completed_clip(dir.path()), Some(newer.clone()));

        fs::remove_file(&newer).unwrap();
        assert_eq!(find_latest_completed_clip(dir.path()), Some(older));
    }

    #[test]
    fn screenshot_paths_sanitize_and_avoid_collisions() {
        let dir = tempfile::tempdir().unwrap();
        let p1 =
            build_screenshot_path_with_stamp(dir.path(), "Valorant: Match/1?", "20261228_120000");
        assert_eq!(
            p1.file_name().unwrap().to_string_lossy(),
            "Valorant_Match_1_20261228_120000.png"
        );
        fs::write(&p1, b"png").unwrap();

        let p2 =
            build_screenshot_path_with_stamp(dir.path(), "Valorant: Match/1?", "20261228_120000");
        assert_eq!(
            p2.file_name().unwrap().to_string_lossy(),
            "Valorant_Match_1_20261228_120000_1.png"
        );
        fs::write(&p2, b"png").unwrap();

        let p3 =
            build_screenshot_path_with_stamp(dir.path(), "Valorant: Match/1?", "20261228_120000");
        assert_eq!(
            p3.file_name().unwrap().to_string_lossy(),
            "Valorant_Match_1_20261228_120000_2.png"
        );

        let fallback = build_screenshot_path_with_stamp(dir.path(), "...", "20261228_120000");
        assert_eq!(
            fallback.file_name().unwrap().to_string_lossy(),
            "clip_20261228_120000.png"
        );
    }

    #[test]
    fn cache_scan_clear_and_orphan_cleanup_preserve_non_cache_files() {
        let root = tempfile::tempdir().unwrap();
        let clips_dir = root.path().join("clips");
        let screenshots_dir = clips_dir.join("Screenshots");
        let cache_root = root.path().join("cache").join("cliprs");
        let thumb_dir = cache_root.join("thumbnails");
        fs::create_dir_all(&screenshots_dir).unwrap();
        fs::create_dir_all(&thumb_dir).unwrap();

        let clip = clips_dir.join("match.mp4");
        fs::write(&clip, vec![1u8; 1024]).unwrap();
        let shot = screenshots_dir.join("shot.png");
        fs::write(&shot, b"keep-screenshot").unwrap();
        let config_file = cache_root.join("config.toml");
        fs::write(&config_file, b"keep-config").unwrap();
        let creds_file = cache_root.join("nestrip_credentials.json");
        fs::write(&creds_file, b"keep-creds").unwrap();
        let lock_file = cache_root.join("cliprs.lock");
        fs::write(&lock_file, b"keep-lock").unwrap();

        let meta = fs::metadata(&clip).unwrap();
        let active_key = clip_cache_key(&clip, meta.len(), modified_nanos(&meta).unwrap());
        let active_png = thumb_dir.join(format!("{active_key}.png"));
        let active_probe = thumb_dir.join(format!("{active_key}{METADATA_CACHE_SUFFIX}"));
        let orphan_png = thumb_dir.join("deleted_clip_0123456789abcdef_55_99.png");
        let orphan_probe = thumb_dir.join(format!(
            "deleted_clip_0123456789abcdef_55_99{METADATA_CACHE_SUFFIX}"
        ));
        let stray_mp4 = thumb_dir.join("do_not_delete.mp4");

        fs::write(&active_png, vec![2u8; 100]).unwrap();
        fs::write(&active_probe, vec![3u8; 50]).unwrap();
        fs::write(&orphan_png, vec![4u8; 200]).unwrap();
        fs::write(&orphan_probe, vec![5u8; 75]).unwrap();
        fs::write(&stray_mp4, b"keep-video").unwrap();

        let usage = scan_storage_usage_in(&clips_dir, &cache_root, &thumb_dir);
        assert_eq!(usage.clips_count, 1);
        assert_eq!(usage.clips_bytes, 1024);
        assert_eq!(usage.thumbnail_cache_count, 2);
        assert_eq!(usage.thumbnail_cache_bytes, 300);
        assert_eq!(usage.metadata_cache_count, 2);
        assert_eq!(usage.metadata_cache_bytes, 125);
        assert_eq!(usage.total_cache_count, 4);
        assert_eq!(usage.total_cache_bytes, 425);
        assert!(usage.available_disk_bytes.is_some());

        // Orphan cleanup removes only stale cache files.
        let orphan_report = clean_orphaned_cache_in(&clips_dir, &cache_root, &thumb_dir).unwrap();
        assert_eq!(orphan_report.removed_files, 2);
        assert_eq!(orphan_report.reclaimed_bytes, 275);
        assert!(active_png.exists());
        assert!(active_probe.exists());
        assert!(!orphan_png.exists());
        assert!(!orphan_probe.exists());
        assert!(stray_mp4.exists());

        // Clear thumbnails only.
        let thumb_report =
            clear_cache_in(&cache_root, &thumb_dir, CacheClearScope::Thumbnails).unwrap();
        assert_eq!(thumb_report.removed_files, 1);
        assert_eq!(thumb_report.reclaimed_bytes, 100);
        assert!(!active_png.exists());
        assert!(active_probe.exists());

        // Clear metadata only.
        let meta_report =
            clear_cache_in(&cache_root, &thumb_dir, CacheClearScope::Metadata).unwrap();
        assert_eq!(meta_report.removed_files, 1);
        assert_eq!(meta_report.reclaimed_bytes, 50);
        assert!(!active_probe.exists());

        // Recordings, screenshots, config, credentials, lock, and stray mp4 are ALL preserved.
        assert!(clip.exists());
        assert!(shot.exists());
        assert!(config_file.exists());
        assert!(creds_file.exists());
        assert!(lock_file.exists());
        assert!(stray_mp4.exists());
    }

    #[test]
    fn cache_cleanup_refuses_out_of_root_and_missing_clips_dir() {
        let root = tempfile::tempdir().unwrap();
        let cache_root = root.path().join("cache").join("cliprs");
        let outside_dir = root.path().join("outside");
        fs::create_dir_all(&cache_root).unwrap();
        fs::create_dir_all(&outside_dir).unwrap();
        let victim = outside_dir.join("victim.png");
        fs::write(&victim, b"precious").unwrap();

        assert!(clear_cache_in(&cache_root, &outside_dir, CacheClearScope::All).is_err());
        assert!(victim.exists(), "out-of-root file must never be deleted");

        let missing_clips = root.path().join("unmounted_drive");
        let thumb_dir = cache_root.join("thumbnails");
        fs::create_dir_all(&thumb_dir).unwrap();
        let cached = thumb_dir.join("keep.png");
        fs::write(&cached, b"valid-cache").unwrap();
        assert!(clean_orphaned_cache_in(&missing_clips, &cache_root, &thumb_dir).is_err());
        assert!(
            cached.exists(),
            "missing clips_dir must never cause cache wipe"
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn cache_cleanup_refuses_windows_junction() {
        let root = tempfile::tempdir().unwrap();
        let cache_root = root.path().join("cache").join("cliprs");
        let target_dir = root.path().join("victim_dir");
        fs::create_dir_all(&cache_root).unwrap();
        fs::create_dir_all(&target_dir).unwrap();
        let victim = target_dir.join("do_not_delete.png");
        fs::write(&victim, b"outside-junction").unwrap();

        let junction = cache_root.join("thumbnails");
        let status = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &junction.to_string_lossy(),
                &target_dir.to_string_lossy(),
            ])
            .status()
            .expect("create NTFS junction");
        assert!(status.success(), "mklink /J should succeed");
        assert!(is_symlink_or_reparse_point(&junction));

        let err = clear_cache_in(&cache_root, &junction, CacheClearScope::All);
        assert!(err.is_err(), "junction cache dir must be refused");
        assert!(victim.exists(), "junction target file must be untouched");

        // Remove only the junction link itself before tempdir cleanup.
        let _ = fs::remove_dir(&junction);
    }

    #[cfg(unix)]
    #[test]
    fn cache_cleanup_refuses_unix_symlink() {
        let root = tempfile::tempdir().unwrap();
        let cache_root = root.path().join("cache").join("cliprs");
        let target_dir = root.path().join("victim_dir");
        fs::create_dir_all(&cache_root).unwrap();
        fs::create_dir_all(&target_dir).unwrap();
        let victim = target_dir.join("do_not_delete.png");
        fs::write(&victim, b"outside-symlink").unwrap();

        let link = cache_root.join("thumbnails");
        std::os::unix::fs::symlink(&target_dir, &link).unwrap();
        assert!(is_symlink_or_reparse_point(&link));

        assert!(clear_cache_in(&cache_root, &link, CacheClearScope::All).is_err());
        assert!(victim.exists(), "symlink target file must be untouched");
    }
}
