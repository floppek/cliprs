//! Native OS desktop integration helpers:
//! - Copy saved clip file directly to OS clipboard (`CF_HDROP` on Windows so Discord / Explorer
//!   paste uploads the `.mp4` file directly!)
//! - Copy plain text / share URLs to OS clipboard (`CF_UNICODETEXT` on Windows, `pbcopy` on macOS)
//! - Open validated `http://` / `https://` URLs in the system default web browser
//! - Reveal clip in OS file manager (`explorer.exe /select`, `open -R`, `xdg-open`)
//! - Windows Registry autostart (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`)

use std::path::Path;

use cliprs_common::{ClipError, Result};

/// Windows Registry subkey used for per-user startup applications.
pub const WINDOWS_RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// Windows Registry value name written by `cliprs`.
pub const WINDOWS_RUN_VALUE: &str = "cliprs";

/// Strip the Windows verbatim path prefix (`\\?\` or `\\?\UNC\`) that breaks shell APIs
/// such as `CF_HDROP` and `explorer.exe /select`.
pub fn strip_windows_verbatim_prefix(path_str: &str) -> String {
    if let Some(rest) = path_str.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = path_str.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        path_str.to_string()
    }
}

/// Encode a single file path as a double-NUL-terminated UTF-16 sequence required by Win32
/// `DROPFILES` (`CF_HDROP`).
pub fn build_dropfiles_utf16_payload(path_str: &str) -> Vec<u16> {
    let clean = strip_windows_verbatim_prefix(path_str);
    let mut wide: Vec<u16> = clean.encode_utf16().collect();
    // Single NUL terminates the filename; second NUL terminates the file list.
    wide.push(0);
    wide.push(0);
    wide
}

/// Encode UTF-8 text as a NUL-terminated UTF-16 sequence required by Win32 `CF_UNICODETEXT`.
pub fn build_unicode_clipboard_payload(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Strictly validate that `url` is a safe `http://` or `https://` URL without whitespace,
/// control characters, or shell metacharacters.
pub fn validate_browser_url(url: &str) -> Result<&str> {
    cliprs_common::config::validate_http_url_syntax(url)
        .map_err(|reason| ClipError::InvalidArgument(format!("invalid browser URL: {reason}")))?;
    Ok(url)
}

/// Format the Registry command string written to `HKCU\...\Run` for autostart.
pub fn format_autostart_command(exe_path: &Path) -> String {
    let clean = strip_windows_verbatim_prefix(&exe_path.to_string_lossy());
    format!("\"{clean}\" --minimized")
}

/// Copy `path` as a native file object onto the system clipboard (ready to paste directly into
/// Discord, Slack, or File Explorer).
pub fn copy_file_to_clipboard(path: &Path) -> Result<()> {
    if !path.exists() {
        return Err(ClipError::InvalidArgument(format!(
            "cannot copy non-existent clip to clipboard: {}",
            path.display()
        )));
    }

    let abs_path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());

    #[cfg(target_os = "windows")]
    {
        windows_impl::copy_file_to_clipboard(&abs_path)
    }

    #[cfg(target_os = "macos")]
    {
        use std::process::{Command, Stdio};

        let status = Command::new("/usr/bin/osascript")
            .args([
                "-e",
                "on run argv",
                "-e",
                "set the clipboard to POSIX file (item 1 of argv)",
                "-e",
                "end run",
                "--",
            ])
            .arg(&abs_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(ClipError::Io)?;

        if !status.success() {
            return Err(ClipError::Config(format!(
                "osascript clipboard copy exited with status {status}"
            )));
        }
        Ok(())
    }

    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        use std::io::Write;
        use std::process::{Command, Stdio};

        let uri = format!("file://{}\n", abs_path.display());
        for (cmd, args) in [
            ("wl-copy", &["--type", "text/uri-list"][..]),
            ("xclip", &["-selection", "clipboard", "-t", "text/uri-list"]),
        ] {
            if let Ok(mut child) = Command::new(cmd)
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(uri.as_bytes());
                }
                if child.wait().is_ok_and(|s| s.success()) {
                    return Ok(());
                }
            }
        }
        Err(ClipError::PlatformUnsupported(
            "no supported clipboard utility (wl-copy / xclip) found".to_string(),
        ))
    }
}

/// Copy plain UTF-8 text (such as a `nest.rip` share link) onto the system clipboard.
pub fn copy_text_to_clipboard(text: &str) -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        windows_impl::copy_text_to_clipboard(text)
    }

    #[cfg(target_os = "macos")]
    {
        use std::io::Write;
        use std::process::{Command, Stdio};

        let mut child = Command::new("/usr/bin/pbcopy")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(ClipError::Io)?;

        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(text.as_bytes()).map_err(ClipError::Io)?;
        }

        let status = child.wait().map_err(ClipError::Io)?;
        if !status.success() {
            return Err(ClipError::Config(format!(
                "pbcopy exited with status {status}"
            )));
        }
        Ok(())
    }

    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        use std::io::Write;
        use std::process::{Command, Stdio};

        for (cmd, args) in [
            ("wl-copy", &[][..]),
            ("xclip", &["-selection", "clipboard"]),
        ] {
            if let Ok(mut child) = Command::new(cmd)
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(text.as_bytes());
                }
                if child.wait().is_ok_and(|s| s.success()) {
                    return Ok(());
                }
            }
        }
        Err(ClipError::PlatformUnsupported(
            "no supported clipboard utility (wl-copy / xclip) found".to_string(),
        ))
    }
}

/// Open an `http://` or `https://` URL in the user's default web browser.
///
/// Rejects non-HTTP(S) schemes and any control characters to prevent shell/protocol injection.
pub fn open_url_in_browser(url: &str) -> Result<()> {
    let validated = validate_browser_url(url)?;

    #[cfg(target_os = "windows")]
    {
        windows_impl::open_url_in_browser(validated)
    }

    #[cfg(target_os = "macos")]
    {
        use std::process::{Command, Stdio};

        Command::new("/usr/bin/open")
            .arg(validated)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(ClipError::Io)?;
        Ok(())
    }

    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        use std::process::{Command, Stdio};

        Command::new("xdg-open")
            .arg(validated)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(ClipError::Io)?;
        Ok(())
    }
}

/// Open the OS file manager focused on `path` (selecting the file when `path` is a file, or
/// opening the directory directly when `path` is a directory).
pub fn open_folder_selecting(path: &Path) -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        use std::process::Command;

        let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let clean = strip_windows_verbatim_prefix(&resolved.to_string_lossy());
        if resolved.is_dir() {
            Command::new("explorer.exe").arg(&clean).spawn()?;
        } else {
            Command::new("explorer.exe")
                .raw_arg(format!("/select,\"{clean}\""))
                .spawn()?;
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    {
        use std::process::Command;

        if path.is_dir() {
            Command::new("/usr/bin/open").arg(path).spawn()?;
        } else {
            Command::new("/usr/bin/open").arg("-R").arg(path).spawn()?;
        }
        Ok(())
    }

    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        use std::process::Command;

        let target = if path.is_dir() {
            path
        } else {
            path.parent().unwrap_or(path)
        };
        Command::new("xdg-open").arg(target).spawn()?;
        Ok(())
    }
}

/// Open the macOS System Settings -> Privacy & Security -> Screen Recording pane so the user
/// can grant screen capture permission.
///
/// Harmless no-op returning `Ok(())` on non-macOS platforms.
pub fn open_screen_recording_settings() -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::process::{Command, Stdio};

        const SCREEN_RECORDING_SETTINGS_URL: &str =
            "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture";

        let status = Command::new("/usr/bin/open")
            .arg(SCREEN_RECORDING_SETTINGS_URL)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(ClipError::Io)?;

        if !status.success() {
            return Err(ClipError::Config(format!(
                "failed to open macOS Screen Recording settings (exit {status})"
            )));
        }
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    {
        Ok(())
    }
}

/// Enable or disable automatic launch at Windows sign-in (`HKCU\...\Run\cliprs`).
///
/// Safe no-op on non-Windows platforms.
pub fn set_start_with_windows(enabled: bool) -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        windows_impl::set_start_with_windows(enabled)
    }

    #[cfg(not(target_os = "windows"))]
    {
        tracing::debug!(
            enabled,
            "start_with_windows is only active on Windows; ignoring on this platform"
        );
        Ok(())
    }
}

/// Returns `true` when the Windows autostart registry entry is currently configured.
///
/// Always returns `false` on non-Windows platforms.
pub fn is_start_with_windows_enabled() -> bool {
    #[cfg(target_os = "windows")]
    {
        windows_impl::is_start_with_windows_enabled()
    }

    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Hint the OS to reclaim unused physical pages from this process's working set (called when
/// hiding/minimizing the GUI to the system tray). No-op on non-Windows platforms.
pub fn trim_process_working_set() {
    #[cfg(target_os = "windows")]
    {
        windows_impl::trim_process_working_set();
    }
}

#[cfg(target_os = "windows")]
mod windows_impl {
    use std::mem::size_of;
    use std::path::Path;
    use std::ptr;

    use cliprs_common::{ClipError, Result};
    use windows::Win32::Foundation::{
        GlobalFree, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HANDLE, HGLOBAL, POINT,
    };
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE, GMEM_ZEROINIT,
    };
    use windows::Win32::System::Ole::{CF_HDROP, CF_UNICODETEXT};
    use windows::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
        RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE,
        REG_OPTION_NON_VOLATILE, REG_SZ,
    };
    use windows::Win32::UI::Shell::{ShellExecuteW, DROPFILES};
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows_core::{BOOL, PCWSTR};

    use super::{
        build_dropfiles_utf16_payload, build_unicode_clipboard_payload, format_autostart_command,
        WINDOWS_RUN_KEY, WINDOWS_RUN_VALUE,
    };

    struct ClipboardGuard;

    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            // SAFETY: Matches a successful `OpenClipboard` call on the same thread.
            let _ = unsafe { CloseClipboard() };
        }
    }

    struct HGlobalGuard {
        handle: Option<HGLOBAL>,
    }

    impl HGlobalGuard {
        fn new(handle: HGLOBAL) -> Self {
            Self {
                handle: Some(handle),
            }
        }

        fn disarm(&mut self) {
            self.handle = None;
        }
    }

    impl Drop for HGlobalGuard {
        fn drop(&mut self) {
            if let Some(h) = self.handle.take() {
                // SAFETY: Only freed when ownership was NOT transferred to `SetClipboardData`.
                let _ = unsafe { GlobalFree(Some(h)) };
            }
        }
    }

    struct RegKeyGuard(HKEY);

    impl Drop for RegKeyGuard {
        fn drop(&mut self) {
            // SAFETY: Valid `HKEY` opened/created by `RegOpenKeyExW` or `RegCreateKeyExW`.
            let _ = unsafe { RegCloseKey(self.0) };
        }
    }

    fn to_wide_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn copy_file_to_clipboard(path: &Path) -> Result<()> {
        let wide_paths = build_dropfiles_utf16_payload(&path.to_string_lossy());
        let header_bytes = size_of::<DROPFILES>();
        let path_bytes = wide_paths.len().saturating_mul(size_of::<u16>());
        let total_bytes = header_bytes.saturating_add(path_bytes);

        // SAFETY: Allocates moveable global memory sized for `DROPFILES` + double-NUL UTF-16 path.
        let hmem = unsafe { GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, total_bytes) }
            .map_err(|err| ClipError::Config(format!("GlobalAlloc failed for clipboard: {err}")))?;
        let mut hmem_guard = HGlobalGuard::new(hmem);

        // SAFETY: `hmem` is a valid non-null moveable allocation of `total_bytes`.
        let locked = unsafe { GlobalLock(hmem) };
        if locked.is_null() {
            return Err(ClipError::Config(
                "GlobalLock returned null for CF_HDROP buffer".to_string(),
            ));
        }

        let header = DROPFILES {
            pFiles: header_bytes as u32,
            pt: POINT { x: 0, y: 0 },
            fNC: BOOL(0),
            fWide: BOOL(1),
        };

        // SAFETY: `locked` points to `total_bytes` writable zeroed bytes; header + UTF-16 payload
        // fit exactly within the allocation without overlap.
        unsafe {
            ptr::write_unaligned(locked.cast::<DROPFILES>(), header);
            let payload_dst = locked.cast::<u8>().add(header_bytes);
            ptr::copy_nonoverlapping(wide_paths.as_ptr().cast::<u8>(), payload_dst, path_bytes);
            let _ = GlobalUnlock(hmem);
        }

        // SAFETY: Opening clipboard for current task (no owner HWND) and closing via RAII guard.
        unsafe { OpenClipboard(None) }
            .map_err(|err| ClipError::Config(format!("OpenClipboard failed: {err}")))?;
        let _clip_guard = ClipboardGuard;

        // SAFETY: Clipboard is currently open by this thread.
        unsafe { EmptyClipboard() }
            .map_err(|err| ClipError::Config(format!("EmptyClipboard failed: {err}")))?;

        // SAFETY: Transfers ownership of `hmem` to the Windows clipboard upon `Ok`.
        unsafe { SetClipboardData(u32::from(CF_HDROP.0), Some(HANDLE(hmem.0))) }.map_err(
            |err| ClipError::Config(format!("SetClipboardData(CF_HDROP) failed: {err}")),
        )?;

        // Per Win32 contract, the system now owns `hmem`; do not free it.
        hmem_guard.disarm();
        Ok(())
    }

    pub fn copy_text_to_clipboard(text: &str) -> Result<()> {
        let wide = build_unicode_clipboard_payload(text);
        let byte_len = wide.len().saturating_mul(size_of::<u16>());

        // SAFETY: Allocates moveable global memory sized for NUL-terminated UTF-16 text.
        let hmem =
            unsafe { GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, byte_len) }.map_err(|err| {
                ClipError::Config(format!("GlobalAlloc failed for text clipboard: {err}"))
            })?;
        let mut hmem_guard = HGlobalGuard::new(hmem);

        // SAFETY: `hmem` is a valid non-null moveable allocation of `byte_len`.
        let locked = unsafe { GlobalLock(hmem) };
        if locked.is_null() {
            return Err(ClipError::Config(
                "GlobalLock returned null for CF_UNICODETEXT buffer".to_string(),
            ));
        }

        // SAFETY: `locked` points to `byte_len` writable bytes; `wide` does not overlap.
        unsafe {
            ptr::copy_nonoverlapping(wide.as_ptr().cast::<u8>(), locked.cast::<u8>(), byte_len);
            let _ = GlobalUnlock(hmem);
        }

        // SAFETY: Opening clipboard for current task (no owner HWND) and closing via RAII guard.
        unsafe { OpenClipboard(None) }
            .map_err(|err| ClipError::Config(format!("OpenClipboard failed: {err}")))?;
        let _clip_guard = ClipboardGuard;

        // SAFETY: Clipboard is currently open by this thread.
        unsafe { EmptyClipboard() }
            .map_err(|err| ClipError::Config(format!("EmptyClipboard failed: {err}")))?;

        // SAFETY: Transfers ownership of `hmem` to the Windows clipboard upon `Ok`.
        unsafe { SetClipboardData(u32::from(CF_UNICODETEXT.0), Some(HANDLE(hmem.0))) }.map_err(
            |err| ClipError::Config(format!("SetClipboardData(CF_UNICODETEXT) failed: {err}")),
        )?;

        // Per Win32 contract, the system now owns `hmem`; do not free it.
        hmem_guard.disarm();
        Ok(())
    }

    pub fn open_url_in_browser(url: &str) -> Result<()> {
        let verb = to_wide_nul("open");
        let target = to_wide_nul(url);

        // SAFETY: `verb` and `target` are NUL-terminated UTF-16 strings; `url` has been
        // strictly validated as `http://` or `https://` without control characters.
        let result = unsafe {
            ShellExecuteW(
                None,
                PCWSTR(verb.as_ptr()),
                PCWSTR(target.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        let code = result.0 as isize;
        if code <= 32 {
            return Err(ClipError::Config(format!(
                "ShellExecuteW failed to open browser URL (code {code})"
            )));
        }
        Ok(())
    }

    pub fn set_start_with_windows(enabled: bool) -> Result<()> {
        let subkey = to_wide_nul(WINDOWS_RUN_KEY);
        let value_name = to_wide_nul(WINDOWS_RUN_VALUE);

        if enabled {
            let exe = std::env::current_exe()?;
            let command = format_autostart_command(&exe);
            let command_wide = to_wide_nul(&command);
            // SAFETY: Reinterpreting `&[u16]` as LE bytes of exact length `len * 2` for `REG_SZ`.
            let data_bytes: &[u8] = unsafe {
                std::slice::from_raw_parts(
                    command_wide.as_ptr().cast::<u8>(),
                    command_wide.len() * size_of::<u16>(),
                )
            };

            let mut key = HKEY::default();
            // SAFETY: Standard HKCU Run key creation/open with `KEY_SET_VALUE`.
            let status = unsafe {
                RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    PCWSTR(subkey.as_ptr()),
                    None,
                    PCWSTR::null(),
                    REG_OPTION_NON_VOLATILE,
                    KEY_SET_VALUE,
                    None,
                    &mut key,
                    None,
                )
            };
            if status != ERROR_SUCCESS {
                return Err(ClipError::Config(format!(
                    "RegCreateKeyExW failed for HKCU Run key: {status:?}"
                )));
            }
            let _guard = RegKeyGuard(key);

            // SAFETY: `key` is open with `KEY_SET_VALUE`, `value_name` is NUL-terminated UTF-16,
            // and `data_bytes` contains a NUL-terminated UTF-16 `REG_SZ` string.
            let set_status = unsafe {
                RegSetValueExW(
                    key,
                    PCWSTR(value_name.as_ptr()),
                    None,
                    REG_SZ,
                    Some(data_bytes),
                )
            };
            if set_status != ERROR_SUCCESS {
                return Err(ClipError::Config(format!(
                    "RegSetValueExW failed for cliprs autostart: {set_status:?}"
                )));
            }
        } else {
            let mut key = HKEY::default();
            // SAFETY: Open HKCU Run key to delete the `cliprs` autostart entry if present.
            let status = unsafe {
                RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    PCWSTR(subkey.as_ptr()),
                    None,
                    KEY_SET_VALUE,
                    &mut key,
                )
            };
            if status == ERROR_FILE_NOT_FOUND {
                return Ok(());
            }
            if status != ERROR_SUCCESS {
                return Err(ClipError::Config(format!(
                    "RegOpenKeyExW failed for HKCU Run key: {status:?}"
                )));
            }
            let _guard = RegKeyGuard(key);

            // SAFETY: `key` is open with `KEY_SET_VALUE` and `value_name` is NUL-terminated.
            let del_status = unsafe { RegDeleteValueW(key, PCWSTR(value_name.as_ptr())) };
            if del_status != ERROR_SUCCESS && del_status != ERROR_FILE_NOT_FOUND {
                return Err(ClipError::Config(format!(
                    "RegDeleteValueW failed for cliprs autostart: {del_status:?}"
                )));
            }
        }

        Ok(())
    }

    pub fn trim_process_working_set() {
        use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
        // Passing `(usize::MAX, usize::MAX)` asks the Windows memory manager to trim idle pages
        // (e.g., unused GPU/shader-compiler/UI pages) out of the working set immediately.
        let _ = unsafe { SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX) };
    }

    pub fn is_start_with_windows_enabled() -> bool {
        let subkey = to_wide_nul(WINDOWS_RUN_KEY);
        let value_name = to_wide_nul(WINDOWS_RUN_VALUE);
        let mut key = HKEY::default();

        // SAFETY: Read-only query on HKCU Run key.
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey.as_ptr()),
                None,
                KEY_QUERY_VALUE,
                &mut key,
            )
        };
        if status != ERROR_SUCCESS {
            return false;
        }
        let _guard = RegKeyGuard(key);

        let mut byte_len: u32 = 0;
        // SAFETY: Size-only query (`lpdata = None`) on open `key`.
        let query_status = unsafe {
            RegQueryValueExW(
                key,
                PCWSTR(value_name.as_ptr()),
                None,
                None,
                None,
                Some(&mut byte_len),
            )
        };
        query_status == ERROR_SUCCESS && byte_len > 2
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_windows_verbatim_prefixes_cleanly() {
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\C:\Users\Alex\Videos\cliprs\clip.mp4"),
            r"C:\Users\Alex\Videos\cliprs\clip.mp4"
        );
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\UNC\server\share\clip.mp4"),
            r"\\server\share\clip.mp4"
        );
        assert_eq!(
            strip_windows_verbatim_prefix("/Users/alex/Movies/clip.mp4"),
            "/Users/alex/Movies/clip.mp4"
        );
    }

    #[test]
    fn dropfiles_payload_is_double_nul_terminated_utf16() {
        let wide = build_dropfiles_utf16_payload(r"\\?\C:\Clips\test.mp4");
        let expected: Vec<u16> = r"C:\Clips\test.mp4".encode_utf16().collect();
        assert_eq!(&wide[..expected.len()], expected.as_slice());
        assert_eq!(&wide[expected.len()..], &[0, 0]);
    }

    #[test]
    fn autostart_command_quotes_executable_with_minimized_flag() {
        let cmd = format_autostart_command(Path::new(r"\\?\C:\Program Files\cliprs\cliprs.exe"));
        assert_eq!(cmd, "\"C:\\Program Files\\cliprs\\cliprs.exe\" --minimized");
    }

    #[test]
    fn copy_clipboard_rejects_missing_file() {
        assert!(copy_file_to_clipboard(Path::new("/nonexistent/cliprs_missing.mp4")).is_err());
    }

    #[test]
    fn unicode_clipboard_payload_is_nul_terminated_utf16() {
        let wide = build_unicode_clipboard_payload("https://nest.rip/f/abc");
        let expected: Vec<u16> = "https://nest.rip/f/abc".encode_utf16().collect();
        assert_eq!(&wide[..expected.len()], expected.as_slice());
        assert_eq!(wide.last().copied(), Some(0));
    }

    #[test]
    fn browser_url_validation_allows_http_https_and_rejects_unsafe_inputs() {
        assert_eq!(
            validate_browser_url(
                "https://nest.rip/oauth/authorize?client_id=abc&scope=identify%20uploads.write#frag"
            )
            .unwrap(),
            "https://nest.rip/oauth/authorize?client_id=abc&scope=identify%20uploads.write#frag"
        );
        assert_eq!(
            validate_browser_url("http://127.0.0.1:24680/callback").unwrap(),
            "http://127.0.0.1:24680/callback"
        );
        assert_eq!(
            validate_browser_url("http://[::1]:24680/callback").unwrap(),
            "http://[::1]:24680/callback"
        );
        for bad in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "cmd.exe /c calc",
            "https://nest.rip/\r\nInjected",
            "https://nest.rip/\0null",
            "https://nest.rip/has space",
            "https://nest.rip/\"quoted\"",
            "https://nest.rip/'single'",
            "https://nest.rip/`whoami`",
            "https://nest.rip/a\\b",
            "https://nest.rip/<script>",
            "https://nest.rip/a|b",
            "https://nest.rip/a^b",
            "https://nest.rip/{a}",
            "https://nest.rip/$HOME",
            "https://nest.rip/a;b",
            "https://",
            "https:///path",
            "https://?q=1",
            "https://#foo",
            "https://:80",
            "https://@evil.com",
            "https://[]/path",
            "",
        ] {
            assert!(
                validate_browser_url(bad).is_err(),
                "validate_browser_url should reject {bad:?}"
            );
        }
    }
}
