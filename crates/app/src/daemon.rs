//! Headless background daemon coordinating the live recording pipeline, system tray icon,
//! global hotkeys, game auto-detection, save chime, clipboard copy, and config persistence.

use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use cliprs_common::{AppConfig, AudioTrackKind, CaptureTarget, Result};

use crate::autodetect::{
    GameAutoDetector, DEFAULT_AUTODETECT_INTERVAL, DEFAULT_STOP_HYSTERESIS_POLLS,
};
use crate::chime::play_save_chime;
use crate::hotkey::{HotkeyAction, HotkeyManager, DEFAULT_SAVE_CLIP_HOTKEY};
use crate::nestrip::{credentials_path_for_config, NestripClient, NestripCredentials};
use crate::overlay::{show_desktop_overlay, OverlayNotification};
use crate::pipeline::{PendingSave, RecordingPipeline};
use crate::platform::{copy_file_to_clipboard, copy_text_to_clipboard, open_folder_selecting};
use crate::single_instance::poll_open_latest_signal;
use crate::tray::{pump_os_events, TrayCommand, TrayDaemon, TrayStatus};

/// Configuration flags controlling how [`run_daemon`] executes.
#[derive(Debug, Clone, Default)]
pub struct DaemonOptions {
    /// Disable creating the OS system tray icon (useful for headless CI or testing).
    pub no_tray: bool,
    /// Disable registering OS global hotkeys.
    pub no_hotkeys: bool,
    /// Optional automatic exit timeout in seconds (useful for automated smoke tests).
    pub max_seconds: Option<u64>,
    /// Start minimized to tray without opening a GUI window.
    pub minimized: bool,
}

/// Run the headless `cliprs` replay daemon until `Quit` is selected or `max_seconds` elapses.
pub fn run_daemon(
    mut config: AppConfig,
    config_path: PathBuf,
    options: DaemonOptions,
) -> Result<()> {
    if config.uses_portal() {
        return Err(cliprs_common::ClipError::PlatformUnsupported(
            "Launch the Cliprs window to select a Wayland source.".into(),
        ));
    }
    // Persist initial default configuration on first run so users can inspect/edit config.toml.
    if !config_path.exists() {
        if let Err(err) = config.save(&config_path) {
            tracing::warn!(
                path = %config_path.display(),
                error = %err,
                "could not persist initial default config.toml"
            );
        }
    }

    let mut pipeline = RecordingPipeline::new(config.clone())?;
    pipeline.start()?;

    let mut autodetector = if config.needs_game_detector() {
        match GameAutoDetector::start(
            config.capture.game_process_allowlist.clone(),
            DEFAULT_AUTODETECT_INTERVAL,
            DEFAULT_STOP_HYSTERESIS_POLLS,
        ) {
            Ok(det) => Some(det),
            Err(err) => {
                tracing::warn!(error = %err, "game auto-detector failed to start; continuing without watcher");
                None
            }
        }
    } else {
        None
    };

    let mut hotkeys = if options.no_hotkeys {
        None
    } else {
        match HotkeyManager::new() {
            Ok(mut mgr) => {
                if let Err(err) = mgr.apply_config(&config.hotkeys) {
                    tracing::warn!(
                        error = %err,
                        "failed to register configured global hotkeys; continuing without hotkeys"
                    );
                    None
                } else {
                    Some(mgr)
                }
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "global hotkey subsystem unavailable; continuing without hotkeys"
                );
                None
            }
        }
    };

    if !options.no_hotkeys && config.overlay.enabled {
        let missing = hotkeys
            .as_ref()
            .map(HotkeyManager::shared_map)
            .unwrap_or_default()
            .unavailable(&config.hotkeys);
        if !missing.is_empty() {
            show_desktop_overlay(
                OverlayNotification::error(format!(
                    "{} unavailable. Rebind in Settings → Hotkeys.",
                    missing.join(", ")
                )),
                &config.overlay,
            );
        }
    }
    let save_hotkey_display = hotkeys
        .as_ref()
        .and_then(|h| h.binding_for(HotkeyAction::SaveClip))
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            if config.hotkeys.save_clip.trim().is_empty() {
                DEFAULT_SAVE_CLIP_HOTKEY.to_string()
            } else {
                config.hotkeys.save_clip.clone()
            }
        });

    let mut tray = if options.no_tray {
        None
    } else {
        let initial_status = TrayStatus {
            is_recording: pipeline.is_running(),
            waiting_for_game: pipeline.waiting_for_game(),
            buffered_secs: 0.0,
            buffer_mb: 0.0,
            active_game: None,
            save_hotkey: save_hotkey_display.clone(),
        };
        match TrayDaemon::new(&initial_status) {
            Ok(daemon) => Some(daemon),
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "system tray unavailable in this environment; continuing headlessly"
                );
                None
            }
        }
    };

    tracing::info!(
        minimized = options.minimized,
        tray_active = tray.is_some(),
        hotkeys_active = hotkeys.is_some(),
        save_hotkey = %save_hotkey_display,
        output_dir = %config.output_dir.display(),
        "cliprs daemon running"
    );

    let started = Instant::now();
    let mut last_tray_refresh = Instant::now();
    let mut in_flight_saves: Vec<PendingSave> = Vec::new();
    let mut should_quit = false;
    let mut user_paused = false;
    let mut last_recovery_attempt: Option<Instant> = None;
    let recovery_backoff = Duration::from_secs(2);

    while !should_quit {
        pump_os_events();

        // 1. Handle completed async MP4 saves without blocking live capture.
        in_flight_saves.retain(|save| match save.rx.try_recv() {
            Ok(Ok(report)) => {
                handle_completed_save(&report, &save.info, &config, &config_path);
                false
            }
            Ok(Err(err)) => {
                tracing::error!(error = %err, "async clip save failed");
                if config.overlay.enabled {
                    show_desktop_overlay(
                        OverlayNotification::error(err.to_string()),
                        &config.overlay,
                    );
                }
                false
            }
            Err(crossbeam_channel::TryRecvError::Empty) => true,
            Err(crossbeam_channel::TryRecvError::Disconnected) => false,
        });

        // 2. Process game auto-detection events.
        if let Some(ref det) = autodetector {
            while let Some(event) = det.try_recv() {
                if let Err(err) = pipeline.update_game(event, user_paused) {
                    tracing::warn!(error = %err, "game transition failed");
                }
                if pipeline.is_running() {
                    last_recovery_attempt = None;
                }
            }
        }

        // 2b. Recover cleanly if capture exited unexpectedly (e.g., locked game window closed)
        // while the user did not pause recording.
        if !config.uses_portal()
            && !user_paused
            && !pipeline.is_running()
            && !pipeline.waiting_for_game()
        {
            let can_retry = last_recovery_attempt
                .map(|t| t.elapsed() >= recovery_backoff)
                .unwrap_or(true);
            if can_retry {
                last_recovery_attempt = Some(Instant::now());
                let stats = pipeline.stats();
                tracing::warn!(
                    last_error = ?stats.last_error,
                    "capture pipeline stopped unexpectedly; recovering back to configured target"
                );
                let _ = pipeline.stop();
                if matches!(
                    pipeline.config().capture.target,
                    CaptureTarget::WindowHwnd(_)
                ) {
                    pipeline.set_active_game_tag(None);
                    pipeline.set_target_game_pid(None);
                    pipeline.set_capture_target(config.capture.target.clone());
                }
                match pipeline.start() {
                    Ok(()) => {
                        tracing::info!("capture pipeline recovered cleanly");
                        last_recovery_attempt = None;
                    }
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            retry_in_secs = recovery_backoff.as_secs(),
                            "pipeline recovery attempt failed; will retry"
                        );
                    }
                }
            }
        }

        // 3. Process system tray commands.
        if let Some(ref tray_daemon) = tray {
            while let Some(cmd) = tray_daemon.try_recv() {
                match cmd {
                    TrayCommand::SaveClip => {
                        trigger_save_clip(&pipeline, &mut in_flight_saves, &config, None);
                    }
                    TrayCommand::ToggleRecording => {
                        toggle_recording(&mut pipeline, &mut user_paused, &config);
                        if !user_paused {
                            last_recovery_attempt = None;
                        }
                    }
                    TrayCommand::OpenApp => {
                        tracing::info!("Open Cliprs requested from tray; handing off to GUI");
                        if spawn_gui_handoff(&config_path, false) {
                            should_quit = true;
                            break;
                        }
                    }
                    TrayCommand::OpenLatestClip => {
                        tracing::info!(
                            "Open latest clip requested from tray; waiting for pending saves before GUI handoff"
                        );
                        drain_in_flight_saves(
                            &mut in_flight_saves,
                            &config,
                            &config_path,
                            Duration::from_secs(10),
                        );
                        if spawn_gui_handoff(&config_path, true) {
                            should_quit = true;
                            break;
                        }
                    }
                    TrayCommand::OpenClipsFolder => {
                        if let Err(err) = std::fs::create_dir_all(&config.output_dir) {
                            tracing::warn!(error = %err, "failed to ensure output_dir exists");
                        }
                        if let Err(err) = open_folder_selecting(&config.output_dir) {
                            tracing::warn!(error = %err, "failed to open clips folder");
                        }
                    }
                    TrayCommand::Quit => {
                        tracing::info!("quit requested from system tray");
                        should_quit = true;
                        break;
                    }
                }
            }
        }

        // 3b. Handle external `--open-latest` cross-process signal while daemon owns the lock.
        if !should_quit && poll_open_latest_signal() {
            tracing::info!(
                "Open latest clip signal received; waiting for pending saves before GUI handoff"
            );
            drain_in_flight_saves(
                &mut in_flight_saves,
                &config,
                &config_path,
                Duration::from_secs(10),
            );
            if spawn_gui_handoff(&config_path, true) {
                should_quit = true;
            }
        }

        // 4. Process global hotkey events.
        if !should_quit {
            if let Some(ref mut mgr) = hotkeys {
                while let Some(action) = mgr.poll_action() {
                    tracing::info!(action = ?action, "global hotkey triggered");
                    match action {
                        HotkeyAction::SaveClip => {
                            trigger_save_clip(&pipeline, &mut in_flight_saves, &config, None);
                        }
                        HotkeyAction::QuickSaveA | HotkeyAction::QuickSaveB => {
                            trigger_save_clip(
                                &pipeline,
                                &mut in_flight_saves,
                                &config,
                                Some(usize::from(action == HotkeyAction::QuickSaveB)),
                            );
                        }
                        HotkeyAction::ToggleRecording => {
                            toggle_recording(&mut pipeline, &mut user_paused, &config);
                            if !user_paused {
                                last_recovery_attempt = None;
                            }
                        }
                        HotkeyAction::ToggleMicMute => {
                            config.audio.microphone.muted = !config.audio.microphone.muted;
                            pipeline.set_track_muted(
                                AudioTrackKind::Microphone,
                                config.audio.microphone.muted,
                            );
                            tracing::info!(
                                muted = config.audio.microphone.muted,
                                "toggled microphone mute state"
                            );
                        }
                        HotkeyAction::OpenLibrary => {
                            if let Err(err) = std::fs::create_dir_all(&config.output_dir) {
                                tracing::warn!(error = %err, "failed to ensure output_dir exists");
                            }
                            if let Err(err) = open_folder_selecting(&config.output_dir) {
                                tracing::warn!(error = %err, "failed to open clip library folder");
                            }
                        }
                        HotkeyAction::OpenLatestClip => {
                            tracing::info!(
                                "Open latest clip hotkey triggered; waiting for pending saves before GUI handoff"
                            );
                            drain_in_flight_saves(
                                &mut in_flight_saves,
                                &config,
                                &config_path,
                                Duration::from_secs(10),
                            );
                            if spawn_gui_handoff(&config_path, true) {
                                should_quit = true;
                                break;
                            }
                        }
                        HotkeyAction::SaveScreenshot => {
                            tracing::debug!(
                                "SaveScreenshot hotkey ignored while running headless tray daemon"
                            );
                        }
                    }
                }
            }
        }

        // 5. Refresh tray tooltip & icon roughly once per second.
        if let Some(ref mut tray_daemon) = tray {
            if last_tray_refresh.elapsed() >= Duration::from_secs(1) {
                let stats = pipeline.stats();
                let status = TrayStatus {
                    is_recording: stats.is_running,
                    waiting_for_game: stats.waiting_for_game && !user_paused,
                    buffered_secs: stats.buffer.buffered_duration_us as f64 / 1_000_000.0,
                    buffer_mb: stats.buffer.retained_bytes as f64 / (1024.0 * 1024.0),
                    active_game: stats.current_target_name,
                    save_hotkey: save_hotkey_display.clone(),
                };
                tray_daemon.update_status(&status);
                last_tray_refresh = Instant::now();
            }
        }

        if let Some(max_secs) = options.max_seconds {
            if started.elapsed() >= Duration::from_secs(max_secs) {
                tracing::info!(max_seconds = max_secs, "daemon reached max_seconds limit");
                break;
            }
        }

        // Wake on native input instead of repeatedly polling an empty queue.
        let wait_ms = if in_flight_saves.is_empty() { 100 } else { 25 };
        #[cfg(windows)]
        {
            use windows::Win32::UI::WindowsAndMessaging::{
                MsgWaitForMultipleObjectsEx, MWMO_INPUTAVAILABLE, QS_ALLINPUT,
            };
            // SAFETY: no external handles. The next iteration drains the thread message queue.
            unsafe {
                let _ =
                    MsgWaitForMultipleObjectsEx(None, wait_ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            }
        }
        #[cfg(not(windows))]
        thread::sleep(Duration::from_millis(if pipeline.is_running() {
            25
        } else {
            wait_ms
        }));
    }

    // Drain any in-flight clip saves before shutting down cleanly.
    drain_in_flight_saves(
        &mut in_flight_saves,
        &config,
        &config_path,
        Duration::from_secs(10),
    );

    if let Some(ref mut det) = autodetector {
        det.stop();
    }
    if let Some(ref mut mgr) = hotkeys {
        mgr.unregister_all();
    }
    pipeline.stop()?;
    tracing::info!("cliprs daemon stopped cleanly");
    Ok(())
}

fn handle_completed_save(
    report: &cliprs_buffer::ExportReport,
    info: &crate::pipeline::SaveInfo,
    config: &AppConfig,
    config_path: &Path,
) {
    tracing::info!(
        path = %report.output_path.display(),
        bytes = report.mux_stats.bytes_written,
        elapsed_ms = report.elapsed.as_millis() as u64,
        "replay clip saved"
    );
    if config.play_save_chime {
        play_save_chime();
    }
    if config.overlay.enabled {
        let notif = info.notification(report);
        show_desktop_overlay(notif, &config.overlay);
    }
    if config.copy_path_on_save {
        if let Err(err) = copy_file_to_clipboard(&report.output_path) {
            tracing::warn!(error = %err, "failed to copy saved clip to clipboard");
        }
    }
    if config.nestrip.auto_upload {
        spawn_daemon_auto_upload(&report.output_path, config, config_path);
    }
}

fn drain_in_flight_saves(
    in_flight: &mut Vec<PendingSave>,
    config: &AppConfig,
    config_path: &Path,
    timeout: Duration,
) {
    for PendingSave { rx, info } in in_flight.drain(..) {
        match rx.recv_timeout(timeout) {
            Ok(Ok(report)) => {
                handle_completed_save(&report, &info, config, config_path);
            }
            Ok(Err(err)) => {
                tracing::error!(error = %err, "pending clip save failed during drain");
                if config.overlay.enabled {
                    show_desktop_overlay(
                        OverlayNotification::error(err.to_string()),
                        &config.overlay,
                    );
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "timed out or disconnected waiting for pending clip save");
            }
        }
    }
}

fn spawn_gui_handoff(config_path: &Path, open_latest: bool) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        tracing::warn!("failed to determine current executable path for GUI handoff");
        return false;
    };
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--handoff");
    if open_latest {
        cmd.arg("--open-latest");
    }
    if config_path != AppConfig::default_config_path() {
        cmd.arg("--config").arg(config_path);
    }
    match cmd.spawn() {
        Ok(_) => true,
        Err(err) => {
            tracing::warn!(error = %err, open_latest, "failed to launch GUI from tray daemon");
            false
        }
    }
}

fn spawn_daemon_auto_upload(clip_path: &Path, config: &AppConfig, config_path: &Path) {
    let creds_path = credentials_path_for_config(config_path);
    let creds = match NestripCredentials::load_or_default(&creds_path) {
        Ok(c) => c,
        Err(err) => {
            tracing::warn!(
                path = %creds_path.display(),
                error = %err,
                "failed to load nestrip_credentials.json for daemon auto-upload"
            );
            return;
        }
    };
    if !creds.is_connected(config.nestrip.auth_mode) {
        tracing::debug!("skipping nest.rip auto-upload; account is not connected");
        return;
    }

    let path = clip_path.to_path_buf();
    let nestrip_cfg = config.nestrip.clone();
    let overlay_cfg = config.overlay.clone();
    let folder_id = nestrip_cfg.folder_id.clone();

    let spawn_res = thread::Builder::new()
        .name("cliprs-daemon-upload".to_string())
        .spawn(move || {
            let mut client = NestripClient::new(nestrip_cfg.clone(), creds, Some(creds_path));
            match client.upload_file(&path, folder_id.as_deref(), |_| {}) {
                Ok(resp) => {
                    let share_url = resp.best_share_url();
                    let copied_url = if nestrip_cfg.copy_url_on_upload && !share_url.is_empty() {
                        match copy_text_to_clipboard(share_url) {
                            Ok(()) => true,
                            Err(err) => {
                                tracing::warn!(
                                    error = %err,
                                    "auto-uploaded clip, but failed to copy share URL to clipboard"
                                );
                                false
                            }
                        }
                    } else {
                        false
                    };
                    let label = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "clip.mp4".to_string());
                    tracing::info!(
                        file = %label,
                        url = %share_url,
                        copied_url,
                        "daemon auto-uploaded clip to nest.rip"
                    );
                    if overlay_cfg.enabled {
                        show_desktop_overlay(
                            OverlayNotification::clip_uploaded(&label, copied_url),
                            &overlay_cfg,
                        );
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        path = %path.display(),
                        error = %err,
                        "daemon auto-upload to nest.rip failed"
                    );
                }
            }
        });

    if let Err(err) = spawn_res {
        tracing::warn!(error = %err, "failed to spawn daemon auto-upload thread");
    }
}

fn trigger_save_clip(
    pipeline: &RecordingPipeline,
    in_flight: &mut Vec<PendingSave>,
    config: &AppConfig,
    slot: Option<usize>,
) {
    let (duration, badge) = PendingSave::parameters(config, slot);
    match pipeline.begin_save(duration, badge) {
        Ok((path, save)) => {
            tracing::info!(path = %path.display(), "triggered async replay clip save");
            in_flight.push(save);
        }
        Err(err) => {
            tracing::warn!(error = %err, "could not save replay clip");
            if config.overlay.enabled {
                show_desktop_overlay(OverlayNotification::error(err.to_string()), &config.overlay);
            }
        }
    }
}

fn toggle_recording(pipeline: &mut RecordingPipeline, user_paused: &mut bool, config: &AppConfig) {
    if !*user_paused && (pipeline.is_running() || pipeline.waiting_for_game()) {
        *user_paused = true;
        if let Err(err) = pipeline.stop() {
            tracing::error!(error = %err, "failed to pause recording pipeline");
        } else {
            tracing::info!("recording paused");
            if config.overlay.enabled {
                show_desktop_overlay(OverlayNotification::buffer_state(false), &config.overlay);
            }
        }
    } else {
        *user_paused = false;
        if let Err(err) = pipeline.start() {
            tracing::error!(error = %err, "failed to resume recording pipeline");
        } else {
            if pipeline.waiting_for_game() {
                return;
            }
            tracing::info!("recording resumed");
            if config.overlay.enabled {
                show_desktop_overlay(OverlayNotification::buffer_state(true), &config.overlay);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cliprs_common::ResolutionPreset;
    use tempfile::tempdir;

    #[test]
    fn headless_daemon_starts_buffers_and_exits_cleanly() {
        let dir = tempdir().expect("create tempdir");
        let cfg_path = dir.path().join("config.toml");

        let mut cfg = AppConfig::default();
        cfg.capture.target = CaptureTarget::TestPattern;
        cfg.capture.fps = 30;
        cfg.capture.resolution = ResolutionPreset::Custom {
            width: 320,
            height: 180,
        };
        cfg.buffer.duration_secs = 5;
        cfg.output_dir = dir.path().join("clips");

        let opts = DaemonOptions {
            no_tray: true,
            no_hotkeys: true,
            max_seconds: Some(1),
            minimized: true,
        };

        run_daemon(cfg, cfg_path.clone(), opts).expect("headless daemon smoke run");
        assert!(
            cfg_path.is_file(),
            "daemon should persist default config.toml"
        );
    }
}
