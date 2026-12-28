//! Single-instance desktop application guard preventing duplicate competing `cliprs` processes.
//!
//! - **Windows**: Creates a per-session named Win32 mutex (`Local\cliprs-single-instance-v1`).
//!   If an instance is already running, restores and focuses the existing `"cliprs"` window via
//!   `FindWindowW` + `ShowWindow` + `SetForegroundWindow` before exiting cleanly.
//! - **Unix / macOS**: Acquires an exclusive non-blocking OS file lock (`File::try_lock`) on
//!   `<cache_dir>/cliprs/cliprs.lock` using Rust's standard library (zero extra dependencies).

#[cfg(unix)]
use std::fs::{self, File, OpenOptions, TryLockError};
#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::path::{Path, PathBuf};

use cliprs_common::Result;

/// Per-session Windows named mutex identifying the active `cliprs` desktop instance.
pub const WINDOWS_MUTEX_NAME: &str = "Local\\cliprs-single-instance-v1";

/// Per-session Windows named auto-reset event used to forward `--open-latest` triggers to an
/// already-running `cliprs` instance without spawning a duplicate process.
pub const WINDOWS_OPEN_LATEST_EVENT_NAME: &str = "Local\\cliprs-open-latest-v1";

/// Window title used by the main `eframe` / `egui` desktop viewport.
pub const MAIN_WINDOW_TITLE: &str = "cliprs";

/// Outcome of attempting to acquire the single-instance lock.
#[derive(Debug)]
pub enum SingleInstanceResult {
    /// This process is the primary desktop instance and must hold the guard until exit.
    Primary(SingleInstanceGuard),
    /// Another `cliprs` instance is already active (and has been brought to the foreground on
    /// Windows when possible).
    AlreadyRunning,
}

impl SingleInstanceResult {
    /// Returns `true` when this process acquired primary ownership.
    pub fn is_primary(&self) -> bool {
        matches!(self, Self::Primary(_))
    }

    /// Returns `true` when another instance already holds the lock.
    pub fn is_already_running(&self) -> bool {
        matches!(self, Self::AlreadyRunning)
    }
}

/// RAII handle keeping the OS single-instance lock alive for the lifetime of the process.
#[derive(Debug)]
pub struct SingleInstanceGuard {
    #[cfg(target_os = "windows")]
    _inner: windows_impl::WindowsMutexGuard,
    #[cfg(unix)]
    _lock_file: File,
    #[cfg(not(any(target_os = "windows", unix)))]
    _marker: (),
}

/// Acquire the application-wide single-instance guard for the current user session.
pub fn acquire_single_instance() -> Result<SingleInstanceResult> {
    #[cfg(target_os = "windows")]
    {
        windows_impl::acquire_named(WINDOWS_MUTEX_NAME, true)
    }

    #[cfg(unix)]
    {
        let lock_path = default_lock_file_path();
        acquire_at_path(&lock_path)
    }

    #[cfg(not(any(target_os = "windows", unix)))]
    {
        Ok(SingleInstanceResult::Primary(SingleInstanceGuard {
            _marker: (),
        }))
    }
}

/// Acquire the single-instance guard, retrying briefly while an outgoing process finishes
/// a GUI <-> daemon handoff or self-update restart.
pub fn acquire_single_instance_with_wait(
    timeout: std::time::Duration,
) -> Result<SingleInstanceResult> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match acquire_single_instance()? {
            SingleInstanceResult::Primary(guard) => {
                return Ok(SingleInstanceResult::Primary(guard))
            }
            SingleInstanceResult::AlreadyRunning => {
                if std::time::Instant::now() >= deadline {
                    return Ok(SingleInstanceResult::AlreadyRunning);
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }
}

/// Restore and bring the existing `cliprs` desktop window to the foreground (Windows).
///
/// Returns `true` when an existing `"cliprs"` window was found and signaled.
pub fn focus_existing_window() -> bool {
    #[cfg(target_os = "windows")]
    {
        windows_impl::focus_existing_window()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Signal an already-running primary `cliprs` instance (GUI or tray daemon) to open the latest
/// completed clip and focus its window.
pub fn signal_open_latest_to_running_instance() -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        windows_impl::signal_named_event(WINDOWS_OPEN_LATEST_EVENT_NAME)
    }
    #[cfg(unix)]
    {
        let path = default_open_latest_signal_path();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        fs::write(&path, format!("{}\n", std::process::id()))?;
        Ok(())
    }
    #[cfg(not(any(target_os = "windows", unix)))]
    {
        Ok(())
    }
}

/// Non-blockingly check whether another process signaled this instance to open the latest clip.
///
/// Clears the signal atomically when returning `true`.
pub fn poll_open_latest_signal() -> bool {
    #[cfg(target_os = "windows")]
    {
        windows_impl::poll_named_event(WINDOWS_OPEN_LATEST_EVENT_NAME)
    }
    #[cfg(unix)]
    {
        let path = default_open_latest_signal_path();
        if path.exists() {
            return fs::remove_file(&path).is_ok();
        }
        false
    }
    #[cfg(not(any(target_os = "windows", unix)))]
    {
        false
    }
}

/// Default lock file path on Unix / macOS (`<cache_dir>/cliprs/cliprs.lock`).
#[cfg(unix)]
pub fn default_lock_file_path() -> PathBuf {
    if let Some(base_dirs) = directories::BaseDirs::new() {
        return base_dirs.cache_dir().join("cliprs").join("cliprs.lock");
    }
    std::env::temp_dir().join("cliprs").join("cliprs.lock")
}

/// Default cross-process open-latest signal file path on Unix / macOS.
#[cfg(unix)]
pub fn default_open_latest_signal_path() -> PathBuf {
    if let Some(base_dirs) = directories::BaseDirs::new() {
        return base_dirs
            .cache_dir()
            .join("cliprs")
            .join("open_latest.signal");
    }
    std::env::temp_dir()
        .join("cliprs")
        .join("open_latest.signal")
}

/// Acquire an exclusive non-blocking file lock at `lock_path` on Unix / macOS.
///
/// The lock file is intentionally left on disk when [`SingleInstanceGuard`] drops so concurrent
/// launchers always lock the exact same inode without unlink races; the kernel releases the
/// exclusive lock automatically when the file descriptor closes.
#[cfg(unix)]
pub fn acquire_at_path(lock_path: &Path) -> Result<SingleInstanceResult> {
    if let Some(parent) = lock_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_path)?;

    match file.try_lock() {
        Ok(()) => {
            // Record current PID for diagnostics (best-effort; never fail lock acquisition).
            let _ = file.set_len(0);
            let _ = writeln!(file, "{}", std::process::id());
            let _ = file.flush();
            Ok(SingleInstanceResult::Primary(SingleInstanceGuard {
                _lock_file: file,
            }))
        }
        Err(TryLockError::WouldBlock) => Ok(SingleInstanceResult::AlreadyRunning),
        Err(TryLockError::Error(err)) => Err(err.into()),
    }
}

#[cfg(target_os = "windows")]
mod windows_impl {
    use std::ffi::c_void;
    use std::sync::OnceLock;

    use cliprs_common::{ClipError, Result};
    use parking_lot::Mutex;
    use windows::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, WAIT_OBJECT_0,
    };
    use windows::Win32::System::Threading::{
        CreateEventW, CreateMutexW, OpenEventW, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, IsIconic, SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW,
    };
    use windows_core::{w, PCWSTR};

    use super::{SingleInstanceGuard, SingleInstanceResult};

    #[derive(Debug)]
    pub(super) struct WindowsMutexGuard {
        /// Raw Win32 `HANDLE` value stored as `isize` so the guard remains `Send`.
        raw_handle: isize,
    }

    impl Drop for WindowsMutexGuard {
        fn drop(&mut self) {
            if self.raw_handle != 0 {
                // SAFETY: `raw_handle` was returned by `CreateMutexW` with `bInitialOwner = false`
                // and has not been closed yet; closing a kernel mutex handle is thread-safe.
                unsafe {
                    let _ = CloseHandle(HANDLE(self.raw_handle as *mut c_void));
                }
                self.raw_handle = 0;
            }
        }
    }

    pub(super) fn acquire_named(
        mutex_name: &str,
        focus_existing: bool,
    ) -> Result<SingleInstanceResult> {
        let wide_name: Vec<u16> = mutex_name
            .encode_utf16()
            .filter(|&u| u != 0)
            .chain(std::iter::once(0))
            .collect();

        // SAFETY: `wide_name` is a valid NUL-terminated UTF-16 string and outlives the call.
        let handle =
            unsafe { CreateMutexW(None, false, PCWSTR(wide_name.as_ptr())) }.map_err(|err| {
                ClipError::Config(format!("failed to create single-instance mutex: {err}"))
            })?;

        // SAFETY: `GetLastError` inspects the thread-local error code set immediately by
        // `CreateMutexW`; `ERROR_ALREADY_EXISTS` indicates another instance already created it.
        let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;

        if already_exists {
            // SAFETY: Close the duplicate handle opened to the existing mutex.
            unsafe {
                let _ = CloseHandle(handle);
            }
            if focus_existing {
                focus_existing_window();
            }
            return Ok(SingleInstanceResult::AlreadyRunning);
        }

        Ok(SingleInstanceResult::Primary(SingleInstanceGuard {
            _inner: WindowsMutexGuard {
                raw_handle: handle.0 as isize,
            },
        }))
    }

    pub(super) fn focus_existing_window() -> bool {
        // SAFETY: Passing `None` for the class name and a static NUL-terminated window title
        // searches top-level windows for the existing `cliprs` window.
        if let Ok(hwnd) = unsafe { FindWindowW(None, w!("cliprs")) } {
            if !hwnd.is_invalid() {
                // SAFETY: `hwnd` was returned by `FindWindowW` as an existing top-level window.
                // Only call `SW_RESTORE` when minimized (`IsIconic`) so a maximized window is not
                // un-maximized when brought back to the foreground.
                unsafe {
                    if IsIconic(hwnd).as_bool() {
                        let _ = ShowWindow(hwnd, SW_RESTORE);
                    } else {
                        let _ = ShowWindow(hwnd, SW_SHOW);
                    }
                    let _ = SetForegroundWindow(hwnd);
                }
                return true;
            }
        }
        false
    }

    pub(super) fn create_named_event(event_name: &str) -> Result<isize> {
        let wide: Vec<u16> = event_name
            .encode_utf16()
            .filter(|&u| u != 0)
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: Auto-reset event (`bManualReset = false`), initially non-signaled.
        let handle = unsafe { CreateEventW(None, false, false, PCWSTR(wide.as_ptr())) }
            .map_err(|err| ClipError::Config(format!("CreateEventW failed: {err}")))?;
        Ok(handle.0 as isize)
    }

    pub(super) fn signal_named_event(event_name: &str) -> Result<()> {
        let wide: Vec<u16> = event_name
            .encode_utf16()
            .filter(|&u| u != 0)
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: Open an existing per-session event with modify-state rights to signal it.
        let handle = unsafe { OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(wide.as_ptr())) }
            .map_err(|err| ClipError::Config(format!("OpenEventW failed: {err}")))?;
        let res = unsafe { SetEvent(handle) };
        unsafe {
            let _ = CloseHandle(handle);
        }
        res.map_err(|err| ClipError::Config(format!("SetEvent failed: {err}")))
    }

    pub(super) fn poll_event_handle(raw_handle: isize) -> bool {
        if raw_handle == 0 {
            return false;
        }
        // SAFETY: Valid auto-reset event handle polled with zero timeout.
        unsafe { WaitForSingleObject(HANDLE(raw_handle as *mut c_void), 0) == WAIT_OBJECT_0 }
    }

    pub(super) fn poll_named_event(event_name: &str) -> bool {
        static HANDLE_CELL: OnceLock<Mutex<isize>> = OnceLock::new();
        let mutex = HANDLE_CELL.get_or_init(|| Mutex::new(0));
        let mut guard = mutex.lock();
        if *guard == 0 {
            if let Ok(h) = create_named_event(event_name) {
                *guard = h;
            }
        }
        poll_event_handle(*guard)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn second_acquisition_detects_already_running_and_drop_releases_lock() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let lock_path = dir.path().join("cliprs").join("cliprs.lock");

        let first = acquire_at_path(&lock_path).expect("acquire first lock");
        assert!(first.is_primary(), "first acquisition should be Primary");
        assert!(lock_path.exists(), "lock file should be created on disk");

        let second = acquire_at_path(&lock_path).expect("probe second lock");
        assert!(
            second.is_already_running(),
            "second acquisition while primary guard is held must report AlreadyRunning"
        );

        drop(first);

        let third = acquire_at_path(&lock_path).expect("re-acquire after drop");
        assert!(
            third.is_primary(),
            "dropping the first guard must release the lock for subsequent acquisitions"
        );
    }

    #[cfg(unix)]
    #[test]
    fn default_lock_path_ends_with_cliprs_lock() {
        let path = default_lock_file_path();
        assert_eq!(
            path.file_name().and_then(|s| s.to_str()),
            Some("cliprs.lock")
        );
        assert_eq!(
            path.parent()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str()),
            Some("cliprs")
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_named_mutex_detects_already_running_and_drop_releases() {
        let name = format!("Local\\cliprs-test-single-instance-{}", std::process::id());

        let first = windows_impl::acquire_named(&name, false).expect("acquire first mutex");
        assert!(first.is_primary());

        let second = windows_impl::acquire_named(&name, false).expect("probe second mutex");
        assert!(second.is_already_running());

        drop(first);

        let third = windows_impl::acquire_named(&name, false).expect("re-acquire after drop");
        assert!(third.is_primary());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_open_latest_named_event_signals_once() {
        let name = format!("Local\\cliprs-test-open-latest-{}", std::process::id());
        let raw = windows_impl::create_named_event(&name).expect("create event");
        assert!(!windows_impl::poll_event_handle(raw));
        windows_impl::signal_named_event(&name).expect("signal event");
        assert!(windows_impl::poll_event_handle(raw));
        assert!(
            !windows_impl::poll_event_handle(raw),
            "auto-reset event must clear after one poll"
        );
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(windows::Win32::Foundation::HANDLE(
                raw as *mut std::ffi::c_void,
            ));
        }
    }
}
