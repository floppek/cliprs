//! Cross-platform audio endpoint and process discovery types and entry points.
//!
//! On Windows, delegates to native WASAPI (`IMMDeviceEnumerator`) and Win32 Toolhelp32
//! (`CreateToolhelp32Snapshot`) implementations in [`crate::windows::devices`].
//! On macOS, enumerates real CoreAudio render and capture endpoints via `cpal` in
//! [`crate::macos::enumerate_audio_devices`].
//! On other Unix platforms, exposes deterministic fallback endpoints so UI settings and CLI
//! diagnostics operate cleanly.

use cliprs_common::{AudioTrackKind, Result};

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

    #[cfg(target_os = "linux")]
    {
        crate::linux::enumerate_audio_devices()
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        Ok(default_fallback_device_list())
    }
}

/// Default fallback device list used when native enumeration is unavailable (e.g. `pactl`
/// missing on Linux).
#[cfg(any(
    target_os = "linux",
    not(any(target_os = "windows", target_os = "macos"))
))]
pub(crate) fn default_fallback_device_list() -> AudioDeviceList {
    AudioDeviceList {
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
    }
}

/// Resolve a configured `device_id` to a PulseAudio / PipeWire `parec --device` argument.
pub fn resolve_pulse_device(kind: AudioTrackKind, device_id: Option<&str>) -> String {
    let trimmed = device_id.map(str::trim).unwrap_or("");
    match kind {
        AudioTrackKind::GameSystem => {
            if trimmed.is_empty() || trimmed == "default-render" {
                "@DEFAULT_MONITOR@".to_string()
            } else if trimmed.starts_with('@') || trimmed.ends_with(".monitor") {
                trimmed.to_string()
            } else {
                format!("{trimmed}.monitor")
            }
        }
        AudioTrackKind::Microphone => {
            if trimmed.is_empty() || trimmed == "default-capture" {
                "@DEFAULT_SOURCE@".to_string()
            } else {
                trimmed.to_string()
            }
        }
        AudioTrackKind::VoiceChat => "@DEFAULT_MONITOR@".to_string(),
    }
}

/// Parse `pactl list short sinks` and `pactl list short sources` output into an
/// [`AudioDeviceList`]. `.monitor` sources are excluded from `capture_devices`.
pub fn parse_pactl_devices(
    sinks_output: &str,
    sources_output: &str,
    default_sink: Option<&str>,
    default_source: Option<&str>,
) -> AudioDeviceList {
    let default_sink = default_sink.map(str::trim).filter(|s| !s.is_empty());
    let default_source = default_source.map(str::trim).filter(|s| !s.is_empty());

    let mut render_devices = Vec::new();
    for line in sinks_output.lines() {
        let mut fields = line.split('\t');
        let _idx = fields.next();
        let Some(name) = fields.next().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let is_default = default_sink.is_some_and(|d| d == name);
        render_devices.push(AudioDeviceInfo {
            id: name.to_string(),
            name: name.to_string(),
            flow: AudioDeviceFlow::Render,
            is_default,
        });
    }

    let mut capture_devices = Vec::new();
    for line in sources_output.lines() {
        let mut fields = line.split('\t');
        let _idx = fields.next();
        let Some(name) = fields.next().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        if name.ends_with(".monitor") {
            continue;
        }
        let is_default = default_source.is_some_and(|d| d == name);
        capture_devices.push(AudioDeviceInfo {
            id: name.to_string(),
            name: name.to_string(),
            flow: AudioDeviceFlow::Capture,
            is_default,
        });
    }

    AudioDeviceList {
        render_devices,
        capture_devices,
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
