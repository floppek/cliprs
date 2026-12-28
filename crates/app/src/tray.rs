//! System tray icon, context menu, and dynamic status tooltip for the `cliprs` background daemon.
//!
//! Embeds a procedurally generated antialiased RGBA icon so no external PNG asset files are
//! required at runtime.

#[cfg(not(target_os = "linux"))]
use std::sync::Arc;

use cliprs_common::{ClipError, Result};
use crossbeam_channel::Receiver;
#[cfg(not(target_os = "linux"))]
use crossbeam_channel::{bounded, Sender};
#[cfg(not(target_os = "linux"))]
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
#[cfg(not(target_os = "linux"))]
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

#[cfg(any(test, not(target_os = "linux")))]
const MENU_ID_SAVE_CLIP: &str = "cliprs.save_clip";
#[cfg(any(test, not(target_os = "linux")))]
const MENU_ID_TOGGLE_RECORDING: &str = "cliprs.toggle_recording";
#[cfg(any(test, not(target_os = "linux")))]
const MENU_ID_OPEN_APP: &str = "cliprs.open_app";
#[cfg(any(test, not(target_os = "linux")))]
const MENU_ID_OPEN_LATEST_CLIP: &str = "cliprs.open_latest_clip";
#[cfg(any(test, not(target_os = "linux")))]
const MENU_ID_OPEN_CLIPS_FOLDER: &str = "cliprs.open_clips_folder";
#[cfg(any(test, not(target_os = "linux")))]
const MENU_ID_QUIT: &str = "cliprs.quit";
#[cfg(not(target_os = "linux"))]
const TRAY_ICON_SIZE: u32 = 32;

/// Actions emitted asynchronously by the native system tray menu or icon interactions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    SaveClip,
    ToggleRecording,
    OpenApp,
    OpenLatestClip,
    OpenClipsFolder,
    Quit,
}

/// Live status snapshot rendered into the tray icon badge, tooltip, and menu labels.
#[derive(Debug, Clone, PartialEq)]
pub struct TrayStatus {
    pub is_recording: bool,
    pub waiting_for_game: bool,
    pub buffered_secs: f64,
    pub buffer_mb: f64,
    pub active_game: Option<String>,
    pub save_hotkey: String,
}

impl Default for TrayStatus {
    fn default() -> Self {
        Self {
            is_recording: true,
            waiting_for_game: false,
            buffered_secs: 0.0,
            buffer_mb: 0.0,
            active_game: None,
            save_hotkey: crate::hotkey::DEFAULT_SAVE_CLIP_HOTKEY.to_string(),
        }
    }
}

impl TrayStatus {
    /// Format a concise, informative hover tooltip reflecting live buffer & capture state.
    pub fn format_tooltip(&self) -> String {
        if self.waiting_for_game {
            return "cliprs — Waiting for a game".into();
        }
        if !self.is_recording {
            return format!("cliprs — Paused (Save: {})", self.save_hotkey);
        }

        match self.active_game.as_deref() {
            Some(game) if !game.is_empty() => format!(
                "cliprs — Recording {} ({:.1}s / {:.1} MB) • Save: {}",
                game, self.buffered_secs, self.buffer_mb, self.save_hotkey
            ),
            _ => format!(
                "cliprs — Buffering ({:.1}s / {:.1} MB) • Save: {}",
                self.buffered_secs, self.buffer_mb, self.save_hotkey
            ),
        }
    }
}

// The egui Linux event loop does not run GTK. Keep window close behavior explicit.
#[cfg(target_os = "linux")]
pub struct TrayDaemon(Receiver<TrayCommand>);
#[cfg(target_os = "linux")]
impl TrayDaemon {
    pub fn new(_: &TrayStatus) -> Result<Self> {
        Err(ClipError::Config("Tray unavailable on Linux".into()))
    }
    pub fn receiver(&self) -> &Receiver<TrayCommand> {
        &self.0
    }
    pub fn try_recv(&self) -> Option<TrayCommand> {
        None
    }
    pub fn update_status(&mut self, _: &TrayStatus) {}
}

/// Native OS system tray handle owning the icon, menu items, and non-blocking event channel.
#[cfg(not(target_os = "linux"))]
pub struct TrayDaemon {
    tray_icon: TrayIcon,
    save_item: MenuItem,
    toggle_item: MenuItem,
    rx: Receiver<TrayCommand>,
    last_recording_state: bool,
    last_hotkey_label: String,
    last_tooltip: String,
}

#[cfg(not(target_os = "linux"))]
impl TrayDaemon {
    /// Create and display the native system tray icon with context menu and non-blocking
    /// command channel.
    ///
    /// Note: On Windows, the owning thread should periodically invoke [`pump_os_events`] so
    /// tray menu and click callbacks are dispatched promptly.
    pub fn new(initial: &TrayStatus) -> Result<Self> {
        let save_label = format!("Save Clip ({})", initial.save_hotkey);
        let toggle_label = toggle_menu_label(initial.is_recording || initial.waiting_for_game);

        let save_item = MenuItem::with_id(MENU_ID_SAVE_CLIP, &save_label, true, None);
        let toggle_item = MenuItem::with_id(MENU_ID_TOGGLE_RECORDING, toggle_label, true, None);
        let open_app_item = MenuItem::with_id(MENU_ID_OPEN_APP, "Open Cliprs", true, None);
        let open_latest_item =
            MenuItem::with_id(MENU_ID_OPEN_LATEST_CLIP, "Open latest clip", true, None);
        let open_folder_item =
            MenuItem::with_id(MENU_ID_OPEN_CLIPS_FOLDER, "Open Clips Folder", true, None);
        let quit_item = MenuItem::with_id(MENU_ID_QUIT, "Quit", true, None);

        let menu = Menu::new();
        menu.append(&save_item)
            .and_then(|_| menu.append(&toggle_item))
            .and_then(|_| menu.append(&PredefinedMenuItem::separator()))
            .and_then(|_| menu.append(&open_app_item))
            .and_then(|_| menu.append(&open_latest_item))
            .and_then(|_| menu.append(&open_folder_item))
            .and_then(|_| menu.append(&PredefinedMenuItem::separator()))
            .and_then(|_| menu.append(&quit_item))
            .map_err(|err| ClipError::Config(format!("failed to build tray menu: {err}")))?;

        let (tx, rx) = bounded::<TrayCommand>(32);
        install_event_handlers(tx);

        let icon = build_tray_icon(initial.is_recording)?;
        let tooltip = initial.format_tooltip();

        let tray_icon = TrayIconBuilder::new()
            .with_id("cliprs-tray")
            .with_menu(Box::new(menu))
            .with_tooltip(&tooltip)
            .with_icon(icon)
            .build()
            .map_err(|err| ClipError::Config(format!("failed to create tray icon: {err}")))?;

        Ok(Self {
            tray_icon,
            save_item,
            toggle_item,
            rx,
            last_recording_state: initial.is_recording,
            last_hotkey_label: initial.save_hotkey.clone(),
            last_tooltip: tooltip,
        })
    }

    /// Borrow the non-blocking [`Receiver`] for tray commands.
    pub fn receiver(&self) -> &Receiver<TrayCommand> {
        &self.rx
    }

    /// Poll the next pending [`TrayCommand`] without blocking.
    pub fn try_recv(&self) -> Option<TrayCommand> {
        self.rx.try_recv().ok()
    }

    /// Update dynamic tray tooltip, recording status icon badge, and menu labels.
    pub fn update_status(&mut self, status: &TrayStatus) {
        let tooltip = status.format_tooltip();
        if tooltip != self.last_tooltip {
            self.toggle_item.set_text(toggle_menu_label(
                status.is_recording || status.waiting_for_game,
            ));
            if let Err(err) = self.tray_icon.set_tooltip(Some(&tooltip)) {
                tracing::debug!(error = %err, "failed to update tray tooltip");
            } else {
                self.last_tooltip = tooltip;
            }
        }

        if status.is_recording != self.last_recording_state {
            if let Ok(icon) = build_tray_icon(status.is_recording) {
                if let Err(err) = self.tray_icon.set_icon(Some(icon)) {
                    tracing::debug!(error = %err, "failed to update tray icon");
                }
            }
            self.last_recording_state = status.is_recording;
        }

        if status.save_hotkey != self.last_hotkey_label {
            self.save_item
                .set_text(format!("Save Clip ({})", status.save_hotkey));
            self.last_hotkey_label = status.save_hotkey.clone();
        }
    }
}

#[cfg(not(target_os = "linux"))]
impl Drop for TrayDaemon {
    fn drop(&mut self) {
        MenuEvent::set_event_handler(None);
        TrayIconEvent::set_event_handler::<fn(TrayIconEvent)>(None);
    }
}

#[cfg(not(target_os = "linux"))]
fn toggle_menu_label(is_recording: bool) -> &'static str {
    if is_recording {
        "Pause Recording"
    } else {
        "Resume Recording"
    }
}

#[cfg(any(test, not(target_os = "linux")))]
fn menu_id_to_command(id: &str) -> Option<TrayCommand> {
    match id {
        MENU_ID_SAVE_CLIP => Some(TrayCommand::SaveClip),
        MENU_ID_TOGGLE_RECORDING => Some(TrayCommand::ToggleRecording),
        MENU_ID_OPEN_APP => Some(TrayCommand::OpenApp),
        MENU_ID_OPEN_LATEST_CLIP => Some(TrayCommand::OpenLatestClip),
        MENU_ID_OPEN_CLIPS_FOLDER => Some(TrayCommand::OpenClipsFolder),
        MENU_ID_QUIT => Some(TrayCommand::Quit),
        _ => None,
    }
}

#[cfg(not(target_os = "linux"))]
fn install_event_handlers(tx: Sender<TrayCommand>) {
    let menu_tx = tx.clone();
    MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
        if let Some(cmd) = menu_id_to_command(event.id().as_ref()) {
            let _ = menu_tx.try_send(cmd);
        }
    })));

    TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| match event {
        TrayIconEvent::DoubleClick {
            button: MouseButton::Left,
            ..
        } => {
            let _ = tx.try_send(TrayCommand::OpenApp);
        }
        TrayIconEvent::Click {
            button: MouseButton::Middle,
            button_state: MouseButtonState::Up,
            ..
        } => {
            let _ = tx.try_send(TrayCommand::SaveClip);
        }
        _ => {}
    }));
}

#[cfg(not(target_os = "linux"))]
fn build_tray_icon(recording: bool) -> Result<Icon> {
    let (rgba, width, height) = generate_tray_icon_rgba(TRAY_ICON_SIZE, recording);
    Icon::from_rgba(rgba, width, height)
        .map_err(|err| ClipError::Config(format!("failed to construct tray RGBA icon: {err}")))
}

/// Render the app mark, replacing the play triangle with pause bars when idle.
pub fn generate_tray_icon_rgba(size: u32, recording: bool) -> (Vec<u8>, u32, u32) {
    let size = size.max(16);
    let mut rgba = Vec::with_capacity((size * size * 4) as usize);
    let samples = if size <= 64 { 8 } else { 4 };
    let scale = 100.0 / (size * samples) as f32;
    let background = if recording {
        [124, 228, 191]
    } else {
        [182, 189, 188]
    };
    for y in 0..size {
        for x in 0..size {
            let mut tile = 0;
            let mut ink = 0;
            for j in 0..samples {
                for i in 0..samples {
                    let u = ((x * samples + i) as f32 + 0.5) * scale - 50.0;
                    let v = (((y * samples + j) as f32 + 0.5) * scale - 50.0).abs();
                    let dx = (u.abs() - 23.0).max(0.0);
                    let dy = (v - 23.0).max(0.0);
                    if dx * dx + dy * dy > 19.0 * 19.0 {
                        continue;
                    }
                    tile += 1;
                    let radius_sq = (u + 1.5).powi(2) + v * v;
                    let arc =
                        (16.0 * 16.0..=27.0 * 27.0).contains(&radius_sq) && v > (u + 1.5) * 0.9;
                    let symbol = if recording {
                        u >= -5.5 && v < (15.5 - u) * 0.56
                    } else {
                        (2.0..=8.0).contains(&(u - 1.0).abs()) && v <= 10.0
                    };
                    if arc || symbol {
                        ink += 1;
                    }
                }
            }
            for (base, mark) in background.into_iter().zip([15, 29, 26]) {
                rgba.push(((base * (tile - ink) + mark * ink) / tile.max(1)) as u8);
            }
            rgba.push((255 * tile / (samples * samples)) as u8);
        }
    }
    (rgba, size, size)
}

/// Drain pending OS event messages on the current thread so tray menu and global hotkey
/// callbacks execute promptly when running headlessly (required on Windows Win32).
pub fn pump_os_events() {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
        };

        let mut msg = MSG::default();
        // SAFETY: Standard Win32 non-blocking message loop drain for the calling thread's
        // hidden tray-icon / global-hotkey message windows.
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                let _ = DispatchMessageW(&msg);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_valid_differentiated_rgba_tray_icons() {
        let (rec, w1, h1) = generate_tray_icon_rgba(32, true);
        let (idle, w2, h2) = generate_tray_icon_rgba(32, false);

        assert_eq!((w1, h1), (32, 32));
        assert_eq!((w2, h2), (32, 32));
        assert_eq!(rec.len(), 32 * 32 * 4);
        assert_eq!(idle.len(), 32 * 32 * 4);
        assert_ne!(rec, idle, "recording and paused icons should differ");

        let center = ((16 * 32 + 16) * 4) as usize;
        assert_eq!(rec[center + 3], 255);
        assert!(rec[center] < 40);
        assert!(idle[center] > 140);

        // Corner pixel should be transparent outside the rounded square.
        assert_eq!(rec[3], 0);
    }

    #[test]
    fn tooltip_reflects_recording_and_paused_states() {
        let active = TrayStatus {
            is_recording: true,
            waiting_for_game: false,
            buffered_secs: 29.5,
            buffer_mb: 31.2,
            active_game: Some("Valorant".to_string()),
            save_hotkey: "F8".to_string(),
        };
        let tip = active.format_tooltip();
        assert!(tip.contains("Valorant"));
        assert!(tip.contains("29.5s"));
        assert!(tip.contains("31.2 MB"));
        assert!(tip.contains("F8"));

        let paused = TrayStatus {
            is_recording: false,
            waiting_for_game: false,
            ..active
        };
        assert!(paused.format_tooltip().contains("Paused"));
    }

    #[test]
    fn menu_ids_map_to_expected_commands() {
        assert_eq!(
            menu_id_to_command(MENU_ID_SAVE_CLIP),
            Some(TrayCommand::SaveClip)
        );
        assert_eq!(
            menu_id_to_command(MENU_ID_TOGGLE_RECORDING),
            Some(TrayCommand::ToggleRecording)
        );
        assert_eq!(
            menu_id_to_command(MENU_ID_OPEN_APP),
            Some(TrayCommand::OpenApp)
        );
        assert_eq!(
            menu_id_to_command(MENU_ID_OPEN_LATEST_CLIP),
            Some(TrayCommand::OpenLatestClip)
        );
        assert_eq!(
            menu_id_to_command(MENU_ID_OPEN_CLIPS_FOLDER),
            Some(TrayCommand::OpenClipsFolder)
        );
        assert_eq!(menu_id_to_command(MENU_ID_QUIT), Some(TrayCommand::Quit));
        assert_eq!(menu_id_to_command("unknown"), None);
    }
}
