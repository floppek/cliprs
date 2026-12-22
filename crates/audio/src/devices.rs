//! Cross-platform audio endpoint and process discovery types and entry points.
//!
//! On Windows, delegates to native WASAPI (`IMMDeviceEnumerator`) and Win32 Toolhelp32
//! (`CreateToolhelp32Snapshot`) implementations in [`crate::windows::devices`].
//! On macOS, enumerates real CoreAudio render and capture endpoints via `cpal` in
//! [`crate::macos::enumerate_audio_devices`].
//! On other Unix platforms, exposes deterministic fallback endpoints so UI settings and CLI
//! diagnostics operate cleanly.

use cliprs_common::Result;

/// Direction of an OS audio endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioDeviceFlow {
    /// Playback / render device (used for system loopback capture).
    Render,
    /// Recording / capture device (used for microphone capture).
    Capture,
}

/// Metadata describing an active OS audio endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDeviceInfo {
    /// Stable OS endpoint identifier (e.g. WASAPI endpoint ID string).
    pub id: String,
    /// Human-readable friendly name (e.g. `"Speakers (Realtek High Definition Audio)"`).
    pub name: String,
    /// Endpoint direction (`Render` vs `Capture`).
    pub flow: AudioDeviceFlow,
    /// `true` if this endpoint is the current system default for its flow direction.
    pub is_default: bool,
}

/// Collection of active audio playback (render) and microphone (capture) endpoints.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioDeviceList {
    pub render_devices: Vec<AudioDeviceInfo>,
    pub capture_devices: Vec<AudioDeviceInfo>,
}

impl AudioDeviceList {
    /// Return the default render endpoint, if present.
    pub fn default_render(&self) -> Option<&AudioDeviceInfo> {
        self.render_devices
            .iter()
            .find(|d| d.is_default)
            .or_else(|| self.render_devices.first())
    }

    /// Return the default capture (microphone) endpoint, if present.
    pub fn default_capture(&self) -> Option<&AudioDeviceInfo> {
        self.capture_devices
            .iter()
            .find(|d| d.is_default)
            .or_else(|| self.capture_devices.first())
    }
}

/// Enumerate active audio render (loopback) and capture (microphone) endpoints on the host OS.
pub fn enumerate_audio_devices() -> Result<AudioDeviceList> {
    #[cfg(target_os = "windows")]
    {
        crate::windows::devices::enumerate_audio_devices()
    }

    #[cfg(target_os = "macos")]
    {
        crate::macos::enumerate_audio_devices()
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        Ok(AudioDeviceList {
            render_devices: vec![AudioDeviceInfo {
                id: "default-render".to_string(),
                name: "Default System Output".to_string(),
                flow: AudioDeviceFlow::Render,
                is_default: true,
            }],
            capture_devices: vec![AudioDeviceInfo {
                id: "default-capture".to_string(),
                name: "Default Microphone".to_string(),
                flow: AudioDeviceFlow::Capture,
                is_default: true,
            }],
        })
    }
}

/// Find the running process ID matching `exe_name` (case-insensitive executable basename,
/// e.g. `"Discord.exe"`).
///
/// On Windows, enumerates active processes via `CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)`
/// and prefers the root-most matching process so `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE`
/// captures all child audio worker processes (e.g. Electron/Chromium apps like Discord).
/// On non-Windows platforms, returns `None`.
pub fn find_process_id_by_name(exe_name: &str) -> Option<u32> {
    #[cfg(target_os = "windows")]
    {
        crate::windows::devices::find_process_id_by_name(exe_name)
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = exe_name;
        None
    }
}

/// Search `exe_names` in priority order and return the first running `(exe_name, pid)`.
pub fn find_first_matching_process_id(exe_names: &[String]) -> Option<(String, u32)> {
    for name in exe_names {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(pid) = find_process_id_by_name(trimmed) {
            return Some((trimmed.to_string(), pid));
        }
    }
    None
}
