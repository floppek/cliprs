//! `nest.rip` OAuth 2.0 loopback authentication and streaming clip upload client.
//!
//! Implements the `nest.rip` OpenAPI 3.0.3 endpoints using pure-Rust `ureq` + OS native TLS
//! (`Security.framework` on macOS, `SChannel` on Windows):
//! - `POST /oauth/token` (`authorization_code` & `refresh_token`)
//! - `GET /oauth/userinfo` (`identify`)
//! - `GET /files/folders` (`uploads.read`)
//! - `GET /files/info` (`uploads.read`)
//! - `POST /files/upload` (`uploads.write`, streaming `multipart/form-data` with progress)
//!
//! Security guarantees:
//! - Secrets (`client_secret`, `access_token`, `refresh_token`, `api_key`, `Authorization` header)
//!   are NEVER logged and NEVER printed by `Debug`.
//! - Credentials are stored separately from `config.toml` in a restricted sibling file
//!   (`nestrip_credentials.json`, written atomically with `0600` mode on Unix).
//! - OAuth `state` tokens and multipart boundaries are generated with OS CSPRNG (`getrandom`),
//!   and `state` verification uses constant-time byte comparison.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Cursor, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use chrono::Utc;
use cliprs_common::{ClipError, NestripAuthMode, NestripConfig, Result};
use crossbeam_channel::{bounded, Receiver, RecvTimeoutError};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};

use crate::platform::open_url_in_browser;

/// OAuth 2.0 scopes requested from `nest.rip`.
pub const NESTRIP_OAUTH_SCOPES: &str = "identify uploads.read uploads.write";

/// Filename of the restricted sibling credentials store next to `config.toml`.
pub const NESTRIP_CREDENTIALS_FILENAME: &str = "nestrip_credentials.json";

/// Default timeout waiting for the user to finish OAuth sign-in in their browser (5 minutes).
const DEFAULT_OAUTH_TIMEOUT: Duration = Duration::from_secs(300);

/// Loopback accept poll interval when waiting for the OAuth callback.
const OAUTH_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Refresh OAuth access tokens proactively when within 60 seconds of expiry.
const TOKEN_REFRESH_MARGIN_SECS: i64 = 60;

/// Maximum incoming loopback HTTP request header size accepted on `/callback`.
const MAX_CALLBACK_REQUEST_BYTES: usize = 16 * 1024;

/// User-Agent header sent on all `nest.rip` HTTP requests.
const USER_AGENT: &str = concat!("cliprs/", env!("CARGO_PKG_VERSION"));

fn deserialize_null_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

fn deserialize_opt_string_or_number<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match value {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) => Some(s),
        Some(serde_json::Value::Number(n)) => Some(n.to_string()),
        Some(other) => Some(other.to_string()),
    })
}

/// User profile returned by `GET /oauth/userinfo` (`identify` scope).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NestripUser {
    #[serde(deserialize_with = "deserialize_opt_string_or_number")]
    pub sub: Option<String>,
    pub name: Option<String>,
    pub nickname: Option<String>,
    pub preferred_username: Option<String>,
    pub email: Option<String>,
    pub picture: Option<String>,
    pub profile: Option<String>,
    pub role: Option<String>,
    pub discord: Option<serde_json::Value>,
}

impl NestripUser {
    /// Best available display name for UI account badges and CLI output.
    pub fn display_name(&self) -> &str {
        self.preferred_username
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| self.nickname.as_deref().filter(|s| !s.trim().is_empty()))
            .or_else(|| self.name.as_deref().filter(|s| !s.trim().is_empty()))
            .or_else(|| self.email.as_deref().filter(|s| !s.trim().is_empty()))
            .or_else(|| self.sub.as_deref().filter(|s| !s.trim().is_empty()))
            .unwrap_or("nest.rip user")
    }
}

/// Folder metadata returned by `GET /files/folders` (`uploads.read` scope).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct NestripFolder {
    #[serde(deserialize_with = "deserialize_null_default")]
    pub id: String,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub name: String,
    pub slug: Option<String>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub file_count: u64,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub public: bool,
}

/// Storage and quota summary returned by `GET /files/info` (`uploads.read` scope).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct NestripFileStats {
    #[serde(deserialize_with = "deserialize_null_default")]
    pub total_files: u64,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub total_size: u64,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub used_quota: u64,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub max_quota: u64,
}

impl NestripFileStats {
    /// Fractional storage quota utilization (`0.0..=1.0`), or `None` if `max_quota == 0`.
    pub fn quota_fraction(&self) -> Option<f32> {
        if self.max_quota == 0 {
            return None;
        }
        Some((self.used_quota as f64 / self.max_quota as f64).clamp(0.0, 1.0) as f32)
    }
}

/// Successful response payload returned by `POST /files/upload` (`uploads.write` scope).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NestripUploadResponse {
    #[serde(rename = "fileName", deserialize_with = "deserialize_null_default")]
    pub file_name: String,
    #[serde(rename = "cdnFileName", deserialize_with = "deserialize_null_default")]
    pub cdn_file_name: String,
    #[serde(
        rename = "deletionURL",
        alias = "deletionUrl",
        deserialize_with = "deserialize_null_default"
    )]
    pub deletion_url: String,
    #[serde(
        rename = "fileURL",
        alias = "fileUrl",
        deserialize_with = "deserialize_null_default"
    )]
    pub file_url: String,
    #[serde(
        rename = "accessibleURL",
        alias = "accessibleUrl",
        deserialize_with = "deserialize_null_default"
    )]
    pub accessible_url: String,
}

impl NestripUploadResponse {
    /// Preferred shareable URL (`accessibleURL`, falling back to `fileURL`).
    pub fn best_share_url(&self) -> &str {
        if !self.accessible_url.trim().is_empty() {
            self.accessible_url.trim()
        } else {
            self.file_url.trim()
        }
    }
}

/// OAuth 2.0 token response returned by `POST /oauth/token`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NestripTokenResponse {
    pub access_token: String,
    #[serde(default)]
    pub token_type: Option<String>,
    #[serde(default)]
    pub expires_in: Option<u64>,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
}

impl fmt::Debug for NestripTokenResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NestripTokenResponse")
            .field("access_token", &redact_str(&self.access_token))
            .field("token_type", &self.token_type)
            .field("expires_in", &self.expires_in)
            .field("refresh_token", &redact_opt(self.refresh_token.as_deref()))
            .field("scope", &self.scope)
            .finish()
    }
}

/// Secret credentials and cached account metadata stored in `nestrip_credentials.json`.
///
/// Implements a redacted [`fmt::Debug`] so secrets never appear in logs or panic output.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NestripCredentials {
    pub client_secret: String,
    pub access_token: Option<String>,
    pub refresh_token: Option<String>,
    pub expires_at_utc: Option<i64>,
    pub scope: Option<String>,
    pub api_key: String,
    pub user: Option<NestripUser>,
    pub stats: Option<NestripFileStats>,
}

impl fmt::Debug for NestripCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NestripCredentials")
            .field("client_secret", &redact_str(&self.client_secret))
            .field("access_token", &redact_opt(self.access_token.as_deref()))
            .field("refresh_token", &redact_opt(self.refresh_token.as_deref()))
            .field("expires_at_utc", &self.expires_at_utc)
            .field("scope", &self.scope)
            .field("api_key", &redact_str(&self.api_key))
            .field("user", &self.user)
            .field("stats", &self.stats)
            .finish()
    }
}

impl NestripCredentials {
    /// Load credentials from `path`, returning defaults when the file does not exist yet.
    pub fn load_or_default(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)?;
        let creds: Self = serde_json::from_str(&raw)?;
        Ok(creds)
    }

    /// Atomically persist credentials as pretty JSON, using `0600` permissions on Unix.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }

        let payload = serde_json::to_vec_pretty(self)?;
        let suffix = generate_random_hex(8)?;
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(NESTRIP_CREDENTIALS_FILENAME);
        let tmp_name = format!(".{file_name}.{}.{suffix}.tmp", std::process::id());
        let tmp_path = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
            _ => PathBuf::from(tmp_name),
        };

        let write_result = (|| -> io::Result<()> {
            let mut file = create_restricted_file(&tmp_path)?;
            file.write_all(&payload)?;
            file.sync_all()?;
            drop(file);
            enforce_restricted_permissions(&tmp_path)?;
            fs::rename(&tmp_path, path)?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(ClipError::Io(err));
        }

        Ok(())
    }

    /// Returns `true` when usable credentials exist for `mode`.
    pub fn is_connected(&self, mode: NestripAuthMode) -> bool {
        match mode {
            NestripAuthMode::OAuth => {
                self.access_token
                    .as_deref()
                    .is_some_and(|t| !t.trim().is_empty())
                    || self
                        .refresh_token
                        .as_deref()
                        .is_some_and(|t| !t.trim().is_empty())
            }
            NestripAuthMode::ApiKey => !self.api_key.trim().is_empty(),
        }
    }

    /// Returns `true` if the access token is absent or expires within `margin_secs` of `now_utc`.
    pub fn is_access_token_expiring_soon(&self, now_utc: i64, margin_secs: i64) -> bool {
        if self
            .access_token
            .as_deref()
            .is_none_or(|t| t.trim().is_empty())
        {
            return true;
        }
        self.expires_at_utc
            .is_some_and(|exp| now_utc.saturating_add(margin_secs) >= exp)
    }

    /// Update stored tokens and expiry metadata from a `POST /oauth/token` response.
    pub fn apply_token_response(&mut self, token: NestripTokenResponse, now_utc: i64) {
        self.access_token = Some(token.access_token);
        if let Some(refresh) = token.refresh_token.filter(|s| !s.trim().is_empty()) {
            self.refresh_token = Some(refresh);
        }
        self.expires_at_utc = token
            .expires_in
            .map(|secs| now_utc.saturating_add(i64::try_from(secs).unwrap_or(i64::MAX)));
        if let Some(scope) = token.scope.filter(|s| !s.trim().is_empty()) {
            self.scope = Some(scope);
        }
    }

    /// Clear OAuth session tokens and cached account data while keeping `client_secret` & `api_key`.
    pub fn clear_tokens(&mut self) {
        self.access_token = None;
        self.refresh_token = None;
        self.expires_at_utc = None;
        self.scope = None;
        self.user = None;
        self.stats = None;
    }

    /// Wipe every stored credential and cached account field.
    pub fn clear_all(&mut self) {
        *self = Self::default();
    }
}

/// Resolve the restricted sibling credentials file path next to `config_path`.
pub fn credentials_path_for_config(config_path: &Path) -> PathBuf {
    match config_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(NESTRIP_CREDENTIALS_FILENAME),
        _ => PathBuf::from(NESTRIP_CREDENTIALS_FILENAME),
    }
}

/// Combined user profile, folder list, and storage quota returned after verifying a connection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NestripAccountSummary {
    pub user: Option<NestripUser>,
    pub folders: Vec<NestripFolder>,
    pub stats: Option<NestripFileStats>,
}

/// Final payload delivered by [`OAuthFlowHandle`] once OAuth sign-in finishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthFlowResult {
    pub credentials: NestripCredentials,
    pub summary: NestripAccountSummary,
}

/// Handle controlling an active loopback OAuth 2.0 browser sign-in flow.
///
/// Dropping the handle automatically cancels any pending loopback listener and releases the port.
pub struct OAuthFlowHandle {
    pub rx: Receiver<Result<OAuthFlowResult>>,
    authorize_url: String,
    redirect_uri: String,
    local_port: u16,
    cancel_flag: Arc<AtomicBool>,
    cancel_signal: Arc<(Mutex<bool>, Condvar)>,
    port_released: Arc<(Mutex<bool>, Condvar)>,
}

impl fmt::Debug for OAuthFlowHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthFlowHandle")
            .field("local_port", &self.local_port)
            .field("redirect_uri", &self.redirect_uri)
            .field("cancelled", &self.cancel_flag.load(Ordering::SeqCst))
            .finish()
    }
}

impl OAuthFlowHandle {
    /// Access the completion channel receiver.
    pub fn receiver(&self) -> &Receiver<Result<OAuthFlowResult>> {
        &self.rx
    }

    /// Non-blocking poll for OAuth flow completion (ideal for `egui` frame updates).
    pub fn try_recv(&self) -> Option<Result<OAuthFlowResult>> {
        self.rx.try_recv().ok()
    }

    /// Blocking wait for completion up to `timeout`.
    pub fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> std::result::Result<Result<OAuthFlowResult>, RecvTimeoutError> {
        self.rx.recv_timeout(timeout)
    }

    /// The full `nest.rip` browser authorization URL opened for the user.
    pub fn authorize_url(&self) -> &str {
        &self.authorize_url
    }

    /// The local loopback redirect URI bound for this OAuth flow.
    pub fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }

    /// Bound loopback TCP port on `127.0.0.1`.
    pub fn local_port(&self) -> u16 {
        self.local_port
    }

    /// Cancel the OAuth flow and wait briefly until the local loopback TCP port is released.
    pub fn cancel(&self) {
        self.cancel_flag.store(true, Ordering::SeqCst);
        {
            let (lock, cv) = &*self.cancel_signal;
            if let Ok(mut cancelled) = lock.lock() {
                *cancelled = true;
            }
            cv.notify_all();
        }

        // Wait until the worker drops `TcpListener` (typically < 1 ms).
        let (lock, cv) = &*self.port_released;
        if let Ok(mut released) = lock.lock() {
            let deadline = Instant::now() + Duration::from_millis(500);
            while !*released {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                match cv.wait_timeout(released, rem) {
                    Ok((guard, _)) => released = guard,
                    Err(_) => break,
                }
            }
        }
    }
}

impl Drop for OAuthFlowHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// RFC 3986 percent-encoding (unreserved characters `A-Z a-z 0-9 - . _ ~` are kept verbatim).
pub fn percent_encode_rfc3986(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~');
        if unreserved {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(b >> 4)]));
            out.push(char::from(HEX[usize::from(b & 0x0F)]));
        }
    }
    out
}

/// Decode a URL query parameter value (`+` -> space, `%XX` -> raw UTF-8 bytes).
pub fn percent_decode_form_value(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Build the `nest.rip` OAuth 2.0 browser authorization URL with RFC 3986 encoded parameters.
pub fn build_authorize_url(config: &NestripConfig, state: &str) -> Result<String> {
    config.validate()?;

    let client_id = config.client_id.trim();
    if client_id.is_empty() {
        return Err(ClipError::Config(
            "nest.rip OAuth Client ID must not be empty".to_string(),
        ));
    }

    let state = state.trim();
    if state.is_empty() {
        return Err(ClipError::InvalidArgument(
            "OAuth state token must not be empty".to_string(),
        ));
    }

    let base = config.authorize_url();
    let sep = if base.contains('?') { '&' } else { '?' };
    let redirect_uri = config.redirect_uri();

    Ok(format!(
        "{base}{sep}response_type=code&client_id={}&redirect_uri={}&scope={}&state={}",
        percent_encode_rfc3986(client_id),
        percent_encode_rfc3986(&redirect_uri),
        percent_encode_rfc3986(NESTRIP_OAUTH_SCOPES),
        percent_encode_rfc3986(state),
    ))
}

/// Start a loopback OAuth 2.0 browser sign-in flow against `nest.rip`.
///
/// Binds `127.0.0.1:<redirect_port>`, opens the authorization URL in the user's default browser,
/// validates the returned CSRF `state`, exchanges the authorization code at `POST /oauth/token`,
/// fetches userinfo/folders/quota, saves credentials atomically, and delivers [`OAuthFlowResult`]
/// on [`OAuthFlowHandle::rx`].
pub fn start_oauth_flow(
    config: NestripConfig,
    client_secret: String,
    creds_path: PathBuf,
) -> Result<OAuthFlowHandle> {
    start_oauth_flow_with_options(
        config,
        client_secret,
        creds_path,
        OAuthFlowOptions {
            open_browser: true,
            api_base_override: None,
            timeout: DEFAULT_OAUTH_TIMEOUT,
            bind_ephemeral_port: false,
        },
    )
}

#[derive(Debug, Clone)]
struct OAuthFlowOptions {
    open_browser: bool,
    api_base_override: Option<String>,
    timeout: Duration,
    bind_ephemeral_port: bool,
}

fn start_oauth_flow_with_options(
    mut config: NestripConfig,
    client_secret: String,
    creds_path: PathBuf,
    options: OAuthFlowOptions,
) -> Result<OAuthFlowHandle> {
    config.validate()?;
    if config.client_id.trim().is_empty() {
        return Err(ClipError::Config(
            "nest.rip OAuth Client ID is required before signing in".to_string(),
        ));
    }

    let bind_port = if options.bind_ephemeral_port {
        0
    } else {
        config.redirect_port
    };
    let listener = TcpListener::bind(("127.0.0.1", bind_port)).map_err(|err| {
        ClipError::Network(format!(
            "failed to bind local OAuth callback server on 127.0.0.1:{bind_port}: {err}"
        ))
    })?;
    let local_port = listener.local_addr()?.port();
    if options.bind_ephemeral_port {
        config.redirect_port = local_port;
    }

    let state = generate_random_hex(16)?;
    let authorize_url = build_authorize_url(&config, &state)?;
    let redirect_uri = config.redirect_uri();

    if options.open_browser {
        open_url_in_browser(&authorize_url)?;
    }

    listener.set_nonblocking(true)?;

    let (tx, rx) = bounded::<Result<OAuthFlowResult>>(1);
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let cancel_signal = Arc::new((Mutex::new(false), Condvar::new()));
    let port_released = Arc::new((Mutex::new(false), Condvar::new()));

    let worker_cancel = Arc::clone(&cancel_flag);
    let worker_cancel_sig = Arc::clone(&cancel_signal);
    let worker_released = Arc::clone(&port_released);

    let spawn_result = thread::Builder::new()
        .name("cliprs-nestrip-oauth".to_string())
        .spawn(move || {
            let outcome = run_oauth_worker(
                listener,
                config,
                client_secret,
                creds_path,
                state,
                options,
                worker_cancel,
                worker_cancel_sig,
                worker_released,
            );
            if let Some(res) = outcome {
                let _ = tx.send(res);
            }
        });

    if let Err(err) = spawn_result {
        return Err(ClipError::Network(format!(
            "failed to spawn nest.rip OAuth worker thread: {err}"
        )));
    }

    Ok(OAuthFlowHandle {
        rx,
        authorize_url,
        redirect_uri,
        local_port,
        cancel_flag,
        cancel_signal,
        port_released,
    })
}

fn mark_port_released(port_released: &(Mutex<bool>, Condvar)) {
    let (lock, cv) = port_released;
    if let Ok(mut released) = lock.lock() {
        *released = true;
    }
    cv.notify_all();
}

#[allow(clippy::too_many_arguments)]
fn run_oauth_worker(
    listener: TcpListener,
    mut config: NestripConfig,
    client_secret: String,
    creds_path: PathBuf,
    expected_state: String,
    options: OAuthFlowOptions,
    cancel_flag: Arc<AtomicBool>,
    cancel_signal: Arc<(Mutex<bool>, Condvar)>,
    port_released: Arc<(Mutex<bool>, Condvar)>,
) -> Option<Result<OAuthFlowResult>> {
    let callback_result = wait_for_oauth_callback(
        listener,
        &expected_state,
        options.timeout,
        &cancel_flag,
        &cancel_signal,
        &port_released,
    );

    let code = match callback_result {
        CallbackOutcome::Code(code) => code,
        CallbackOutcome::Cancelled => return None,
        CallbackOutcome::Error(err) => return Some(Err(err)),
    };

    if cancel_flag.load(Ordering::SeqCst) {
        return None;
    }

    // Preserve any existing API key while updating client_secret & clearing stale OAuth session data.
    let mut creds = NestripCredentials::load_or_default(&creds_path).unwrap_or_default();
    creds.clear_tokens();
    creds.client_secret = client_secret.trim().to_string();

    config.auth_mode = NestripAuthMode::OAuth;
    let mut client = NestripClient::new(config, creds, Some(creds_path));
    if let Some(api_base) = options.api_base_override {
        client = client.with_api_base_override(api_base);
    }

    if let Err(err) = client.exchange_authorization_code(&code) {
        return Some(Err(err));
    }

    let summary = match client.verify_connection() {
        Ok(summary) => summary,
        Err(err) => {
            tracing::warn!(
                error = %err,
                "nest.rip OAuth token exchange succeeded, but initial account metadata fetch failed"
            );
            NestripAccountSummary {
                user: client.credentials.user.clone(),
                folders: Vec::new(),
                stats: client.credentials.stats.clone(),
            }
        }
    };

    Some(Ok(OAuthFlowResult {
        credentials: client.into_credentials(),
        summary,
    }))
}

enum CallbackOutcome {
    Code(String),
    Cancelled,
    Error(ClipError),
}

fn wait_for_oauth_callback(
    listener: TcpListener,
    expected_state: &str,
    timeout: Duration,
    cancel_flag: &AtomicBool,
    cancel_signal: &(Mutex<bool>, Condvar),
    port_released: &(Mutex<bool>, Condvar),
) -> CallbackOutcome {
    let deadline = Instant::now() + timeout;

    let outcome = loop {
        if cancel_flag.load(Ordering::SeqCst) {
            break CallbackOutcome::Cancelled;
        }
        if Instant::now() >= deadline {
            break CallbackOutcome::Error(ClipError::Network(
                "Timed out waiting for nest.rip OAuth sign-in callback (5 minutes)".to_string(),
            ));
        }

        match listener.accept() {
            Ok((mut stream, _)) => {
                if cancel_flag.load(Ordering::SeqCst) {
                    break CallbackOutcome::Cancelled;
                }
                match handle_callback_connection(&mut stream, expected_state) {
                    ConnectionAction::Ignore => continue,
                    ConnectionAction::Success(code) => break CallbackOutcome::Code(code),
                    ConnectionAction::Failure(err) => break CallbackOutcome::Error(err),
                }
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                let (lock, cv) = cancel_signal;
                if let Ok(cancelled) = lock.lock() {
                    if *cancelled {
                        break CallbackOutcome::Cancelled;
                    }
                    let remaining = deadline
                        .checked_duration_since(Instant::now())
                        .unwrap_or(Duration::ZERO);
                    let wait_for = OAUTH_POLL_INTERVAL.min(remaining);
                    if !wait_for.is_zero() {
                        let _ = cv.wait_timeout(cancelled, wait_for);
                    }
                } else {
                    thread::sleep(OAUTH_POLL_INTERVAL);
                }
            }
            Err(err) => {
                break CallbackOutcome::Error(ClipError::Network(format!(
                    "OAuth callback listener accept failed: {err}"
                )));
            }
        }
    };

    // Explicitly drop the listener before signalling port release so callers can rebind immediately.
    drop(listener);
    mark_port_released(port_released);
    outcome
}

enum ConnectionAction {
    Ignore,
    Success(String),
    Failure(ClipError),
}

fn handle_callback_connection(stream: &mut TcpStream, expected_state: &str) -> ConnectionAction {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let request = match read_http_request_head(stream) {
        Ok(req) if !req.is_empty() => req,
        _ => return ConnectionAction::Ignore,
    };

    let Some(request_line) = request.lines().next() else {
        return ConnectionAction::Ignore;
    };

    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");

    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (target, None),
    };

    if method != "GET" || path != "/callback" {
        let _ = write_http_response(
            stream,
            "404 Not Found",
            "text/plain; charset=utf-8",
            "Not Found",
        );
        return ConnectionAction::Ignore;
    }

    match parse_oauth_callback_query(query.unwrap_or(""), expected_state) {
        Ok(code) => {
            let html = render_callback_html(
                true,
                "Connected to cliprs",
                "Your nest.rip account is now linked. You can close this tab and return to cliprs.",
            );
            let _ = write_http_response(stream, "200 OK", "text/html; charset=utf-8", &html);
            ConnectionAction::Success(code)
        }
        Err(err) => {
            let html = render_callback_html(false, "Sign-in failed", &err.to_string());
            let _ =
                write_http_response(stream, "400 Bad Request", "text/html; charset=utf-8", &html);
            ConnectionAction::Failure(err)
        }
    }
}

fn read_http_request_head(stream: &mut TcpStream) -> io::Result<String> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];

    loop {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        let remaining = MAX_CALLBACK_REQUEST_BYTES.saturating_sub(buf.len());
        let take = n.min(remaining);
        buf.extend_from_slice(&chunk[..take]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() >= MAX_CALLBACK_REQUEST_BYTES {
            break;
        }
    }

    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn write_http_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &str,
) -> io::Result<()> {
    let header = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'\r\n\
         Connection: close\r\n\
         \r\n",
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(body.as_bytes())?;
    stream.flush()
}

fn parse_oauth_callback_query(query: &str, expected_state: &str) -> Result<String> {
    let mut code: Option<String> = None;
    let mut state: Option<String> = None;
    let mut error: Option<String> = None;
    let mut error_description: Option<String> = None;

    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (raw_k, raw_v) = pair.split_once('=').unwrap_or((pair, ""));
        let key = percent_decode_form_value(raw_k);
        let value = percent_decode_form_value(raw_v);
        match key.as_str() {
            "code" => code = Some(value),
            "state" => state = Some(value),
            "error" => error = Some(value),
            "error_description" => error_description = Some(value),
            _ => {}
        }
    }

    if let Some(err_code) = error.filter(|s| !s.trim().is_empty()) {
        if let Some(received_state) = state.as_deref().filter(|s| !s.is_empty()) {
            if !constant_time_eq(received_state.as_bytes(), expected_state.as_bytes()) {
                return Err(ClipError::Network(
                    "OAuth callback CSRF state mismatch; sign-in rejected".to_string(),
                ));
            }
        }
        let raw_detail = error_description
            .filter(|s| !s.trim().is_empty())
            .map(|d| format!("{err_code}: {d}"))
            .unwrap_or(err_code);
        let detail = truncate_message(&raw_detail, 240);
        return Err(ClipError::Network(format!(
            "nest.rip OAuth authorization denied ({detail})"
        )));
    }

    let Some(received_state) = state.filter(|s| !s.is_empty()) else {
        return Err(ClipError::Network(
            "OAuth callback missing required CSRF state parameter".to_string(),
        ));
    };
    if !constant_time_eq(received_state.as_bytes(), expected_state.as_bytes()) {
        return Err(ClipError::Network(
            "OAuth callback CSRF state mismatch; sign-in rejected".to_string(),
        ));
    }

    let Some(auth_code) = code.filter(|s| !s.trim().is_empty()) else {
        return Err(ClipError::Network(
            "OAuth callback missing authorization code".to_string(),
        ));
    };

    Ok(auth_code)
}

fn render_callback_html(success: bool, title: &str, message: &str) -> String {
    let accent = if success { "#22C55E" } else { "#EF4444" };
    let badge = if success { "CONNECTED" } else { "ERROR" };
    let safe_title = escape_html(title);
    let safe_message = escape_html(message);

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{safe_title} — cliprs</title>
<style>
  :root {{ color-scheme: dark; }}
  * {{ box-sizing: border-box; }}
  body {{
    margin: 0;
    min-height: 100vh;
    display: flex;
    align-items: center;
    justify-content: center;
    background: #0E0F12;
    color: #F4F5F7;
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Inter, sans-serif;
    padding: 24px;
  }}
  .card {{
    width: 100%;
    max-width: 420px;
    background: #15171C;
    border: 1px solid rgba(255,255,255,0.08);
    border-radius: 14px;
    padding: 28px;
    text-align: center;
  }}
  .badge {{
    display: inline-block;
    font-size: 11px;
    font-weight: 600;
    letter-spacing: 0.08em;
    color: {accent};
    border: 1px solid {accent};
    border-radius: 999px;
    padding: 4px 10px;
    margin-bottom: 16px;
  }}
  h1 {{ margin: 0 0 10px; font-size: 20px; font-weight: 600; }}
  p {{ margin: 0; color: #9BA1AE; font-size: 14px; line-height: 1.5; }}
</style>
</head>
<body>
  <main class="card">
    <div class="badge">{badge}</div>
    <h1>{safe_title}</h1>
    <p>{safe_message}</p>
  </main>
</body>
</html>"#
    )
}

fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            other => out.push(other),
        }
    }
    out
}

/// Blocking HTTP client for `nest.rip` OAuth 2.0 and clip upload endpoints.
pub struct NestripClient {
    agent: ureq::Agent,
    upload_agent: ureq::Agent,
    config: NestripConfig,
    credentials: NestripCredentials,
    credentials_path: Option<PathBuf>,
    api_base_override: Option<String>,
}

impl fmt::Debug for NestripClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NestripClient")
            .field("config", &self.config)
            .field("credentials", &self.credentials)
            .field("credentials_path", &self.credentials_path)
            .field("api_base_override", &self.api_base_override)
            .finish()
    }
}

impl NestripClient {
    /// Construct a `nest.rip` client with explicit config, credentials, and optional persistence path.
    pub fn new(
        config: NestripConfig,
        credentials: NestripCredentials,
        credentials_path: Option<PathBuf>,
    ) -> Self {
        Self {
            agent: build_http_agent(false),
            upload_agent: build_http_agent(true),
            config,
            credentials,
            credentials_path,
            api_base_override: None,
        }
    }

    /// Load sibling `nestrip_credentials.json` for `config_path` and build a ready client.
    pub fn from_config_path(config: NestripConfig, config_path: &Path) -> Result<Self> {
        let creds_path = credentials_path_for_config(config_path);
        let credentials = NestripCredentials::load_or_default(&creds_path)?;
        Ok(Self::new(config, credentials, Some(creds_path)))
    }

    /// Override the base REST API URL (primarily for offline unit tests against a mock server).
    pub fn with_api_base_override(mut self, api_base: impl Into<String>) -> Self {
        let trimmed = api_base.into().trim_end_matches('/').to_string();
        self.api_base_override = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        };
        self
    }

    /// Borrow the active [`NestripConfig`].
    pub fn config(&self) -> &NestripConfig {
        &self.config
    }

    /// Borrow the active [`NestripCredentials`].
    pub fn credentials(&self) -> &NestripCredentials {
        &self.credentials
    }

    /// Mutably borrow [`NestripCredentials`].
    pub fn credentials_mut(&mut self) -> &mut NestripCredentials {
        &mut self.credentials
    }

    /// Consume the client and return its up-to-date [`NestripCredentials`].
    pub fn into_credentials(self) -> NestripCredentials {
        self.credentials
    }

    /// Effective REST API base URL (without trailing slash).
    pub fn api_base_url(&self) -> &str {
        self.api_base_override
            .as_deref()
            .unwrap_or_else(|| self.config.server.api_base_url())
    }

    /// Exchange an OAuth 2.0 authorization `code` at `POST /oauth/token` and persist tokens.
    pub fn exchange_authorization_code(&mut self, code: &str) -> Result<NestripTokenResponse> {
        let client_id = self.config.client_id.trim().to_string();
        let client_secret = self.credentials.client_secret.trim().to_string();
        if client_id.is_empty() {
            return Err(ClipError::Config(
                "nest.rip OAuth Client ID is required".to_string(),
            ));
        }

        let url = format!("{}/oauth/token", self.api_base_url());
        let redirect_uri = self.config.redirect_uri();
        let mut form: Vec<(&str, &str)> = vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri.as_str()),
            ("client_id", client_id.as_str()),
        ];
        if !client_secret.is_empty() {
            form.push(("client_secret", client_secret.as_str()));
        }

        tracing::debug!(
            endpoint = "/oauth/token",
            "exchanging OAuth authorization code"
        );
        let resp = self
            .agent
            .post(&url)
            .send_form(form)
            .map_err(|err| map_transport_error(err, "OAuth token exchange"))?;

        let token: NestripTokenResponse = decode_json_response(resp, "OAuth token exchange")?;
        if token.access_token.trim().is_empty() {
            return Err(ClipError::Network(
                "nest.rip OAuth token exchange returned an empty access_token".to_string(),
            ));
        }
        self.credentials
            .apply_token_response(token.clone(), Utc::now().timestamp());
        self.persist_credentials()?;
        Ok(token)
    }

    /// Refresh the OAuth 2.0 access token via `POST /oauth/token` (`grant_type=refresh_token`),
    /// rotating and persisting updated tokens.
    pub fn refresh_access_token(&mut self) -> Result<NestripTokenResponse> {
        let refresh_token = self
            .credentials
            .refresh_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ClipError::Network(
                    "nest.rip OAuth session has no refresh token; please sign in again".to_string(),
                )
            })?
            .to_string();

        let client_id = self.config.client_id.trim().to_string();
        let client_secret = self.credentials.client_secret.trim().to_string();
        if client_id.is_empty() {
            return Err(ClipError::Config(
                "nest.rip OAuth Client ID is required to refresh tokens".to_string(),
            ));
        }

        let url = format!("{}/oauth/token", self.api_base_url());
        let mut form: Vec<(&str, &str)> = vec![
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token.as_str()),
            ("client_id", client_id.as_str()),
        ];
        if !client_secret.is_empty() {
            form.push(("client_secret", client_secret.as_str()));
        }

        tracing::debug!(endpoint = "/oauth/token", "refreshing OAuth access token");
        let resp = self
            .agent
            .post(&url)
            .send_form(form)
            .map_err(|err| map_transport_error(err, "OAuth token refresh"))?;

        let status = resp.status().as_u16();
        if status == 400 || status == 401 {
            let mut resp = resp;
            let body = resp.body_mut().read_to_string().unwrap_or_default();
            let detail = extract_error_message(&body)
                .map(|m| format!(": {m}"))
                .unwrap_or_default();
            return Err(ClipError::Network(format!(
                "nest.rip OAuth session expired (HTTP {status}{detail}); please sign in again"
            )));
        }

        let token: NestripTokenResponse = decode_json_response(resp, "OAuth token refresh")?;
        if token.access_token.trim().is_empty() {
            return Err(ClipError::Network(
                "nest.rip OAuth token refresh returned an empty access_token".to_string(),
            ));
        }
        self.credentials
            .apply_token_response(token.clone(), Utc::now().timestamp());
        self.persist_credentials()?;
        Ok(token)
    }

    /// Ensure valid credentials are ready and return the `Authorization` header value.
    ///
    /// Automatically refreshes OAuth tokens when `expires_at_utc` is within 60 seconds.
    /// Callers MUST NOT log the returned string.
    pub fn ensure_valid_auth(&mut self) -> Result<String> {
        match self.config.auth_mode {
            NestripAuthMode::ApiKey => {
                let key = self.credentials.api_key.trim();
                if key.is_empty() {
                    return Err(ClipError::Config(
                        "nest.rip API Key is not configured; enter it in Settings".to_string(),
                    ));
                }
                Ok(key.to_string())
            }
            NestripAuthMode::OAuth => {
                let now = Utc::now().timestamp();
                if self
                    .credentials
                    .is_access_token_expiring_soon(now, TOKEN_REFRESH_MARGIN_SECS)
                    && self
                        .credentials
                        .refresh_token
                        .as_deref()
                        .is_some_and(|t| !t.trim().is_empty())
                {
                    self.refresh_access_token()?;
                }

                let token = self
                    .credentials
                    .access_token
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ClipError::Config(
                            "Not signed in to nest.rip; connect your account in Settings"
                                .to_string(),
                        )
                    })?;
                Ok(format!("Bearer {token}"))
            }
        }
    }

    /// Fetch the signed-in user profile from `GET /oauth/userinfo` (`identify` scope).
    pub fn fetch_userinfo(&mut self) -> Result<NestripUser> {
        let user: NestripUser = self.authed_get_json("/oauth/userinfo", "fetch user profile")?;
        self.credentials.user = Some(user.clone());
        Ok(user)
    }

    /// Fetch the user's upload folders from `GET /files/folders` (`uploads.read` scope).
    pub fn fetch_folders(&mut self) -> Result<Vec<NestripFolder>> {
        self.authed_get_json("/files/folders", "fetch folders")
    }

    /// Fetch account file count and quota statistics from `GET /files/info` (`uploads.read` scope).
    pub fn fetch_file_stats(&mut self) -> Result<NestripFileStats> {
        let stats: NestripFileStats = self.authed_get_json("/files/info", "fetch storage stats")?;
        self.credentials.stats = Some(stats.clone());
        Ok(stats)
    }

    /// Verify connectivity and refresh user profile, folders, and storage quota stats.
    ///
    /// Works cleanly in both [`NestripAuthMode::OAuth`] and [`NestripAuthMode::ApiKey`] modes
    /// and persists updated cached profile/stats when a credentials path is configured.
    pub fn verify_connection(&mut self) -> Result<NestripAccountSummary> {
        let _ = self.ensure_valid_auth()?;

        let (user, folders, stats) = match self.config.auth_mode {
            NestripAuthMode::OAuth => {
                let user = self.fetch_userinfo()?;
                let folders = self.fetch_folders()?;
                let stats = self.fetch_file_stats()?;
                (Some(user), folders, Some(stats))
            }
            NestripAuthMode::ApiKey => {
                // Validate the API key against `/files/*` first; `/oauth/userinfo` may be OAuth-only.
                let stats = self.fetch_file_stats()?;
                let folders = self.fetch_folders()?;
                let user = self.fetch_userinfo().ok();
                (user, folders, Some(stats))
            }
        };

        self.persist_credentials()?;
        Ok(NestripAccountSummary {
            user,
            folders,
            stats,
        })
    }

    /// Stream a clip file to `POST /files/upload` (`multipart/form-data`) with progress callbacks.
    ///
    /// Streams directly from disk without buffering the file in RAM, reports progress in
    /// `0.0..=1.0`, and automatically retries once on HTTP `401` after refreshing an OAuth token.
    pub fn upload_file<F>(
        &mut self,
        path: &Path,
        folder_id: Option<&str>,
        progress: F,
    ) -> Result<NestripUploadResponse>
    where
        F: Fn(f32),
    {
        if !path.is_file() {
            return Err(ClipError::InvalidArgument(format!(
                "cannot upload non-existent file: {}",
                path.display()
            )));
        }

        let auth = self.ensure_valid_auth()?;
        match self.upload_file_once(path, folder_id, &auth, &progress)? {
            UploadAttempt::Ok(resp) => {
                progress(1.0);
                Ok(resp)
            }
            UploadAttempt::Unauthorized(_) if self.can_refresh_oauth() => {
                tracing::debug!(
                    "nest.rip upload returned 401; refreshing OAuth token and retrying"
                );
                self.refresh_access_token()?;
                let refreshed_auth = self.ensure_valid_auth()?;
                progress(0.0);
                match self.upload_file_once(path, folder_id, &refreshed_auth, &progress)? {
                    UploadAttempt::Ok(resp) => {
                        progress(1.0);
                        Ok(resp)
                    }
                    UploadAttempt::Unauthorized(retry_err) => Err(retry_err),
                }
            }
            UploadAttempt::Unauthorized(err) => Err(err),
        }
    }

    fn upload_file_once<F>(
        &self,
        path: &Path,
        folder_id: Option<&str>,
        auth_header: &str,
        progress: &F,
    ) -> Result<UploadAttempt<NestripUploadResponse>>
    where
        F: Fn(f32),
    {
        let file = File::open(path)?;
        let file_len = file.metadata()?.len();
        let boundary = format!("----cliprsBoundary{}", generate_random_hex(16)?);
        let safe_filename = sanitize_multipart_filename(path);
        let content_type = guess_mime_type(path);

        let mut prefix = Vec::with_capacity(256);
        if let Some(fid) = folder_id.map(str::trim).filter(|s| !s.is_empty()) {
            if fid.chars().any(char::is_control) {
                return Err(ClipError::InvalidArgument(
                    "nest.rip folder ID must not contain control characters".to_string(),
                ));
            }
            let _ = write!(
                prefix,
                "--{boundary}\r\n\
                 Content-Disposition: form-data; name=\"folder\"\r\n\
                 \r\n\
                 {fid}\r\n"
            );
        }

        let _ = write!(
            prefix,
            "--{boundary}\r\n\
             Content-Disposition: form-data; name=\"file\"; filename=\"{safe_filename}\"\r\n\
             Content-Type: {content_type}\r\n\
             \r\n"
        );
        let suffix = format!("\r\n--{boundary}--\r\n").into_bytes();

        let total_bytes = (prefix.len() as u64)
            .saturating_add(file_len)
            .saturating_add(suffix.len() as u64);

        let chained = Cursor::new(prefix)
            .chain(BufReader::with_capacity(64 * 1024, file.take(file_len)))
            .chain(Cursor::new(suffix));
        let mut reader = ProgressReader::new(chained, total_bytes, progress);

        let url = format!("{}/files/upload", self.api_base_url());
        tracing::debug!(
            endpoint = "/files/upload",
            filename = %safe_filename,
            file_bytes = file_len,
            has_folder = folder_id.is_some_and(|s| !s.trim().is_empty()),
            "uploading clip to nest.rip"
        );

        let resp = self
            .upload_agent
            .post(&url)
            .header("Authorization", auth_header)
            .header(
                "Content-Type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .header("Content-Length", total_bytes.to_string())
            .send(ureq::SendBody::from_reader(&mut reader))
            .map_err(|err| map_transport_error(err, "file upload"))?;

        let status = resp.status().as_u16();
        if status == 401 {
            let mut resp = resp;
            let retry_after = header_str(resp.headers(), "retry-after");
            let body = resp.body_mut().read_to_string().unwrap_or_default();
            return Ok(UploadAttempt::Unauthorized(map_api_error(
                status,
                retry_after.as_deref(),
                &body,
                "file upload",
            )));
        }

        let parsed: NestripUploadResponse = decode_json_response(resp, "file upload")?;
        Ok(UploadAttempt::Ok(parsed))
    }

    fn authed_get_json<T: DeserializeOwned>(&mut self, endpoint: &str, context: &str) -> Result<T> {
        let auth = self.ensure_valid_auth()?;
        let url = format!("{}{}", self.api_base_url(), endpoint);

        tracing::debug!(endpoint, "calling nest.rip GET endpoint");
        let resp = self
            .agent
            .get(&url)
            .header("Authorization", &auth)
            .call()
            .map_err(|err| map_transport_error(err, context))?;

        if resp.status().as_u16() == 401 && self.can_refresh_oauth() {
            tracing::debug!(
                endpoint,
                "nest.rip GET returned 401; refreshing OAuth token and retrying"
            );
            self.refresh_access_token()?;
            let refreshed_auth = self.ensure_valid_auth()?;
            let retry_resp = self
                .agent
                .get(&url)
                .header("Authorization", &refreshed_auth)
                .call()
                .map_err(|err| map_transport_error(err, context))?;
            return decode_json_response(retry_resp, context);
        }

        decode_json_response(resp, context)
    }

    fn can_refresh_oauth(&self) -> bool {
        self.config.auth_mode == NestripAuthMode::OAuth
            && self
                .credentials
                .refresh_token
                .as_deref()
                .is_some_and(|t| !t.trim().is_empty())
    }

    fn persist_credentials(&self) -> Result<()> {
        if let Some(path) = &self.credentials_path {
            self.credentials.save(path)?;
        }
        Ok(())
    }
}

enum UploadAttempt<T> {
    Ok(T),
    Unauthorized(ClipError),
}

struct ProgressReader<R, F> {
    inner: R,
    bytes_read: u64,
    total_bytes: u64,
    on_progress: F,
}

impl<R, F> ProgressReader<R, F> {
    fn new(inner: R, total_bytes: u64, on_progress: F) -> Self {
        Self {
            inner,
            bytes_read: 0,
            total_bytes,
            on_progress,
        }
    }
}

impl<R: Read, F: Fn(f32)> Read for ProgressReader<R, F> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.bytes_read = self.bytes_read.saturating_add(n as u64);
            let progress = if self.total_bytes == 0 {
                1.0
            } else {
                (self.bytes_read as f64 / self.total_bytes as f64).clamp(0.0, 1.0) as f32
            };
            (self.on_progress)(progress);
        }
        Ok(n)
    }
}

fn build_http_agent(is_upload: bool) -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();

    let mut builder = ureq::Agent::config_builder()
        .tls_config(tls)
        .http_status_as_error(false)
        .user_agent(USER_AGENT)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(if is_upload { 120 } else { 30 })));

    if is_upload {
        // Bound stalled upload sockets without imposing a short wall-clock cap on large MP4 clips.
        builder = builder
            .timeout_per_write(Some(Duration::from_secs(60)))
            .timeout_per_read(Some(Duration::from_secs(60)));
    } else {
        builder = builder.timeout_global(Some(Duration::from_secs(30)));
    }

    builder.build().into()
}

fn decode_json_response<T: DeserializeOwned>(
    mut resp: ureq::http::Response<ureq::Body>,
    context: &str,
) -> Result<T> {
    let status = resp.status().as_u16();
    let retry_after = header_str(resp.headers(), "retry-after");
    let body = resp.body_mut().read_to_string().map_err(|err| {
        ClipError::Network(format!("failed reading nest.rip {context} response: {err}"))
    })?;

    if !(200..300).contains(&status) {
        return Err(map_api_error(
            status,
            retry_after.as_deref(),
            &body,
            context,
        ));
    }

    serde_json::from_str::<T>(&body).map_err(|err| {
        ClipError::Network(format!(
            "failed to parse nest.rip {context} JSON response: {err}"
        ))
    })
}

fn header_str(headers: &ureq::http::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn map_transport_error(err: ureq::Error, context: &str) -> ClipError {
    ClipError::Network(format!("nest.rip {context} request failed: {err}"))
}

fn map_api_error(status: u16, retry_after: Option<&str>, body: &str, context: &str) -> ClipError {
    let server_msg = extract_error_message(body);
    let msg_suffix = server_msg
        .as_deref()
        .map(|m| format!(": {m}"))
        .unwrap_or_default();

    let formatted = match status {
        400 => format!("nest.rip rejected {context} (HTTP 400){msg_suffix}"),
        401 => {
            if let Some(msg) = server_msg {
                format!("nest.rip unauthorized during {context} (HTTP 401): {msg}")
            } else {
                format!(
                    "nest.rip unauthorized during {context} (HTTP 401); check your API key or sign in again"
                )
            }
        }
        403 => format!("nest.rip forbidden during {context} (HTTP 403){msg_suffix}"),
        413 => format!(
            "Clip exceeds nest.rip upload size limit (HTTP 413){msg_suffix}. Try compressing the clip first."
        ),
        429 => {
            let wait_hint = retry_after
                .map(|raw| {
                    if raw.chars().all(|c| c.is_ascii_digit()) {
                        format!("; retry after {raw}s")
                    } else {
                        format!("; retry after {raw}")
                    }
                })
                .unwrap_or_default();
            format!("Rate limited by nest.rip (HTTP 429){wait_hint}{msg_suffix}")
        }
        _ => format!("nest.rip {context} failed (HTTP {status}){msg_suffix}"),
    };

    ClipError::Network(formatted)
}

fn extract_error_message(body: &str) -> Option<String> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) {
        for key in ["message", "error_description", "error"] {
            if let Some(msg) = value
                .get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(truncate_message(msg, 240));
            }
        }
    }
    if trimmed.starts_with('<') {
        return None;
    }
    Some(truncate_message(trimmed, 240))
}

fn truncate_message(input: &str, max_chars: usize) -> String {
    let mut chars = input.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}…")
    } else {
        collected
    }
}

fn sanitize_multipart_filename(path: &Path) -> String {
    let raw = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("clip.mp4");
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '"' | '\\' | '/'))
        .collect();
    if cleaned.trim().is_empty() {
        "clip.mp4".to_string()
    } else {
        cleaned
    }
}

fn guess_mime_type(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        Some("mkv") => "video/x-matroska",
        Some("mov") => "video/quicktime",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        _ => "application/octet-stream",
    }
}

fn generate_random_hex(byte_len: usize) -> Result<String> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut bytes = vec![0u8; byte_len];
    getrandom::fill(&mut bytes)
        .map_err(|err| ClipError::Network(format!("OS CSPRNG failure: {err}")))?;
    let mut out = String::with_capacity(byte_len * 2);
    for b in bytes {
        out.push(char::from(HEX[usize::from(b >> 4)]));
        out.push(char::from(HEX[usize::from(b & 0x0F)]));
    }
    Ok(out)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn redact_str(s: &str) -> &'static str {
    if s.is_empty() {
        "<empty>"
    } else {
        "[REDACTED]"
    }
}

fn redact_opt(opt: Option<&str>) -> &'static str {
    match opt {
        Some(s) if !s.is_empty() => "[REDACTED]",
        Some(_) => "<empty>",
        None => "None",
    }
}

#[cfg(unix)]
fn create_restricted_file(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;

    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn create_restricted_file(path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

#[cfg(unix)]
fn enforce_restricted_permissions(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn enforce_restricted_permissions(_path: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader};
    use std::sync::Mutex as StdMutex;

    use cliprs_common::NestripServer;
    use tempfile::tempdir;

    use super::*;

    #[derive(Debug, Clone)]
    struct CapturedRequest {
        method: String,
        path: String,
        headers: HashMap<String, String>,
        body: Vec<u8>,
    }

    struct MockResponse {
        status: u16,
        headers: Vec<(String, String)>,
        body: String,
    }

    impl MockResponse {
        fn json(status: u16, body: impl Into<String>) -> Self {
            Self {
                status,
                headers: vec![("Content-Type".to_string(), "application/json".to_string())],
                body: body.into(),
            }
        }

        fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
            self.headers.push((name.into(), value.into()));
            self
        }
    }

    struct MockServer {
        base_url: String,
        captured: Arc<StdMutex<Vec<CapturedRequest>>>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl MockServer {
        fn start<F>(expected_requests: usize, handler: F) -> Self
        where
            F: Fn(usize, &CapturedRequest) -> MockResponse + Send + 'static,
        {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
            let addr = listener.local_addr().expect("mock addr");
            let captured = Arc::new(StdMutex::new(Vec::new()));
            let captured_clone = Arc::clone(&captured);

            let handle = thread::spawn(move || {
                for idx in 0..expected_requests {
                    let (mut stream, _) = listener.accept().expect("accept mock request");
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let req = read_full_http_request(&mut stream);
                    let resp = handler(idx, &req);
                    captured_clone.lock().unwrap().push(req);

                    let reason = match resp.status {
                        200 => "OK",
                        400 => "Bad Request",
                        401 => "Unauthorized",
                        413 => "Payload Too Large",
                        429 => "Too Many Requests",
                        _ => "Error",
                    };
                    let mut raw = format!(
                        "HTTP/1.1 {} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
                        resp.status,
                        resp.body.len()
                    );
                    for (k, v) in &resp.headers {
                        raw.push_str(&format!("{k}: {v}\r\n"));
                    }
                    raw.push_str("\r\n");
                    stream.write_all(raw.as_bytes()).expect("write headers");
                    stream.write_all(resp.body.as_bytes()).expect("write body");
                    stream.flush().expect("flush mock response");
                }
            });

            Self {
                base_url: format!("http://{addr}"),
                captured,
                handle: Some(handle),
            }
        }

        fn requests(&self) -> Vec<CapturedRequest> {
            self.captured.lock().unwrap().clone()
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn read_full_http_request(stream: &mut TcpStream) -> CapturedRequest {
        let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
        let mut request_line = String::new();
        reader
            .read_line(&mut request_line)
            .expect("read request line");
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let path = parts.next().unwrap_or("").to_string();

        let mut headers = HashMap::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).expect("read header");
            if line == "\r\n" || line == "\n" || line.is_empty() {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }

        let content_len = headers
            .get("content-length")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);
        let mut body = vec![0u8; content_len];
        if content_len > 0 {
            reader.read_exact(&mut body).expect("read request body");
        }

        CapturedRequest {
            method,
            path,
            headers,
            body,
        }
    }

    fn send_raw_http(port: u16, request_path: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect callback");
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let req = format!("GET {request_path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n");
        stream.write_all(req.as_bytes()).expect("write callback");
        stream.flush().expect("flush callback");
        let mut resp = String::new();
        let _ = stream.read_to_string(&mut resp);
        resp
    }

    #[test]
    fn authorize_url_encodes_parameters_and_validates_inputs() {
        let mut cfg = NestripConfig::default();
        assert!(build_authorize_url(&cfg, "state123").is_err());

        cfg.client_id = "my client/id+1".to_string();
        assert!(build_authorize_url(&cfg, "").is_err());

        let url = build_authorize_url(&cfg, "deadbeef").expect("valid authorize url");
        assert!(url.starts_with("https://nest.rip/oauth/authorize?"));
        assert!(url.contains("response_type=code"));
        assert!(url.contains("client_id=my%20client%2Fid%2B1"));
        assert!(url.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A24680%2Fcallback"));
        assert!(url.contains("scope=identify%20uploads.read%20uploads.write"));
        assert!(url.contains("state=deadbeef"));

        cfg.server = NestripServer::Beta;
        let beta_url = build_authorize_url(&cfg, "abc").expect("beta authorize url");
        assert!(beta_url.starts_with("https://beta.nest.rip/oauth/authorize?"));

        cfg.authorize_url_override = Some("https://custom.example/oauth?tenant=1".to_string());
        let custom_url = build_authorize_url(&cfg, "xyz").expect("override authorize url");
        assert!(custom_url.starts_with("https://custom.example/oauth?tenant=1&response_type=code"));
    }

    #[test]
    fn redacted_debug_never_exposes_secrets_or_tokens() {
        let creds = NestripCredentials {
            client_secret: "SUPER_SECRET_CLIENT_VALUE".to_string(),
            access_token: Some("SUPER_SECRET_ACCESS_TOKEN".to_string()),
            refresh_token: Some("SUPER_SECRET_REFRESH_TOKEN".to_string()),
            expires_at_utc: Some(1_900_000_000),
            scope: Some(NESTRIP_OAUTH_SCOPES.to_string()),
            api_key: "SUPER_SECRET_API_KEY".to_string(),
            user: Some(NestripUser {
                preferred_username: Some("alex".to_string()),
                ..Default::default()
            }),
            stats: None,
        };

        let creds_dbg = format!("{creds:?}");
        for secret in [
            "SUPER_SECRET_CLIENT_VALUE",
            "SUPER_SECRET_ACCESS_TOKEN",
            "SUPER_SECRET_REFRESH_TOKEN",
            "SUPER_SECRET_API_KEY",
        ] {
            assert!(
                !creds_dbg.contains(secret),
                "leaked secret {secret} in NestripCredentials Debug: {creds_dbg}"
            );
        }
        assert!(creds_dbg.contains("[REDACTED]"));

        let tok = NestripTokenResponse {
            access_token: "TOKEN_ACCESS_XYZ".to_string(),
            token_type: Some("Bearer".to_string()),
            expires_in: Some(3600),
            refresh_token: Some("TOKEN_REFRESH_XYZ".to_string()),
            scope: Some(NESTRIP_OAUTH_SCOPES.to_string()),
        };
        let tok_dbg = format!("{tok:?}");
        assert!(!tok_dbg.contains("TOKEN_ACCESS_XYZ"));
        assert!(!tok_dbg.contains("TOKEN_REFRESH_XYZ"));
        assert!(tok_dbg.contains("[REDACTED]"));

        let client = NestripClient::new(NestripConfig::default(), creds, None);
        let client_dbg = format!("{client:?}");
        assert!(!client_dbg.contains("SUPER_SECRET_CLIENT_VALUE"));
        assert!(!client_dbg.contains("SUPER_SECRET_ACCESS_TOKEN"));
        assert!(!client_dbg.contains("SUPER_SECRET_API_KEY"));
    }

    #[test]
    fn credentials_save_atomic_roundtrip_and_unix_permissions() {
        let dir = tempdir().expect("tempdir");
        let cfg_path = dir.path().join("config.toml");
        let creds_path = credentials_path_for_config(&cfg_path);
        assert_eq!(creds_path, dir.path().join(NESTRIP_CREDENTIALS_FILENAME));

        let mut creds = NestripCredentials {
            client_secret: "secret_1".to_string(),
            access_token: Some("access_1".to_string()),
            refresh_token: Some("refresh_1".to_string()),
            expires_at_utc: Some(1_800_000_000),
            scope: Some(NESTRIP_OAUTH_SCOPES.to_string()),
            api_key: "key_1".to_string(),
            user: Some(NestripUser {
                sub: Some("42".to_string()),
                preferred_username: Some("clipper".to_string()),
                ..Default::default()
            }),
            stats: Some(NestripFileStats {
                total_files: 12,
                total_size: 40_000_000,
                used_quota: 40_000_000,
                max_quota: 1_000_000_000,
            }),
        };
        assert!(creds.is_connected(NestripAuthMode::OAuth));
        assert!(creds.is_connected(NestripAuthMode::ApiKey));

        creds.save(&creds_path).expect("save credentials");
        let loaded = NestripCredentials::load_or_default(&creds_path).expect("load credentials");
        assert_eq!(loaded, creds);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&creds_path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "credentials file must be 0600 on Unix");
        }

        creds.clear_tokens();
        assert!(!creds.is_connected(NestripAuthMode::OAuth));
        assert!(creds.is_connected(NestripAuthMode::ApiKey));
        assert_eq!(creds.client_secret, "secret_1");

        creds.clear_all();
        assert!(!creds.is_connected(NestripAuthMode::ApiKey));
        assert!(creds.client_secret.is_empty());
    }

    #[test]
    fn oauth_loopback_callback_validates_state_errors_and_cancels_releasing_port() {
        // 1. Query parser unit checks: CSRF state mismatch & OAuth error param
        assert!(parse_oauth_callback_query("code=abc&state=wrong", "expected").is_err());
        assert!(parse_oauth_callback_query(
            "error=access_denied&error_description=User+denied",
            "s"
        )
        .unwrap_err()
        .to_string()
        .contains("access_denied"));
        assert!(parse_oauth_callback_query("state=expected", "expected").is_err());
        assert_eq!(
            parse_oauth_callback_query("code=auth_123&state=expected", "expected").unwrap(),
            "auth_123"
        );

        // 2. Cancellation immediately releases bound TCP port
        let dir = tempdir().expect("tempdir");
        let creds_path = dir.path().join(NESTRIP_CREDENTIALS_FILENAME);
        let cfg = NestripConfig {
            client_id: "client_cancel".to_string(),
            ..Default::default()
        };
        let handle = start_oauth_flow_with_options(
            cfg,
            "secret_cancel".to_string(),
            creds_path,
            OAuthFlowOptions {
                open_browser: false,
                api_base_override: None,
                timeout: Duration::from_secs(30),
                bind_ephemeral_port: true,
            },
        )
        .expect("start oauth flow");

        let bound_port = handle.local_port();
        assert!(bound_port > 0);
        handle.cancel();

        // Must be immediately re-bindable after cancel() returns.
        let rebound = TcpListener::bind(("127.0.0.1", bound_port))
            .expect("port must be released immediately after cancel()");
        drop(rebound);
    }

    #[test]
    fn oauth_loopback_full_exchange_fetches_profile_folders_stats_and_saves() {
        let mock = MockServer::start(4, |idx, req| match idx {
            0 => {
                assert_eq!(req.method, "POST");
                assert_eq!(req.path, "/oauth/token");
                let body = String::from_utf8_lossy(&req.body);
                assert!(body.contains("grant_type=authorization_code"));
                assert!(body.contains("code=code_ok_999"));
                assert!(body.contains("client_id=cid_123"));
                assert!(body.contains("client_secret=csec_456"));
                MockResponse::json(
                    200,
                    r#"{"access_token":"acc_1","token_type":"Bearer","expires_in":3600,"refresh_token":"ref_1","scope":"identify uploads.read uploads.write"}"#,
                )
            }
            1 => {
                assert_eq!(req.path, "/oauth/userinfo");
                assert_eq!(req.headers.get("authorization").unwrap(), "Bearer acc_1");
                MockResponse::json(
                    200,
                    r#"{"sub":"u1","preferred_username":"demo_user","email":"demo@example.com","role":"user","discord":{"id":"123"}}"#,
                )
            }
            2 => {
                assert_eq!(req.path, "/files/folders");
                MockResponse::json(
                    200,
                    r#"[{"id":"f-uuid-1","name":"Clips","slug":"clips","createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-02T00:00:00Z","fileCount":7,"public":true}]"#,
                )
            }
            3 => {
                assert_eq!(req.path, "/files/info");
                MockResponse::json(
                    200,
                    r#"{"totalFiles":7,"totalSize":50000,"usedQuota":50000,"maxQuota":1000000}"#,
                )
            }
            _ => unreachable!(),
        });

        let dir = tempdir().expect("tempdir");
        let creds_path = dir.path().join(NESTRIP_CREDENTIALS_FILENAME);
        let cfg = NestripConfig {
            client_id: "cid_123".to_string(),
            ..Default::default()
        };

        let handle = start_oauth_flow_with_options(
            cfg,
            "csec_456".to_string(),
            creds_path.clone(),
            OAuthFlowOptions {
                open_browser: false,
                api_base_override: Some(mock.base_url.clone()),
                timeout: Duration::from_secs(10),
                bind_ephemeral_port: true,
            },
        )
        .expect("start oauth flow");

        let state = handle
            .authorize_url()
            .split("state=")
            .nth(1)
            .expect("state query param")
            .to_string();

        // Browser favicon probe must be safely ignored with 404 without terminating flow.
        let fav_resp = send_raw_http(handle.local_port(), "/favicon.ico");
        assert!(fav_resp.starts_with("HTTP/1.1 404"));

        let cb_resp = send_raw_http(
            handle.local_port(),
            &format!("/callback?code=code_ok_999&state={state}"),
        );
        assert!(cb_resp.starts_with("HTTP/1.1 200"));
        assert!(cb_resp.contains("Connected to cliprs"));

        let result = handle
            .recv_timeout(Duration::from_secs(5))
            .expect("receive oauth outcome")
            .expect("oauth flow succeeds");

        assert_eq!(result.credentials.access_token.as_deref(), Some("acc_1"));
        assert_eq!(result.credentials.refresh_token.as_deref(), Some("ref_1"));
        assert_eq!(
            result.summary.user.as_ref().map(NestripUser::display_name),
            Some("demo_user")
        );
        assert_eq!(result.summary.folders.len(), 1);
        assert_eq!(result.summary.folders[0].id, "f-uuid-1");
        assert_eq!(result.summary.folders[0].file_count, 7);
        assert_eq!(result.summary.stats.as_ref().unwrap().total_files, 7);

        let persisted = NestripCredentials::load_or_default(&creds_path).expect("load saved");
        assert_eq!(persisted.access_token.as_deref(), Some("acc_1"));
        assert_eq!(persisted.user, result.summary.user);
    }

    #[test]
    fn oauth_loopback_rejects_csrf_state_mismatch_over_tcp() {
        let dir = tempdir().expect("tempdir");
        let creds_path = dir.path().join(NESTRIP_CREDENTIALS_FILENAME);
        let cfg = NestripConfig {
            client_id: "cid_csrf".to_string(),
            ..Default::default()
        };

        let handle = start_oauth_flow_with_options(
            cfg,
            "csec_csrf".to_string(),
            creds_path,
            OAuthFlowOptions {
                open_browser: false,
                api_base_override: None,
                timeout: Duration::from_secs(10),
                bind_ephemeral_port: true,
            },
        )
        .expect("start oauth flow");

        let resp = send_raw_http(
            handle.local_port(),
            "/callback?code=stolen_code&state=forged_state",
        );
        assert!(resp.starts_with("HTTP/1.1 400"));
        assert!(resp.contains("Sign-in failed"));

        let err = handle
            .recv_timeout(Duration::from_secs(5))
            .expect("receive error")
            .expect_err("must reject mismatched CSRF state");
        assert!(err.to_string().contains("state mismatch"));
    }

    #[test]
    fn auto_refresh_when_expiring_soon_and_401_retry_on_api_call() {
        // Test 1: proactive refresh when expires_at_utc is within 60s
        let mock = MockServer::start(2, |idx, req| match idx {
            0 => {
                assert_eq!(req.method, "POST");
                assert_eq!(req.path, "/oauth/token");
                let body = String::from_utf8_lossy(&req.body);
                assert!(body.contains("grant_type=refresh_token"));
                assert!(body.contains("refresh_token=old_ref"));
                MockResponse::json(
                    200,
                    r#"{"access_token":"fresh_acc","expires_in":7200,"refresh_token":"new_ref"}"#,
                )
            }
            1 => {
                assert_eq!(req.path, "/files/info");
                assert_eq!(
                    req.headers.get("authorization").unwrap(),
                    "Bearer fresh_acc"
                );
                MockResponse::json(
                    200,
                    r#"{"totalFiles":3,"totalSize":1024,"usedQuota":1024,"maxQuota":4096}"#,
                )
            }
            _ => unreachable!(),
        });

        let dir = tempdir().expect("tempdir");
        let creds_path = dir.path().join(NESTRIP_CREDENTIALS_FILENAME);
        let cfg = NestripConfig {
            client_id: "cid".to_string(),
            ..Default::default()
        };
        let creds = NestripCredentials {
            client_secret: "csec".to_string(),
            access_token: Some("expiring_acc".to_string()),
            refresh_token: Some("old_ref".to_string()),
            expires_at_utc: Some(Utc::now().timestamp() + 10),
            ..Default::default()
        };
        let mut client = NestripClient::new(cfg.clone(), creds, Some(creds_path.clone()))
            .with_api_base_override(mock.base_url.clone());

        let stats = client.fetch_file_stats().expect("fetch after auto refresh");
        assert_eq!(stats.total_files, 3);
        assert!((stats.quota_fraction().unwrap() - 0.25).abs() < 1e-6);
        assert_eq!(
            client.credentials().access_token.as_deref(),
            Some("fresh_acc")
        );
        assert_eq!(
            client.credentials().refresh_token.as_deref(),
            Some("new_ref")
        );
        let saved = NestripCredentials::load_or_default(&creds_path).expect("load rotated");
        assert_eq!(saved.refresh_token.as_deref(), Some("new_ref"));

        // Test 2: reactive 401 -> refresh -> retry once on GET /files/folders
        let mock_401 = MockServer::start(3, |idx, req| match idx {
            0 => {
                assert_eq!(req.path, "/files/folders");
                assert_eq!(
                    req.headers.get("authorization").unwrap(),
                    "Bearer revoked_acc"
                );
                MockResponse::json(401, r#"{"message":"token revoked"}"#)
            }
            1 => {
                assert_eq!(req.path, "/oauth/token");
                MockResponse::json(
                    200,
                    r#"{"access_token":"recovered_acc","expires_in":3600,"refresh_token":"ref_2"}"#,
                )
            }
            2 => {
                assert_eq!(req.path, "/files/folders");
                assert_eq!(
                    req.headers.get("authorization").unwrap(),
                    "Bearer recovered_acc"
                );
                MockResponse::json(
                    200,
                    r#"[{"id":"f1","name":"Highlights","fileCount":2,"public":false}]"#,
                )
            }
            _ => unreachable!(),
        });

        let creds_401 = NestripCredentials {
            client_secret: "csec".to_string(),
            access_token: Some("revoked_acc".to_string()),
            refresh_token: Some("ref_1".to_string()),
            expires_at_utc: Some(Utc::now().timestamp() + 3600),
            ..Default::default()
        };
        let mut client_401 = NestripClient::new(cfg, creds_401, None)
            .with_api_base_override(mock_401.base_url.clone());
        let folders = client_401
            .fetch_folders()
            .expect("retry after 401 succeeds");
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].name, "Highlights");
    }

    #[test]
    fn streaming_multipart_upload_with_and_without_folder_progress_and_401_retry() {
        let dir = tempdir().expect("tempdir");
        let clip_path = dir.path().join("valorant_ace.mp4");
        let payload = vec![0xABu8; 128 * 1024];
        fs::write(&clip_path, &payload).expect("write clip");

        // 1. Upload with folder + API key auth (raw key, no Bearer prefix) + progress reaches 1.0
        let mock = MockServer::start(1, |_, req| {
            assert_eq!(req.method, "POST");
            assert_eq!(req.path, "/files/upload");
            assert_eq!(
                req.headers.get("authorization").unwrap(),
                "nest_api_key_999"
            );
            let ct = req.headers.get("content-type").unwrap();
            assert!(ct.starts_with("multipart/form-data; boundary=----cliprsBoundary"));
            let body_str = String::from_utf8_lossy(&req.body);
            assert!(body_str.contains("name=\"folder\"\r\n\r\nfolder-uuid-42\r\n"));
            assert!(body_str.contains("name=\"file\"; filename=\"valorant_ace.mp4\""));
            assert!(body_str.contains("Content-Type: video/mp4"));
            assert!(req.body.windows(1024).any(|w| w == [0xABu8; 1024]));

            MockResponse::json(
                200,
                r#"{"fileName":"abc.mp4","cdnFileName":"cdn_abc.mp4","deletionURL":"https://nest.rip/del/1","fileURL":"https://cdn.nest.rip/abc.mp4","accessibleURL":"https://nest.rip/abc"}"#,
            )
        });

        let cfg = NestripConfig {
            auth_mode: NestripAuthMode::ApiKey,
            ..Default::default()
        };
        let creds = NestripCredentials {
            api_key: "nest_api_key_999".to_string(),
            ..Default::default()
        };
        let mut client =
            NestripClient::new(cfg, creds, None).with_api_base_override(mock.base_url.clone());

        let progress_values = Arc::new(StdMutex::new(Vec::<f32>::new()));
        let pv = Arc::clone(&progress_values);
        let resp = client
            .upload_file(&clip_path, Some("folder-uuid-42"), move |p| {
                pv.lock().unwrap().push(p);
            })
            .expect("upload with folder succeeds");

        assert_eq!(resp.file_name, "abc.mp4");
        assert_eq!(resp.best_share_url(), "https://nest.rip/abc");
        let observed = progress_values.lock().unwrap();
        assert!(!observed.is_empty());
        assert!((*observed.last().unwrap() - 1.0).abs() < 1e-6);

        // 2. Upload without folder + OAuth 401 refresh retry
        let mock_retry = MockServer::start(3, |idx, req| match idx {
            0 => {
                assert_eq!(req.path, "/files/upload");
                assert_eq!(req.headers.get("authorization").unwrap(), "Bearer stale");
                MockResponse::json(401, r#"{"message":"expired"}"#)
            }
            1 => {
                assert_eq!(req.path, "/oauth/token");
                MockResponse::json(
                    200,
                    r#"{"access_token":"fresh","expires_in":3600,"refresh_token":"ref_new"}"#,
                )
            }
            2 => {
                assert_eq!(req.path, "/files/upload");
                assert_eq!(req.headers.get("authorization").unwrap(), "Bearer fresh");
                let body_str = String::from_utf8_lossy(&req.body);
                assert!(!body_str.contains("name=\"folder\""));
                MockResponse::json(
                    200,
                    r#"{"fileName":"no_folder.mp4","fileURL":"https://nest.rip/f/no_folder.mp4","accessibleURL":""}"#,
                )
            }
            _ => unreachable!(),
        });

        let oauth_cfg = NestripConfig {
            auth_mode: NestripAuthMode::OAuth,
            client_id: "cid".to_string(),
            ..Default::default()
        };
        let oauth_creds = NestripCredentials {
            client_secret: "csec".to_string(),
            access_token: Some("stale".to_string()),
            refresh_token: Some("ref_old".to_string()),
            expires_at_utc: Some(Utc::now().timestamp() + 3600),
            ..Default::default()
        };
        let mut oauth_client = NestripClient::new(oauth_cfg, oauth_creds, None)
            .with_api_base_override(mock_retry.base_url.clone());

        let resp2 = oauth_client
            .upload_file(&clip_path, None, |_| {})
            .expect("upload retries once after 401 refresh");
        assert_eq!(resp2.best_share_url(), "https://nest.rip/f/no_folder.mp4");
        assert_eq!(mock_retry.requests().len(), 3);
    }

    #[test]
    fn upload_maps_413_429_retry_after_and_400_json_errors() {
        let dir = tempdir().expect("tempdir");
        let clip_path = dir.path().join("big.mp4");
        fs::write(&clip_path, b"tiny-test-bytes").expect("write clip");

        let mock = MockServer::start(3, |idx, _| match idx {
            0 => MockResponse::json(413, r#"{"message":"Max file size is 100MB"}"#),
            1 => MockResponse::json(429, r#"{"message":"Slow down"}"#)
                .with_header("Retry-After", "45"),
            2 => MockResponse::json(400, r#"{"message":"Invalid folder UUID"}"#),
            _ => unreachable!(),
        });

        let cfg = NestripConfig {
            auth_mode: NestripAuthMode::ApiKey,
            ..Default::default()
        };
        let creds = NestripCredentials {
            api_key: "key".to_string(),
            ..Default::default()
        };
        let mut client =
            NestripClient::new(cfg, creds, None).with_api_base_override(mock.base_url.clone());

        let err_413 = client
            .upload_file(&clip_path, None, |_| {})
            .unwrap_err()
            .to_string();
        assert!(err_413.contains("413"));
        assert!(err_413.contains("Max file size is 100MB"));

        let err_429 = client
            .upload_file(&clip_path, None, |_| {})
            .unwrap_err()
            .to_string();
        assert!(err_429.contains("429"));
        assert!(err_429.contains("45s"));
        assert!(err_429.contains("Slow down"));

        let err_400 = client
            .upload_file(&clip_path, Some("bad"), |_| {})
            .unwrap_err()
            .to_string();
        assert!(err_400.contains("400"));
        assert!(err_400.contains("Invalid folder UUID"));
    }

    #[test]
    fn verify_connection_works_for_api_key_even_when_userinfo_returns_401() {
        let mock = MockServer::start(3, |idx, req| match idx {
            0 => {
                assert_eq!(req.path, "/files/info");
                assert_eq!(req.headers.get("authorization").unwrap(), "raw_key_123");
                MockResponse::json(
                    200,
                    r#"{"totalFiles":5,"totalSize":2048,"usedQuota":2048,"maxQuota":10240}"#,
                )
            }
            1 => {
                assert_eq!(req.path, "/files/folders");
                MockResponse::json(200, r#"[]"#)
            }
            2 => {
                assert_eq!(req.path, "/oauth/userinfo");
                MockResponse::json(401, r#"{"message":"OAuth token required"}"#)
            }
            _ => unreachable!(),
        });

        let cfg = NestripConfig {
            auth_mode: NestripAuthMode::ApiKey,
            ..Default::default()
        };
        let creds = NestripCredentials {
            api_key: "raw_key_123".to_string(),
            ..Default::default()
        };
        let mut client =
            NestripClient::new(cfg, creds, None).with_api_base_override(mock.base_url.clone());

        let summary = client
            .verify_connection()
            .expect("api key verifies cleanly");
        assert!(summary.user.is_none());
        assert!(summary.folders.is_empty());
        assert_eq!(summary.stats.unwrap().total_files, 5);
    }

    #[test]
    fn public_oauth_app_allows_empty_client_secret_and_omits_it_from_token_form() {
        let mock = MockServer::start(5, |idx, req| match idx {
            0 => {
                assert_eq!(req.path, "/oauth/token");
                let body = String::from_utf8_lossy(&req.body);
                assert!(body.contains("grant_type=authorization_code"));
                assert!(body.contains("client_id=pub_client"));
                assert!(
                    !body.contains("client_secret="),
                    "empty client_secret must be omitted from form body: {body}"
                );
                MockResponse::json(
                    200,
                    r#"{"access_token":"pub_acc","expires_in":3600,"refresh_token":"pub_ref"}"#,
                )
            }
            1 => MockResponse::json(200, r#"{"preferred_username":"pubuser"}"#),
            2 => MockResponse::json(200, r#"[]"#),
            3 => MockResponse::json(
                200,
                r#"{"totalFiles":0,"totalSize":0,"usedQuota":0,"maxQuota":100}"#,
            ),
            4 => {
                assert_eq!(req.path, "/oauth/token");
                let body = String::from_utf8_lossy(&req.body);
                assert!(body.contains("grant_type=refresh_token"));
                assert!(body.contains("client_id=pub_client"));
                assert!(!body.contains("client_secret="));
                MockResponse::json(200, r#"{"access_token":"pub_acc_2"}"#)
            }
            _ => unreachable!(),
        });

        let dir = tempdir().expect("tempdir");
        let creds_path = dir.path().join(NESTRIP_CREDENTIALS_FILENAME);
        let cfg = NestripConfig {
            client_id: "pub_client".to_string(),
            ..Default::default()
        };

        let handle = start_oauth_flow_with_options(
            cfg.clone(),
            String::new(),
            creds_path.clone(),
            OAuthFlowOptions {
                open_browser: false,
                api_base_override: Some(mock.base_url.clone()),
                timeout: Duration::from_secs(10),
                bind_ephemeral_port: true,
            },
        )
        .expect("public OAuth app must not require client_secret");

        let state = handle
            .authorize_url()
            .split("state=")
            .nth(1)
            .unwrap()
            .to_string();
        let cb = send_raw_http(
            handle.local_port(),
            &format!("/callback?code=pub_code&state={state}"),
        );
        assert!(cb.starts_with("HTTP/1.1 200"));
        let res = handle
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(res.credentials.access_token.as_deref(), Some("pub_acc"));
        assert!(res.credentials.expires_at_utc.is_some());

        // Refresh without client_secret and omitting expires_in must clear stale expires_at_utc
        let mut client = NestripClient::new(cfg, res.credentials, Some(creds_path))
            .with_api_base_override(mock.base_url.clone());
        client
            .refresh_access_token()
            .expect("public refresh succeeds");
        assert_eq!(
            client.credentials().access_token.as_deref(),
            Some("pub_acc_2")
        );
        assert_eq!(client.credentials().expires_at_utc, None);
        assert!(!client
            .credentials()
            .is_access_token_expiring_soon(Utc::now().timestamp(), TOKEN_REFRESH_MARGIN_SECS));
    }

    #[test]
    fn token_exchange_and_refresh_reject_empty_access_token() {
        let mock = MockServer::start(2, |idx, _| match idx {
            0 => MockResponse::json(200, r#"{"access_token":"   ","expires_in":3600}"#),
            1 => MockResponse::json(200, r#"{"access_token":""}"#),
            _ => unreachable!(),
        });

        let cfg = NestripConfig {
            client_id: "cid".to_string(),
            ..Default::default()
        };
        let creds = NestripCredentials {
            refresh_token: Some("ref_1".to_string()),
            ..Default::default()
        };
        let mut client =
            NestripClient::new(cfg, creds, None).with_api_base_override(mock.base_url.clone());

        assert!(client.exchange_authorization_code("c").is_err());
        assert!(client.refresh_access_token().is_err());
    }

    #[test]
    fn oauth_callback_hardening_escapes_xss_sets_security_headers_and_checks_error_state() {
        // Error callback with mismatched state must be rejected as CSRF mismatch.
        let err = parse_oauth_callback_query(
            "error=access_denied&error_description=boom&state=wrong_state",
            "good_state",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("state mismatch"));

        // Long error_description is truncated cleanly.
        let long_desc = "x".repeat(500);
        let trunc_err = parse_oauth_callback_query(
            &format!("error=server_error&error_description={long_desc}&state=good_state"),
            "good_state",
        )
        .unwrap_err()
        .to_string();
        assert!(trunc_err.len() < 320);

        // Live loopback TCP check: XSS payload in error_description is HTML-escaped and security headers sent.
        let dir = tempdir().expect("tempdir");
        let creds_path = dir.path().join(NESTRIP_CREDENTIALS_FILENAME);
        let cfg = NestripConfig {
            client_id: "cid_xss".to_string(),
            ..Default::default()
        };
        let handle = start_oauth_flow_with_options(
            cfg,
            String::new(),
            creds_path,
            OAuthFlowOptions {
                open_browser: false,
                api_base_override: None,
                timeout: Duration::from_secs(10),
                bind_ephemeral_port: true,
            },
        )
        .expect("start flow");

        let state = handle
            .authorize_url()
            .split("state=")
            .nth(1)
            .unwrap()
            .to_string();
        let xss = percent_encode_rfc3986("<script>alert('xss')</script>");
        let raw_resp = send_raw_http(
            handle.local_port(),
            &format!("/callback?error=access_denied&error_description={xss}&state={state}"),
        );
        assert!(raw_resp.starts_with("HTTP/1.1 400"));
        assert!(raw_resp.contains("X-Content-Type-Options: nosniff"));
        assert!(raw_resp
            .contains("Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'"));
        assert!(
            !raw_resp.contains("<script>"),
            "raw <script> must never appear in callback HTML: {raw_resp}"
        );
        assert!(raw_resp.contains("&lt;script&gt;"));

        let _ = handle.recv_timeout(Duration::from_secs(5));
    }

    #[test]
    fn multipart_sanitizes_filenames_and_rejects_control_chars_in_folder_id() {
        assert_eq!(
            sanitize_multipart_filename(Path::new("evil\"name\r\nX-Inject: 1.mp4")),
            "evilnameX-Inject: 1.mp4"
        );
        assert_eq!(
            sanitize_multipart_filename(Path::new("\"\"\r\n")),
            "clip.mp4"
        );

        let dir = tempdir().expect("tempdir");
        let clip = dir.path().join("sample.mp4");
        fs::write(&clip, b"abc").expect("write");
        let cfg = NestripConfig {
            auth_mode: NestripAuthMode::ApiKey,
            ..Default::default()
        };
        let creds = NestripCredentials {
            api_key: "key".to_string(),
            ..Default::default()
        };
        let mut client = NestripClient::new(cfg, creds, None);
        assert!(client
            .upload_file(&clip, Some("bad\tfolder"), |_| {})
            .is_err());
        assert!(client
            .upload_file(&clip, Some("bad\x07folder"), |_| {})
            .is_err());
    }
}
