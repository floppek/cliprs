//! Windows WASAPI audio device enumeration (`IMMDeviceEnumerator`) and Win32 process
//! lookup (`CreateToolhelp32Snapshot`) for process-isolated loopback capture.

use std::collections::HashSet;
use std::mem::size_of;

use cliprs_common::{ClipError, Result};
use tracing::debug;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, EDataFlow, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL, STGM_READ};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};

use crate::devices::{AudioDeviceFlow, AudioDeviceInfo, AudioDeviceList};

use super::{take_cotaskmem_pwstr, ComGuard, OwnedHandle};

/// Enumerate all active Windows WASAPI render (output/loopback) and capture (microphone)
/// audio endpoints with their endpoint IDs and `PKEY_Device_FriendlyName`.
pub fn enumerate_audio_devices() -> Result<AudioDeviceList> {
    let _com = ComGuard::new()?;

    // SAFETY: COM is initialized on this thread; instantiating the system `MMDeviceEnumerator`.
    let enumerator: IMMDeviceEnumerator = unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
    }
    .map_err(|e| ClipError::Audio(format!("CoCreateInstance(MMDeviceEnumerator) failed: {e}")))?;

    let render_devices =
        enumerate_endpoints_for_flow(&enumerator, eRender, AudioDeviceFlow::Render)?;
    let capture_devices =
        enumerate_endpoints_for_flow(&enumerator, eCapture, AudioDeviceFlow::Capture)?;

    debug!(
        render_count = render_devices.len(),
        capture_count = capture_devices.len(),
        "enumerated active WASAPI audio endpoints"
    );

    Ok(AudioDeviceList {
        render_devices,
        capture_devices,
    })
}

fn enumerate_endpoints_for_flow(
    enumerator: &IMMDeviceEnumerator,
    data_flow: EDataFlow,
    flow: AudioDeviceFlow,
) -> Result<Vec<AudioDeviceInfo>> {
    // Default endpoint lookup may fail on headless machines with no audio device; tolerate cleanly.
    let default_id = unsafe { enumerator.GetDefaultAudioEndpoint(data_flow, eConsole) }
        .ok()
        .and_then(|dev| read_device_id(&dev).ok());

    // SAFETY: `enumerator` is a valid `IMMDeviceEnumerator`.
    let collection = unsafe { enumerator.EnumAudioEndpoints(data_flow, DEVICE_STATE_ACTIVE) }
        .map_err(|e| ClipError::Audio(format!("EnumAudioEndpoints({flow:?}) failed: {e}")))?;

    let count = unsafe { collection.GetCount() }
        .map_err(|e| ClipError::Audio(format!("IMMDeviceCollection::GetCount failed: {e}")))?;

    let mut devices = Vec::with_capacity(count as usize);
    for idx in 0..count {
        let Ok(device) = (unsafe { collection.Item(idx) }) else {
            continue;
        };
        let Ok(id) = read_device_id(&device) else {
            continue;
        };
        let name = read_device_friendly_name(&device).unwrap_or_else(|| id.clone());
        let is_default = default_id.as_deref() == Some(id.as_str());

        devices.push(AudioDeviceInfo {
            id,
            name,
            flow,
            is_default,
        });
    }

    // Sort default endpoint first, then alphabetically by friendly name.
    devices.sort_by(|a, b| {
        b.is_default.cmp(&a.is_default).then_with(|| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
        })
    });

    Ok(devices)
}

pub(crate) fn read_device_id(device: &IMMDevice) -> Result<String> {
    // SAFETY: `IMMDevice::GetId` returns a COM task-allocated `PWSTR` freed via `take_cotaskmem_pwstr`.
    let pwstr = unsafe { device.GetId() }
        .map_err(|e| ClipError::Audio(format!("IMMDevice::GetId failed: {e}")))?;
    Ok(take_cotaskmem_pwstr(pwstr))
}

pub(crate) fn read_device_friendly_name(device: &IMMDevice) -> Option<String> {
    // SAFETY: Opening read-only property store and reading `PKEY_Device_FriendlyName`.
    // `windows::Win32::System::Com::StructuredStorage::PROPVARIANT` implements `Drop` calling
    // `PropVariantClear`, so `prop` cleans itself up automatically on drop.
    let store = unsafe { device.OpenPropertyStore(STGM_READ) }.ok()?;
    let prop = unsafe { store.GetValue(&PKEY_Device_FriendlyName) }.ok()?;
    let pwstr = unsafe { PropVariantToStringAlloc(&prop) }.ok()?;
    let name = take_cotaskmem_pwstr(pwstr);
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

/// Find the running process ID matching `exe_name` (case-insensitive executable basename,
/// e.g. `"Discord.exe"`) using `CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)`.
///
/// When multiple processes share the same executable name (such as Electron/Chromium apps
/// like Discord), returns the root-most process whose parent is NOT another matching
/// process so `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE` captures the entire
/// process tree's audio.
pub fn find_process_id_by_name(exe_name: &str) -> Option<u32> {
    let needle = exe_name.trim();
    if needle.is_empty() {
        return None;
    }

    // SAFETY: Capturing a read-only snapshot of running Win32 processes; wrapped in RAII `OwnedHandle`.
    let raw_snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.ok()?;
    let snapshot = OwnedHandle::new(raw_snapshot).ok()?;

    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..PROCESSENTRY32W::default()
    };

    // SAFETY: `snapshot` is valid and `entry.dwSize` is initialized to `size_of::<PROCESSENTRY32W>()`.
    if unsafe { Process32FirstW(snapshot.raw(), &mut entry) }.is_err() {
        return None;
    }

    let mut matches: Vec<(u32, u32)> = Vec::new();
    loop {
        let exe_len = entry
            .szExeFile
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(entry.szExeFile.len());
        let candidate = String::from_utf16_lossy(&entry.szExeFile[..exe_len]);

        if exe_name_matches(&candidate, needle) && entry.th32ProcessID != 0 {
            matches.push((entry.th32ProcessID, entry.th32ParentProcessID));
        }

        // SAFETY: Advancing process snapshot iteration with valid `snapshot` and `entry`.
        if unsafe { Process32NextW(snapshot.raw(), &mut entry) }.is_err() {
            break;
        }
    }

    if matches.is_empty() {
        return None;
    }

    let pid_set: HashSet<u32> = matches.iter().map(|&(pid, _)| pid).collect();
    // Prefer the root process in the matching executable tree so process-tree loopback
    // includes every child audio renderer process.
    matches
        .iter()
        .find(|&&(_, parent_pid)| !pid_set.contains(&parent_pid))
        .map(|&(pid, _)| pid)
        .or_else(|| matches.first().map(|&(pid, _)| pid))
}

fn exe_name_matches(candidate: &str, needle: &str) -> bool {
    if candidate.eq_ignore_ascii_case(needle) {
        return true;
    }
    if !needle.contains('.') {
        let candidate_stem = candidate
            .strip_suffix(".exe")
            .or_else(|| candidate.strip_suffix(".EXE"))
            .unwrap_or(candidate);
        return candidate_stem.eq_ignore_ascii_case(needle);
    }
    false
}
