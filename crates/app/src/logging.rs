//! Persistent file logging, crash backtrace capture, and native fatal error dialogs.
//!
//! Because desktop users launch `cliprs` directly from Start Menu / Applications without an
//! attached terminal, runtime logs are written to `<data_dir>/cliprs/cliprs.log` (truncated on
//! startup when exceeding 5 MiB) and unexpected panics write a diagnostic report to
//! `<data_dir>/cliprs/cliprs-crash.log`.

use std::backtrace::Backtrace;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::Local;
use parking_lot::Mutex;
use tracing_subscriber::fmt::writer::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

/// Maximum log file size (5 MiB) before truncating on application startup.
pub const MAX_LOG_FILE_BYTES: u64 = 5 * 1024 * 1024;

/// Maximum crash log size (1 MiB) before truncating on subsequent crashes.
const MAX_CRASH_LOG_BYTES: u64 = 1024 * 1024;

/// Primary runtime log file name inside [`logs_dir`].
pub const LOG_FILE_NAME: &str = "cliprs.log";

/// Crash backtrace log file name inside [`logs_dir`].
pub const CRASH_LOG_FILE_NAME: &str = "cliprs-crash.log";

/// Directory storing persistent runtime and crash logs (`<data_dir>/cliprs`).
pub fn logs_dir() -> PathBuf {
    if let Some(base_dirs) = directories::BaseDirs::new() {
        return base_dirs.data_local_dir().join("cliprs");
    }
    std::env::temp_dir().join("cliprs")
}

/// Full path to the runtime log file (`<data_dir>/cliprs/cliprs.log`).
pub fn log_file_path() -> PathBuf {
    logs_dir().join(LOG_FILE_NAME)
}

/// Full path to the crash report file (`<data_dir>/cliprs/cliprs-crash.log`).
pub fn crash_log_path() -> PathBuf {
    logs_dir().join(CRASH_LOG_FILE_NAME)
}

/// Open `path` for appending logs, creating parent directories and truncating the file first if
/// its existing size exceeds `max_bytes`.
pub fn open_log_file(path: &Path, max_bytes: u64) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let should_truncate = fs::metadata(path)
        .map(|meta| meta.len() > max_bytes)
        .unwrap_or(false);

    let mut opts = OpenOptions::new();
    opts.create(true).write(true);
    if should_truncate {
        opts.truncate(true);
    } else {
        opts.append(true);
    }

    opts.open(path)
}

/// Thread-safe `tracing_subscriber` writer backed by a shared log [`File`].
#[derive(Clone)]
struct SharedFileMakeWriter {
    file: Arc<Mutex<File>>,
}

struct SharedFileWriterGuard {
    file: Arc<Mutex<File>>,
}

impl<'a> MakeWriter<'a> for SharedFileMakeWriter {
    type Writer = SharedFileWriterGuard;

    fn make_writer(&'a self) -> Self::Writer {
        SharedFileWriterGuard {
            file: Arc::clone(&self.file),
        }
    }
}

impl Write for SharedFileWriterGuard {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut file = self.file.lock();
        file.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut file = self.file.lock();
        file.flush()
    }
}

/// Initialize global `tracing` logging writing plain-text logs to `<data_dir>/cliprs/cliprs.log`
/// and optionally mirroring formatted output to `stderr` when attached to a console.
///
/// Safe to call even if the log directory is unwritable (degrades gracefully to `stderr`).
pub fn init_logging(also_stderr: bool) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    let file_layer = match open_log_file(&log_file_path(), MAX_LOG_FILE_BYTES) {
        Ok(file) => {
            let writer = SharedFileMakeWriter {
                file: Arc::new(Mutex::new(file)),
            };
            Some(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_target(true)
                    .with_writer(writer),
            )
        }
        Err(err) => {
            if also_stderr {
                eprintln!(
                    "cliprs: warning: could not open log file {}: {err}",
                    log_file_path().display()
                );
            }
            None
        }
    };

    let stderr_layer = also_stderr.then(|| {
        tracing_subscriber::fmt::layer()
            .with_target(true)
            .with_writer(io::stderr)
    });

    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(file_layer)
        .with(stderr_layer)
        .try_init();
}

/// Format a human-readable panic / crash diagnostic entry.
pub fn format_crash_report(
    timestamp: &str,
    thread_name: &str,
    location: &str,
    message: &str,
    backtrace: &str,
) -> String {
    format!(
        "=== cliprs crash report ===\n\
         Timestamp : {timestamp}\n\
         Version   : {}\n\
         OS / Arch : {} / {}\n\
         Thread    : {thread_name}\n\
         Location  : {location}\n\
         Message   : {message}\n\
         Backtrace :\n\
         {backtrace}\n\n",
        crate::VERSION,
        std::env::consts::OS,
        std::env::consts::ARCH,
    )
}

fn extract_panic_message(info: &PanicHookInfo<'_>) -> String {
    if let Some(s) = info.payload().downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = info.payload().downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

fn write_crash_report_to(path: &Path, report: &str) -> io::Result<()> {
    let mut file = open_log_file(path, MAX_CRASH_LOG_BYTES)?;
    file.write_all(report.as_bytes())?;
    file.flush()
}

/// Install a process-wide panic hook that writes a full diagnostic crash report and backtrace to
/// `<data_dir>/cliprs/cliprs-crash.log` while preserving any previously registered hook.
pub fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let timestamp = Local::now().to_rfc3339();
        let current_thread = std::thread::current();
        let thread_name = current_thread.name().unwrap_or("<unnamed>");
        let location = info
            .location()
            .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()))
            .unwrap_or_else(|| "<unknown>".to_string());
        let message = extract_panic_message(info);
        let backtrace = Backtrace::force_capture().to_string();

        let report = format_crash_report(&timestamp, thread_name, &location, &message, &backtrace);
        let crash_path = crash_log_path();
        let _ = write_crash_report_to(&crash_path, &report);

        previous(info);
    }));
}

/// Display a native OS modal error dialog so GUI users never experience a silent startup failure.
///
/// - **Windows**: Win32 `MessageBoxW(..., MB_OK | MB_ICONERROR)`.
/// - **macOS**: `osascript` native critical `display alert` (arguments passed via `argv`, avoiding
///   AppleScript injection).
/// - **Linux / other**: `zenity --error`, falling back to `notify-send -u critical`, then `stderr`.
pub fn show_fatal_error_dialog(title: &str, message: &str) {
    tracing::error!(title = %title, message = %message, "fatal application error");

    #[cfg(target_os = "windows")]
    {
        windows_dialog::show_error_box(title, message);
    }

    #[cfg(target_os = "macos")]
    {
        use std::process::{Command, Stdio};

        let shown = Command::new("osascript")
            .args([
                "-e",
                "on run argv",
                "-e",
                "display alert (item 1 of argv) message (item 2 of argv) as critical buttons {\"OK\"} default button \"OK\"",
                "-e",
                "end run",
                "--",
            ])
            .arg(title)
            .arg(message)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());

        if !shown {
            eprintln!("{title}: {message}");
        }
    }

    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        use std::process::{Command, Stdio};

        let zenity_ok = Command::new("zenity")
            .arg("--error")
            .arg(format!("--title={title}"))
            .arg(format!("--text={message}"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());

        if !zenity_ok {
            let notify_ok = Command::new("notify-send")
                .args(["-u", "critical", "--", title, message])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());

            if !notify_ok {
                eprintln!("{title}: {message}");
            }
        }
    }
}

#[cfg(target_os = "windows")]
mod windows_dialog {
    use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
    use windows_core::PCWSTR;

    pub(super) fn show_error_box(title: &str, message: &str) {
        let title_wide: Vec<u16> = title
            .encode_utf16()
            .filter(|&u| u != 0)
            .chain(std::iter::once(0))
            .collect();
        let message_wide: Vec<u16> = message
            .encode_utf16()
            .filter(|&u| u != 0)
            .chain(std::iter::once(0))
            .collect();

        // SAFETY: Both `message_wide` and `title_wide` are valid NUL-terminated UTF-16 buffers
        // living for the entire duration of the modal `MessageBoxW` call.
        unsafe {
            let _ = MessageBoxW(
                None,
                PCWSTR(message_wide.as_ptr()),
                PCWSTR(title_wide.as_ptr()),
                MB_OK | MB_ICONERROR,
            );
        }
    }
}

/// Summary of a generated diagnostic ZIP bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticBundleReport {
    pub output_path: PathBuf,
    pub files_included: usize,
    pub bytes_written: u64,
}

/// Build a redacted text snapshot of `cliprs` system/hardware info suitable for bug reports.
/// Excludes usernames, private paths, game/window titles, device names, and credentials.
pub fn build_redacted_diagnostics_summary(config: &cliprs_common::AppConfig) -> String {
    let mut lines = Vec::new();
    lines.push("cliprs diagnostic summary".to_string());
    lines.push(format!("timestamp: {}", Local::now().to_rfc3339()));
    lines.push(format!("version: {}", crate::VERSION));
    lines.push(format!(
        "os_arch: {} / {}",
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    lines.push(format!(
        "ffmpeg_available: {}",
        cliprs_common::find_ffmpeg().is_some()
    ));
    lines.push(format!(
        "ffprobe_available: {}",
        cliprs_common::find_ffprobe().is_some()
    ));
    let res_label = match config.capture.resolution {
        cliprs_common::ResolutionPreset::Source => "source".to_string(),
        cliprs_common::ResolutionPreset::P1080 => "1080p".to_string(),
        cliprs_common::ResolutionPreset::P720 => "720p".to_string(),
        cliprs_common::ResolutionPreset::Custom { width, height } => format!("{width}x{height}"),
    };
    lines.push(format!(
        "config_summary: codec={}, fps={}, res={}, bitrate_kbps={}, buffer_secs={}, max_ram_mb={}, games_only={}, mic_enabled={}, voice_chat_enabled={}",
        config.encoder.codec,
        config.capture.fps,
        res_label,
        config.video_bitrate_kbps(),
        config.buffer.duration_secs,
        config.buffer.max_memory_mb,
        config.games_only(),
        config.audio.microphone.enabled,
        config.audio.voice_chat.enabled,
    ));

    let monitors = cliprs_capture::enumerate_displays();
    lines.push(format!("display_count: {}", monitors.len()));
    for (idx, m) in monitors.iter().enumerate() {
        lines.push(format!(
            "display_{idx}: {}x{} primary={}",
            m.width, m.height, m.is_primary
        ));
    }

    for codec in [
        cliprs_common::VideoCodec::H264,
        cliprs_common::VideoCodec::Hevc,
        cliprs_common::VideoCodec::Av1,
    ] {
        let encs: Vec<String> = cliprs_encoder::available_encoders(codec)
            .into_iter()
            .map(|e| format!("{}(hw={})", e.id, e.is_hardware))
            .collect();
        lines.push(format!("encoders_{codec}: {}", encs.join(", ")));
    }

    lines.join("\n") + "\n"
}

/// Default timestamped filename for an exported diagnostic ZIP bundle.
pub fn default_diagnostic_bundle_filename() -> String {
    format!(
        "cliprs-diagnostics-{}.zip",
        Local::now().format("%Y%m%d_%H%M%S")
    )
}

/// Export a redacted diagnostic ZIP bundle (`diagnostics.txt`, `cliprs.log`, and optional
/// `cliprs-crash.log`) atomically to `output_path` using a zero-dependency stored-ZIP writer.
pub fn export_diagnostic_bundle(
    output_path: &Path,
    config: &cliprs_common::AppConfig,
) -> io::Result<DiagnosticBundleReport> {
    export_diagnostic_bundle_from(
        output_path,
        &build_redacted_diagnostics_summary(config),
        &log_file_path(),
        &crash_log_path(),
    )
}

pub fn export_diagnostic_bundle_from(
    output_path: &Path,
    diagnostics_text: &str,
    log_path: &Path,
    crash_path: &Path,
) -> io::Result<DiagnosticBundleReport> {
    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let mut entries: Vec<(&str, Vec<u8>)> = vec![(
        "diagnostics.txt",
        crate::ui::components::redact_usernames_in_text(diagnostics_text).into_bytes(),
    )];

    for (name, path, cap) in [
        (LOG_FILE_NAME, log_path, MAX_LOG_FILE_BYTES),
        (CRASH_LOG_FILE_NAME, crash_path, MAX_CRASH_LOG_BYTES),
    ] {
        if let Ok(raw) = read_tail_bytes(path, cap as usize) {
            let text = String::from_utf8_lossy(&raw);
            let scrubbed = crate::ui::components::redact_usernames_in_text(&text);
            entries.push((name, scrubbed.into_bytes()));
        }
    }

    let zip_bytes = build_stored_zip(&entries);
    let temp_name = format!(
        ".{}.{}.part",
        output_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("cliprs-diagnostics.zip"),
        std::process::id()
    );
    let temp_path = output_path.with_file_name(temp_name);
    let write_res = (|| -> io::Result<()> {
        let mut f = File::create(&temp_path)?;
        f.write_all(&zip_bytes)?;
        f.flush()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&temp_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(&temp_path, output_path) {
        let _ = fs::remove_file(&temp_path);
        return Err(err);
    }

    Ok(DiagnosticBundleReport {
        output_path: output_path.to_path_buf(),
        files_included: entries.len(),
        bytes_written: zip_bytes.len() as u64,
    })
}

fn read_tail_bytes(path: &Path, max_bytes: usize) -> io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    if len > max_bytes as u64 {
        file.seek(SeekFrom::End(-(max_bytes as i64)))?;
    }
    let mut buf = Vec::with_capacity(len.min(max_bytes as u64) as usize);
    file.read_to_end(&mut buf)?;
    Ok(buf)
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// Minimal standards-compliant stored (method 0) ZIP archive writer with UTF-8 flag (`0x0800`).
fn build_stored_zip(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();

    for (name, data) in entries {
        let name_bytes = name.as_bytes();
        let crc = crc32_ieee(data);
        let size = data.len() as u32;
        let offset = out.len() as u32;

        // Local file header
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 filename
        out.extend_from_slice(&0u16.to_le_bytes()); // method: stored
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes()); // compressed
        out.extend_from_slice(&size.to_le_bytes()); // uncompressed
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        // Central directory header
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes()); // version made by
        central.extend_from_slice(&20u16.to_le_bytes()); // version needed
        central.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 filename
        central.extend_from_slice(&0u16.to_le_bytes()); // method: stored
        central.extend_from_slice(&0u16.to_le_bytes()); // mod time
        central.extend_from_slice(&0u16.to_le_bytes()); // mod date
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // extra len
        central.extend_from_slice(&0u16.to_le_bytes()); // comment len
        central.extend_from_slice(&0u16.to_le_bytes()); // disk number
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        central.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }

    let cd_offset = out.len() as u32;
    let cd_size = central.len() as u32;
    out.extend_from_slice(&central);

    // End of central directory record
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // disk number
    out.extend_from_slice(&0u16.to_le_bytes()); // cd disk
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment len
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_paths_have_expected_structure() {
        let dir = logs_dir();
        assert_eq!(dir.file_name().and_then(|s| s.to_str()), Some("cliprs"));
        assert_eq!(log_file_path(), dir.join(LOG_FILE_NAME));
        assert_eq!(crash_log_path(), dir.join(CRASH_LOG_FILE_NAME));
    }

    #[test]
    fn open_log_file_truncates_when_exceeding_max_size_and_appends_otherwise() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let path = dir.path().join("nested").join("cliprs.log");

        // Initial open creates file and appends.
        {
            let mut f = open_log_file(&path, 64).expect("open initial log");
            f.write_all(b"line-1\n").expect("write line-1");
            f.flush().expect("flush");
        }
        {
            let mut f = open_log_file(&path, 64).expect("re-open small log");
            f.write_all(b"line-2\n").expect("write line-2");
            f.flush().expect("flush");
        }
        let content = fs::read_to_string(&path).expect("read small log");
        assert_eq!(content, "line-1\nline-2\n");

        // Exceed max_bytes (64), then re-open -> must truncate cleanly.
        {
            let mut f = open_log_file(&path, 64).expect("open for bloat");
            f.write_all(&[b'x'; 128]).expect("write bloat");
            f.flush().expect("flush");
        }
        assert!(fs::metadata(&path).expect("meta").len() > 64);

        {
            let mut f = open_log_file(&path, 64).expect("re-open oversized log");
            f.write_all(b"fresh-start\n").expect("write fresh");
            f.flush().expect("flush");
        }
        let truncated = fs::read_to_string(&path).expect("read truncated log");
        assert_eq!(truncated, "fresh-start\n");
    }

    #[test]
    fn crash_report_formats_and_writes_cleanly() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let crash_path = dir.path().join("cliprs-crash.log");

        let report = format_crash_report(
            "2026-12-16T15:00:00Z",
            "main",
            "crates/app/src/main.rs:42:5",
            "synthetic panic test",
            "   0: cliprs::main",
        );
        assert!(report.contains("cliprs crash report"));
        assert!(report.contains(crate::VERSION));
        assert!(report.contains("synthetic panic test"));
        assert!(report.contains("crates/app/src/main.rs:42:5"));

        write_crash_report_to(&crash_path, &report).expect("write crash report");
        let stored = fs::read_to_string(&crash_path).expect("read crash report");
        assert_eq!(stored, report);
    }

    #[test]
    fn diagnostic_bundle_writes_valid_redacted_zip() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let log_path = dir.path().join("cliprs.log");
        let crash_path = dir.path().join("cliprs-crash.log");
        let bundle_path = dir.path().join("cliprs-diagnostics.zip");

        fs::write(
            &log_path,
            r"INFO opened C:\Users\AliceSmith\Videos\clip.mp4",
        )
        .unwrap();
        fs::write(&crash_path, "panic at /Users/alice/src/main.rs").unwrap();

        let report = export_diagnostic_bundle_from(
            &bundle_path,
            "version: 0.3.8\npath: C:\\Users\\AliceSmith\\Videos\n",
            &log_path,
            &crash_path,
        )
        .expect("export bundle");
        assert_eq!(report.files_included, 3);
        let bytes = fs::read(&bundle_path).expect("read zip");
        assert_eq!(&bytes[..4], b"PK\x03\x04");
        assert!(bytes.windows(4).any(|w| w == b"PK\x01\x02"));
        assert!(bytes.windows(4).any(|w| w == b"PK\x05\x06"));
        let as_text = String::from_utf8_lossy(&bytes);
        assert!(as_text.contains("diagnostics.txt"));
        assert!(as_text.contains("cliprs.log"));
        assert!(as_text.contains("cliprs-crash.log"));
        assert!(!as_text.contains("AliceSmith"));
        assert!(as_text.contains("[user]"));
    }
}
