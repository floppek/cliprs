//! Privacy-respecting manual update checker and 1-click downloader against GitHub Releases.
//!
//! Never performs background startup requests — network access only runs when the user
//! explicitly clicks **Check for updates** or **Update** in **Settings → About**.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crossbeam_channel::{bounded, Receiver};
use serde::Deserialize;

pub const RELEASES_LATEST_API_URL: &str =
    "https://api.github.com/repos/floppek/cliprs/releases/latest";
pub const RELEASES_PAGE_URL: &str = "https://github.com/floppek/cliprs/releases";

/// Release asset descriptor parsed from GitHub Releases API JSON.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ReleaseAsset {
    pub name: String,
    pub browser_download_url: String,
    #[serde(default)]
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckState {
    Idle,
    Checking,
    UpToDate(String),
    UpdateAvailable {
        tag: String,
        url: String,
        asset: Option<ReleaseAsset>,
    },
    Downloading {
        tag: String,
        downloaded: u64,
        total: u64,
    },
    ReadyToRestart(String),
    OpenedInstaller(String),
    Error(String),
}

/// Live download progress handle shared between the background download thread and the UI.
#[derive(Debug, Clone)]
pub struct UpdateDownloadHandle {
    pub downloaded: Arc<AtomicU64>,
    pub total: Arc<AtomicU64>,
    pub rx: Receiver<UpdateCheckState>,
}

#[derive(Debug, Deserialize)]
struct LatestReleaseResponse {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    assets: Vec<ReleaseAsset>,
}

/// Start a one-shot background update check returning a channel that receives the final state.
pub fn spawn_update_check(current_version: &str) -> Receiver<UpdateCheckState> {
    let current = current_version.to_string();
    let (tx, rx) = bounded(1);
    let _ = thread::Builder::new()
        .name("cliprs-update-check".to_string())
        .spawn(move || {
            let result = check_latest_release(&current);
            let _ = tx.send(result);
        });
    rx
}

/// Start downloading and applying `asset` on a background thread.
///
/// - **Windows**: downloads next to `current_exe()`, validates size and `MZ` header, swaps
///   `cliprs.exe` -> `cliprs.exe.old` and moves the new binary into place, then launches the
///   updated binary with `--handoff` and emits [`UpdateCheckState::ReadyToRestart`].
/// - **macOS**: downloads `.dmg` to the user's Downloads folder, opens it, and emits
///   [`UpdateCheckState::OpenedInstaller`].
pub fn spawn_update_download(tag: String, asset: ReleaseAsset) -> UpdateDownloadHandle {
    let downloaded = Arc::new(AtomicU64::new(0));
    let total = Arc::new(AtomicU64::new(asset.size));
    let (tx, rx) = bounded(1);
    let dl_ref = Arc::clone(&downloaded);
    let total_ref = Arc::clone(&total);

    let _ = thread::Builder::new()
        .name("cliprs-update-download".to_string())
        .spawn(move || {
            let result = download_and_apply_asset(&tag, &asset, &dl_ref, &total_ref);
            let _ = tx.send(result);
        });

    UpdateDownloadHandle {
        downloaded,
        total,
        rx,
    }
}

/// Best-effort cleanup of a leftover `.exe.old` backup created during a Windows self-update.
pub fn cleanup_old_binary() {
    #[cfg(target_os = "windows")]
    if let Ok(exe) = std::env::current_exe() {
        let old = old_binary_path(&exe);
        if old.exists() {
            let _ = fs::remove_file(&old);
        }
    }
}

#[cfg(any(target_os = "windows", test))]
fn old_binary_path(exe: &Path) -> PathBuf {
    let name = exe
        .file_name()
        .map(|s| format!("{}.old", s.to_string_lossy()))
        .unwrap_or_else(|| "cliprs.exe.old".to_string());
    exe.with_file_name(name)
}

fn build_update_agent(timeout_secs: u64) -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();

    ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_global(Some(Duration::from_secs(timeout_secs)))
        .build()
        .new_agent()
}

fn check_latest_release(current_version: &str) -> UpdateCheckState {
    let agent = build_update_agent(6);

    let response = agent
        .get(RELEASES_LATEST_API_URL)
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", &format!("cliprs/{current_version}"))
        .call();

    let mut resp = match response {
        Ok(r) => r,
        Err(err) => return UpdateCheckState::Error(format!("Update check failed: {err}")),
    };

    let release: LatestReleaseResponse = match resp.body_mut().read_json() {
        Ok(r) => r,
        Err(err) => return UpdateCheckState::Error(format!("Invalid release metadata: {err}")),
    };

    if is_newer_version(&release.tag_name, current_version) {
        let asset = select_platform_asset(
            &release.assets,
            std::env::consts::OS,
            std::env::consts::ARCH,
        );
        UpdateCheckState::UpdateAvailable {
            tag: release.tag_name,
            url: if release.html_url.starts_with("https://") {
                release.html_url
            } else {
                RELEASES_PAGE_URL.to_string()
            },
            asset,
        }
    } else {
        UpdateCheckState::UpToDate(current_version.to_string())
    }
}

fn download_and_apply_asset(
    tag: &str,
    asset: &ReleaseAsset,
    downloaded: &AtomicU64,
    total: &AtomicU64,
) -> UpdateCheckState {
    if !asset.browser_download_url.starts_with("https://") {
        return UpdateCheckState::Error("Refusing non-HTTPS update URL".to_string());
    }

    let target_dir = match resolve_download_dir(&asset.name) {
        Ok(dir) => dir,
        Err(msg) => return UpdateCheckState::Error(msg),
    };
    #[cfg_attr(target_os = "windows", allow(unused_variables))]
    let dest_path = target_dir.join(sanitize_asset_filename(&asset.name));
    let part_path = target_dir.join(format!(
        ".{}.{}.part",
        sanitize_asset_filename(&asset.name),
        std::process::id()
    ));

    let agent = build_update_agent(120);
    let resp = match agent
        .get(&asset.browser_download_url)
        .header("User-Agent", concat!("cliprs/", env!("CARGO_PKG_VERSION")))
        .call()
    {
        Ok(r) => r,
        Err(err) => return UpdateCheckState::Error(format!("Download failed: {err}")),
    };

    if let Some(len) = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
    {
        if len > 0 {
            total.store(len, Ordering::Relaxed);
        }
    }

    let mut reader = resp.into_body().into_reader();
    let mut file = match File::create(&part_path) {
        Ok(f) => f,
        Err(err) => return UpdateCheckState::Error(format!("Cannot create update file: {err}")),
    };

    let mut buf = [0u8; 64 * 1024];
    let mut written: u64 = 0;
    let mut magic = [0u8; 2];
    let mut magic_len = 0usize;

    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if magic_len < 2 {
                    let take = (2 - magic_len).min(n);
                    magic[magic_len..magic_len + take].copy_from_slice(&buf[..take]);
                    magic_len += take;
                }
                if let Err(err) = file.write_all(&buf[..n]) {
                    let _ = fs::remove_file(&part_path);
                    return UpdateCheckState::Error(format!("Failed writing update: {err}"));
                }
                written += n as u64;
                downloaded.store(written, Ordering::Relaxed);
            }
            Err(err) => {
                let _ = fs::remove_file(&part_path);
                return UpdateCheckState::Error(format!("Download interrupted: {err}"));
            }
        }
    }
    if let Err(err) = file.flush() {
        let _ = fs::remove_file(&part_path);
        return UpdateCheckState::Error(format!("Failed finalizing update: {err}"));
    }
    drop(file);

    if asset.size > 0 && written != asset.size {
        let _ = fs::remove_file(&part_path);
        return UpdateCheckState::Error(format!(
            "Incomplete download ({written} / {} bytes)",
            asset.size
        ));
    }

    #[cfg(target_os = "windows")]
    {
        if magic_len < 2 || &magic != b"MZ" {
            let _ = fs::remove_file(&part_path);
            return UpdateCheckState::Error(
                "Downloaded file is not a valid Windows executable".to_string(),
            );
        }
        apply_windows_update(&part_path, tag)
    }

    #[cfg(target_os = "macos")]
    {
        let _ = magic;
        let _ = magic_len;
        let _ = tag;
        if let Err(err) = fs::rename(&part_path, &dest_path) {
            let _ = fs::remove_file(&part_path);
            return UpdateCheckState::Error(format!("Failed saving installer: {err}"));
        }
        let _ = std::process::Command::new("open").arg(&dest_path).spawn();
        let file_name = dest_path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| asset.name.clone());
        UpdateCheckState::OpenedInstaller(file_name)
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = magic;
        let _ = magic_len;
        let _ = dest_path;
        let _ = part_path;
        let _ = tag;
        UpdateCheckState::Error(
            "In-app updates are only supported on Windows and macOS".to_string(),
        )
    }
}

#[cfg(target_os = "windows")]
fn apply_windows_update(downloaded_exe: &Path, tag: &str) -> UpdateCheckState {
    let current_exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(err) => {
            let _ = fs::remove_file(downloaded_exe);
            return UpdateCheckState::Error(format!("Cannot locate current executable: {err}"));
        }
    };
    let backup_exe = old_binary_path(&current_exe);
    let _ = fs::remove_file(&backup_exe);

    if let Err(err) = fs::rename(&current_exe, &backup_exe) {
        let _ = fs::remove_file(downloaded_exe);
        return UpdateCheckState::Error(format!(
            "Cannot replace running executable (try downloading from GitHub): {err}"
        ));
    }

    if let Err(err) = fs::rename(downloaded_exe, &current_exe) {
        // Restore original binary if moving the new executable into place failed.
        let _ = fs::rename(&backup_exe, &current_exe);
        let _ = fs::remove_file(downloaded_exe);
        return UpdateCheckState::Error(format!("Failed installing update: {err}"));
    }

    let mut cmd = std::process::Command::new(&current_exe);
    cmd.arg("--handoff");
    if let Err(err) = cmd.spawn() {
        return UpdateCheckState::Error(format!("Updated to {tag}, please restart cliprs: {err}"));
    }

    UpdateCheckState::ReadyToRestart(tag.to_string())
}

fn resolve_download_dir(asset_name: &str) -> Result<PathBuf, String> {
    #[cfg(target_os = "windows")]
    {
        let _ = asset_name;
        let exe = std::env::current_exe().map_err(|e| format!("Cannot locate executable: {e}"))?;
        let dir = exe
            .parent()
            .ok_or_else(|| "Cannot determine install folder".to_string())?;
        Ok(dir.to_path_buf())
    }
    #[cfg(target_os = "macos")]
    {
        let _ = asset_name;
        directories::UserDirs::new()
            .and_then(|u| u.download_dir().map(Path::to_path_buf))
            .ok_or_else(|| "Cannot locate Downloads folder".to_string())
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = asset_name;
        Ok(std::env::temp_dir())
    }
}

fn sanitize_asset_filename(name: &str) -> String {
    let base = Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("cliprs-update");
    base.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Choose the matching platform installer/binary from GitHub Release assets.
pub fn select_platform_asset(
    assets: &[ReleaseAsset],
    os: &str,
    arch: &str,
) -> Option<ReleaseAsset> {
    assets
        .iter()
        .find(|asset| {
            if !asset.browser_download_url.starts_with("https://") {
                return false;
            }
            let lower = asset.name.to_ascii_lowercase();
            match os {
                "windows" => {
                    let arch_ok = match arch {
                        "x86_64" => lower.contains("x86_64") || lower.contains("x64"),
                        "aarch64" => lower.contains("arm64") || lower.contains("aarch64"),
                        _ => false,
                    };
                    lower.contains("windows") && lower.ends_with(".exe") && arch_ok
                }
                "macos" => {
                    let arch_ok = match arch {
                        "aarch64" => lower.contains("arm64") || lower.contains("aarch64"),
                        "x86_64" => lower.contains("x86_64") || lower.contains("x64"),
                        _ => false,
                    };
                    lower.contains("macos") && lower.ends_with(".dmg") && arch_ok
                }
                _ => false,
            }
        })
        .cloned()
}

/// Parse a `vX.Y.Z` / `X.Y.Z` tag (ignoring pre-release suffixes) into `(major, minor, patch)`.
pub fn parse_semver(version: &str) -> Option<(u32, u32, u32)> {
    let trimmed = version.trim().trim_start_matches(['v', 'V']);
    let core = trimmed.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    Some((major, minor, patch))
}

/// Returns `true` when `candidate` is strictly newer than `current`.
pub fn is_newer_version(candidate: &str, current: &str) -> bool {
    match (parse_semver(candidate), parse_semver(current)) {
        (Some(c), Some(cur)) => c > cur,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_comparison_handles_v_prefix_and_prerelease() {
        assert_eq!(parse_semver("v0.3.2"), Some((0, 3, 2)));
        assert_eq!(parse_semver("0.4.0-beta.1"), Some((0, 4, 0)));
        assert!(is_newer_version("v0.3.3", "0.3.2"));
        assert!(is_newer_version("v0.4.0", "0.3.9"));
        assert!(!is_newer_version("v0.3.2", "0.3.2"));
        assert!(!is_newer_version("v0.3.1", "0.3.2"));
        assert!(!is_newer_version("invalid", "0.3.2"));
    }

    #[test]
    fn update_agent_uses_native_tls_provider() {
        let agent = build_update_agent(6);
        assert_eq!(
            agent.config().tls_config().provider(),
            ureq::tls::TlsProvider::NativeTls
        );
    }

    #[test]
    fn select_platform_asset_matches_windows_exe_and_macos_dmg() {
        let assets = vec![
            ReleaseAsset {
                name: "cliprs-v0.3.3-windows-x86_64.exe".to_string(),
                browser_download_url: "https://github.com/floppek/cliprs/releases/download/v0.3.3/cliprs-v0.3.3-windows-x86_64.exe".to_string(),
                size: 20_000_000,
            },
            ReleaseAsset {
                name: "cliprs-v0.3.3-macos-arm64.dmg".to_string(),
                browser_download_url: "https://github.com/floppek/cliprs/releases/download/v0.3.3/cliprs-v0.3.3-macos-arm64.dmg".to_string(),
                size: 9_000_000,
            },
            ReleaseAsset {
                name: "SHA256SUMS-macos.txt".to_string(),
                browser_download_url: "https://github.com/floppek/cliprs/releases/download/v0.3.3/SHA256SUMS-macos.txt".to_string(),
                size: 96,
            },
        ];

        assert_eq!(
            select_platform_asset(&assets, "windows", "x86_64")
                .as_ref()
                .map(|a| a.name.as_str()),
            Some("cliprs-v0.3.3-windows-x86_64.exe")
        );
        assert_eq!(
            select_platform_asset(&assets, "macos", "aarch64")
                .as_ref()
                .map(|a| a.name.as_str()),
            Some("cliprs-v0.3.3-macos-arm64.dmg")
        );
        assert!(select_platform_asset(&assets, "linux", "x86_64").is_none());
    }

    #[test]
    fn old_binary_path_appends_old_suffix() {
        assert_eq!(
            old_binary_path(Path::new(r"C:\Apps\cliprs.exe")),
            PathBuf::from(r"C:\Apps\cliprs.exe.old")
        );
    }
}
