//! Unified `ffmpeg` and `ffprobe` executable discovery across all `cliprs` crates.
//!
//! macOS `.app` bundles launched from Finder or Spotlight inherit a minimal `PATH`
//! (`/usr/bin:/bin:/usr/sbin:/sbin`) that excludes Homebrew (`/opt/homebrew/bin`,
//! `/usr/local/bin`) and MacPorts (`/opt/local/bin`). Centralizing discovery here ensures
//! capture, video/audio encoding, thumbnails, playback, trimming, and compression all resolve
//! the same binary consistently.
//!
//! Search order:
//! 1. Explicit environment override (`CLIPRS_FFMPEG` / `CLIPRS_FFPROBE`) if non-empty and executable.
//! 2. Bundled sibling next to `std::env::current_exe()` (e.g. `Cliprs.app/Contents/MacOS/ffmpeg`).
//! 3. `PATH` entries via [`std::env::split_paths`].
//! 4. Well-known Unix/macOS install locations (`/opt/homebrew/bin`, `/usr/local/bin`,
//!    `/opt/local/bin`, `/usr/bin`).

use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Force English (`C` / POSIX) diagnostic messages on spawned external tools (`ffmpeg`,
/// `ffprobe`, `pactl`, `parec`, etc.) so CLI errors never appear in a localized OS language.
pub fn force_english_locale(cmd: &mut Command) -> &mut Command {
    cmd.env("LC_ALL", "C")
        .env("LANG", "C")
        .env("LC_MESSAGES", "C")
}

#[cfg(not(windows))]
const UNIX_FFMPEG_FALLBACKS: &[&str] = &[
    "/opt/homebrew/bin/ffmpeg",
    "/usr/local/bin/ffmpeg",
    "/opt/local/bin/ffmpeg",
    "/usr/bin/ffmpeg",
];

#[cfg(not(windows))]
const UNIX_FFPROBE_FALLBACKS: &[&str] = &[
    "/opt/homebrew/bin/ffprobe",
    "/usr/local/bin/ffprobe",
    "/opt/local/bin/ffprobe",
    "/usr/bin/ffprobe",
];

#[cfg(windows)]
const UNIX_FFMPEG_FALLBACKS: &[&str] = &[];

#[cfg(windows)]
const UNIX_FFPROBE_FALLBACKS: &[&str] = &[];

/// Locate an executable `ffmpeg` binary using `CLIPRS_FFMPEG`, app-bundle sibling lookup,
/// `PATH`, and well-known Unix/macOS package-manager directories.
pub fn find_ffmpeg() -> Option<PathBuf> {
    let bin_name = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    let exe_dir = env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));

    find_binary_in(
        env::var_os("CLIPRS_FFMPEG"),
        exe_dir.as_deref(),
        env::var_os("PATH"),
        bin_name,
        UNIX_FFMPEG_FALLBACKS,
    )
}

/// Locate an executable `ffprobe` binary using `CLIPRS_FFPROBE`, app-bundle sibling lookup,
/// `PATH`, and well-known Unix/macOS package-manager directories.
pub fn find_ffprobe() -> Option<PathBuf> {
    let bin_name = if cfg!(windows) {
        "ffprobe.exe"
    } else {
        "ffprobe"
    };
    let exe_dir = env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));

    find_binary_in(
        env::var_os("CLIPRS_FFPROBE"),
        exe_dir.as_deref(),
        env::var_os("PATH"),
        bin_name,
        UNIX_FFPROBE_FALLBACKS,
    )
}

fn find_binary_in(
    env_override: Option<OsString>,
    exe_dir: Option<&Path>,
    path_var: Option<OsString>,
    bin_name: &str,
    fallback_paths: &[&str],
) -> Option<PathBuf> {
    // 1. Explicit environment override (`CLIPRS_FFMPEG` / `CLIPRS_FFPROBE`).
    if let Some(raw) = env_override {
        let is_blank = raw.is_empty() || raw.to_string_lossy().trim().is_empty();
        if !is_blank {
            let candidate = PathBuf::from(&raw);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }

    // 2. Sibling binary bundled next to `current_exe()` (e.g. `Cliprs.app/Contents/MacOS/`).
    if let Some(dir) = exe_dir {
        let sibling = dir.join(bin_name);
        if is_executable_file(&sibling) {
            return Some(sibling);
        }
    }

    // 3. Standard `PATH` lookup.
    if let Some(paths) = path_var {
        for dir in env::split_paths(&paths) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let candidate = dir.join(bin_name);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }

    // 4. Well-known Unix/macOS install locations (Homebrew Apple Silicon/Intel, MacPorts, system).
    for fallback in fallback_paths {
        let candidate = Path::new(fallback);
        if is_executable_file(candidate) {
            return Some(candidate.to_path_buf());
        }
    }

    None
}

/// Returns `true` if `path` exists (following symlinks), is a regular file, and on Unix has at
/// least one execute permission bit set.
fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && (meta.permissions().mode() & 0o111) != 0
    }

    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use tempfile::tempdir;

    fn create_test_binary(dir: &Path, name: &str, executable: bool) -> PathBuf {
        let path = dir.join(name);
        let _ = File::create(&path).expect("create test binary file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if executable { 0o755 } else { 0o644 };
            fs::set_permissions(&path, fs::Permissions::from_mode(mode))
                .expect("set test permissions");
        }
        #[cfg(not(unix))]
        let _ = executable;
        path
    }

    #[test]
    fn respects_full_search_precedence_env_sibling_path_fallback() {
        let env_dir = tempdir().expect("env tempdir");
        let exe_dir = tempdir().expect("exe tempdir");
        let path_dir = tempdir().expect("path tempdir");
        let fallback_dir = tempdir().expect("fallback tempdir");

        let bin_name = if cfg!(windows) {
            "ffmpeg.exe"
        } else {
            "ffmpeg"
        };

        let env_bin = create_test_binary(env_dir.path(), "custom-ffmpeg", true);
        let sibling_bin = create_test_binary(exe_dir.path(), bin_name, true);
        let path_bin = create_test_binary(path_dir.path(), bin_name, true);
        let fallback_bin = create_test_binary(fallback_dir.path(), bin_name, true);
        let fallback_str = fallback_bin.to_string_lossy().into_owned();
        let fallbacks = [fallback_str.as_str()];

        let path_var = env::join_paths([path_dir.path()]).expect("join PATH");

        // 1. Env override wins over sibling, PATH, and fallback.
        let found = find_binary_in(
            Some(env_bin.clone().into_os_string()),
            Some(exe_dir.path()),
            Some(path_var.clone()),
            bin_name,
            &fallbacks,
        );
        assert_eq!(found, Some(env_bin));

        // 2. Missing/blank env override falls through to sibling next to current_exe().
        let found = find_binary_in(
            Some(OsString::from("   ")),
            Some(exe_dir.path()),
            Some(path_var.clone()),
            bin_name,
            &fallbacks,
        );
        assert_eq!(found, Some(sibling_bin.clone()));

        let found = find_binary_in(
            Some(OsString::from("/definitely/missing/cliprs-ffmpeg-binary")),
            Some(exe_dir.path()),
            Some(path_var.clone()),
            bin_name,
            &fallbacks,
        );
        assert_eq!(found, Some(sibling_bin));

        // 3. Without sibling, PATH entry wins over fallback.
        let empty_exe_dir = tempdir().expect("empty exe tempdir");
        let found = find_binary_in(
            None,
            Some(empty_exe_dir.path()),
            Some(path_var),
            bin_name,
            &fallbacks,
        );
        assert_eq!(found, Some(path_bin));

        // 4. With minimal Finder PATH (no ffmpeg in PATH), fallback directory is discovered.
        let minimal_path_dir = tempdir().expect("minimal path tempdir");
        let minimal_path = env::join_paths([minimal_path_dir.path()]).expect("join minimal PATH");
        let found = find_binary_in(
            None,
            Some(empty_exe_dir.path()),
            Some(minimal_path),
            bin_name,
            &fallbacks,
        );
        assert_eq!(found, Some(fallback_bin));

        // 5. Nothing available returns None cleanly.
        let found = find_binary_in(None, Some(empty_exe_dir.path()), None, bin_name, &[]);
        assert_eq!(found, None);
    }

    #[cfg(unix)]
    #[test]
    fn skips_non_executable_files_on_unix() {
        let bad_dir = tempdir().expect("bad tempdir");
        let good_dir = tempdir().expect("good tempdir");

        let _non_exec = create_test_binary(bad_dir.path(), "ffprobe", false);
        let exec = create_test_binary(good_dir.path(), "ffprobe", true);

        let path_var = env::join_paths([bad_dir.path(), good_dir.path()]).expect("join PATH");
        let found = find_binary_in(None, None, Some(path_var), "ffprobe", &[]);
        assert_eq!(found, Some(exec));
    }

    #[test]
    fn public_find_helpers_never_panic() {
        let _ = find_ffmpeg();
        let _ = find_ffprobe();
    }
}
