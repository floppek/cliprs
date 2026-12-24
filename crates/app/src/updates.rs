//! Privacy-respecting manual update checker against GitHub Releases.
//!
//! Never performs background startup requests — network access only runs when the user
//! explicitly clicks **Check for updates** in **Settings → About**.

use std::thread;
use std::time::Duration;

use crossbeam_channel::{bounded, Receiver};
use serde::Deserialize;

pub const RELEASES_LATEST_API_URL: &str =
    "https://api.github.com/repos/floppek/cliprs/releases/latest";
pub const RELEASES_PAGE_URL: &str = "https://github.com/floppek/cliprs/releases";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckState {
    Idle,
    Checking,
    UpToDate(String),
    UpdateAvailable { tag: String, url: String },
    Error(String),
}

#[derive(Debug, Deserialize)]
struct LatestReleaseResponse {
    tag_name: String,
    html_url: String,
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

fn build_update_agent() -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();

    ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_global(Some(Duration::from_secs(6)))
        .build()
        .new_agent()
}

fn check_latest_release(current_version: &str) -> UpdateCheckState {
    let agent = build_update_agent();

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
        UpdateCheckState::UpdateAvailable {
            tag: release.tag_name,
            url: if release.html_url.starts_with("https://") {
                release.html_url
            } else {
                RELEASES_PAGE_URL.to_string()
            },
        }
    } else {
        UpdateCheckState::UpToDate(current_version.to_string())
    }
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
        let agent = build_update_agent();
        assert_eq!(
            agent.config().tls_config().provider(),
            ureq::tls::TlsProvider::NativeTls
        );
    }
}
