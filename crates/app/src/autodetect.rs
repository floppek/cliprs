//! Background fullscreen / borderless game auto-detection watcher.
//!
//! Polls the foreground app, emitting only game transitions.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use cliprs_capture::{detect_active_game, is_game_process_alive, CapturedWindowInfo};
use cliprs_common::{ClipError, Result};
use crossbeam_channel::{unbounded, Receiver, Sender};
use parking_lot::Mutex;

/// Default polling interval between foreground game checks.
pub const DEFAULT_AUTODETECT_INTERVAL: Duration = Duration::from_millis(250);

/// Default consecutive misses required before emitting [`AutoDetectEvent::GameStopped`]
/// (750 ms at the 250 ms polling cadence) so transient focus flickers do not wipe the buffer.
pub const DEFAULT_STOP_HYSTERESIS_POLLS: u32 = 3;

/// Default consecutive detections required before emitting [`AutoDetectEvent::GameStarted`]
/// (500 ms at the 250 ms polling cadence) so brief screenshot/popup overlays never spin up
/// D3D11/encoder resources and inflate RAM.
pub const DEFAULT_START_HYSTERESIS_POLLS: u32 = 2;

/// State transition emitted by [`GameAutoDetector`] when the active game changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoDetectEvent {
    /// A fullscreen, borderless-fullscreen, or allowlisted game window became active.
    GameStarted(CapturedWindowInfo),
    /// Focus switched directly from one detected game window to another.
    GameChanged {
        previous: CapturedWindowInfo,
        current: CapturedWindowInfo,
    },
    /// Previously tracked game exited or remained unfocused past the hysteresis threshold.
    GameStopped(CapturedWindowInfo),
}

/// Pure, deterministic state machine tracking active game transitions with hysteresis.
#[derive(Debug, Clone)]
pub struct GameDetectorState {
    active: Option<CapturedWindowInfo>,
    pending_start: Option<CapturedWindowInfo>,
    pending_start_polls: u32,
    start_hysteresis_polls: u32,
    missing_polls: u32,
    stop_hysteresis_polls: u32,
}

impl Default for GameDetectorState {
    fn default() -> Self {
        Self::new(DEFAULT_STOP_HYSTERESIS_POLLS)
    }
}

impl GameDetectorState {
    pub fn new(stop_hysteresis_polls: u32) -> Self {
        Self::with_hysteresis(1, stop_hysteresis_polls)
    }

    pub fn with_hysteresis(start_hysteresis_polls: u32, stop_hysteresis_polls: u32) -> Self {
        Self {
            active: None,
            pending_start: None,
            pending_start_polls: 0,
            start_hysteresis_polls: start_hysteresis_polls.max(1),
            missing_polls: 0,
            stop_hysteresis_polls: stop_hysteresis_polls.max(1),
        }
    }

    /// Currently tracked active game window, if any.
    pub fn active_game(&self) -> Option<&CapturedWindowInfo> {
        self.active.as_ref()
    }

    /// Feed the latest foreground detection sample and return a transition event only when
    /// the tracked game genuinely starts, changes, or stops.
    pub fn update(&mut self, detected: Option<CapturedWindowInfo>) -> Option<AutoDetectEvent> {
        self.update_with_liveness(detected, false)
    }

    /// Feed the latest foreground detection sample together with whether the currently
    /// tracked game process/window is still alive in the background.
    ///
    /// When `active_alive` is `true` and the foreground window is no longer the game
    /// (e.g., Alt-Tab to Discord/Chrome/Cliprs), the game stays active and the replay
    /// buffer is preserved so clipping continues working in the background.
    pub fn update_with_liveness(
        &mut self,
        detected: Option<CapturedWindowInfo>,
        active_alive: bool,
    ) -> Option<AutoDetectEvent> {
        match (self.active.clone(), detected) {
            (None, None) => {
                self.missing_polls = 0;
                self.pending_start = None;
                self.pending_start_polls = 0;
                None
            }
            (None, Some(new_game)) => {
                self.missing_polls = 0;
                let same_pending = self
                    .pending_start
                    .as_ref()
                    .is_some_and(|p| is_same_game_instance(p, &new_game));
                if same_pending {
                    self.pending_start_polls = self.pending_start_polls.saturating_add(1);
                } else {
                    self.pending_start = Some(new_game.clone());
                    self.pending_start_polls = 1;
                }
                if self.pending_start_polls >= self.start_hysteresis_polls {
                    self.pending_start = None;
                    self.pending_start_polls = 0;
                    self.active = Some(new_game.clone());
                    Some(AutoDetectEvent::GameStarted(new_game))
                } else {
                    None
                }
            }
            (Some(prev), Some(curr)) => {
                self.missing_polls = 0;
                if is_same_game_instance(&prev, &curr) {
                    // Refresh title/bounds silently without emitting a spurious switch event.
                    self.active = Some(curr);
                    None
                } else {
                    self.active = Some(curr.clone());
                    Some(AutoDetectEvent::GameChanged {
                        previous: prev,
                        current: curr,
                    })
                }
            }
            (Some(prev), None) => {
                if active_alive {
                    self.missing_polls = 0;
                    return None;
                }
                self.missing_polls = self.missing_polls.saturating_add(1);
                if self.missing_polls >= self.stop_hysteresis_polls {
                    self.active = None;
                    self.missing_polls = 0;
                    Some(AutoDetectEvent::GameStopped(prev))
                } else {
                    None
                }
            }
        }
    }
}

fn is_same_game_instance(a: &CapturedWindowInfo, b: &CapturedWindowInfo) -> bool {
    a.hwnd == b.hwnd && a.pid == b.pid && a.process_name.eq_ignore_ascii_case(&b.process_name)
}

/// Low-overhead background thread watching for active fullscreen/borderless games.
pub struct GameAutoDetector {
    stop_flag: Arc<AtomicBool>,
    stop_tx: Sender<()>,
    current: Arc<Mutex<Option<CapturedWindowInfo>>>,
    rx: Receiver<AutoDetectEvent>,
    worker: Option<JoinHandle<()>>,
}

impl GameAutoDetector {
    /// Start polling `detect_active_game(allowlist)` on a background thread.
    pub fn start(
        allowlist: Vec<String>,
        poll_interval: Duration,
        stop_hysteresis_polls: u32,
    ) -> Result<Self> {
        let interval = poll_interval.max(Duration::from_millis(100));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let (stop_tx, stop_rx) = crossbeam_channel::bounded::<()>(1);
        let current = Arc::new(Mutex::new(None));
        let (tx, rx) = unbounded::<AutoDetectEvent>();

        let thread_stop = Arc::clone(&stop_flag);
        let thread_current = Arc::clone(&current);

        let handle = thread::Builder::new()
            .name("cliprs-autodetect".to_string())
            .spawn(move || {
                run_autodetect_loop(
                    allowlist,
                    interval,
                    stop_hysteresis_polls,
                    thread_stop,
                    stop_rx,
                    thread_current,
                    tx,
                );
            })
            .map_err(|err| {
                ClipError::Capture(format!("failed to spawn cliprs-autodetect thread: {err}"))
            })?;

        Ok(Self {
            stop_flag,
            stop_tx,
            current,
            rx,
            worker: Some(handle),
        })
    }

    /// Borrow the event channel yielding game start/change/stop transitions.
    pub fn receiver(&self) -> &Receiver<AutoDetectEvent> {
        &self.rx
    }

    /// Poll the next [`AutoDetectEvent`] without blocking.
    pub fn try_recv(&self) -> Option<AutoDetectEvent> {
        self.rx.try_recv().ok()
    }

    /// Snapshot the currently detected active game, if any.
    pub fn current_game(&self) -> Option<CapturedWindowInfo> {
        self.current.lock().clone()
    }

    /// Stop the background polling thread cleanly.
    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        let _ = self.stop_tx.try_send(());
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for GameAutoDetector {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_autodetect_loop(
    allowlist: Vec<String>,
    poll_interval: Duration,
    stop_hysteresis_polls: u32,
    stop_flag: Arc<AtomicBool>,
    stop_rx: Receiver<()>,
    current: Arc<Mutex<Option<CapturedWindowInfo>>>,
    tx: Sender<AutoDetectEvent>,
) {
    let mut state =
        GameDetectorState::with_hysteresis(DEFAULT_START_HYSTERESIS_POLLS, stop_hysteresis_polls);

    while !stop_flag.load(Ordering::Acquire) {
        let detected = detect_active_game(&allowlist);
        let active_alive = match (state.active_game(), &detected) {
            (Some(active), None) => is_game_process_alive(active.pid, active.hwnd),
            _ => false,
        };
        if let Some(event) = state.update_with_liveness(detected, active_alive) {
            *current.lock() = state.active_game().cloned();
            if tx.send(event).is_err() {
                break;
            }
        } else {
            *current.lock() = state.active_game().cloned();
        }

        // Sleep the full poll interval in one OS wait while waking immediately on stop().
        match stop_rx.recv_timeout(poll_interval) {
            Ok(()) | Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use cliprs_capture::WindowRect;

    use super::*;

    fn sample_game(hwnd: isize, pid: u32, exe: &str, tag: &str) -> CapturedWindowInfo {
        CapturedWindowInfo {
            hwnd,
            pid,
            title: tag.to_string(),
            class_name: "UnrealWindow".to_string(),
            process_name: exe.to_string(),
            game_tag: tag.to_string(),
            rect: WindowRect::from_size(0, 0, 1920, 1080),
            is_fullscreen: true,
            is_borderless: true,
            is_allowlisted: false,
        }
    }

    #[test]
    fn state_machine_handles_start_steady_hysteresis_switch_and_stop() {
        let mut state = GameDetectorState::new(2);
        let valorant = sample_game(101, 4200, "VALORANT-Win64-Shipping.exe", "Valorant");
        let cs2 = sample_game(202, 5300, "cs2.exe", "Counter-Strike 2");

        // Idle -> idle emits nothing.
        assert_eq!(state.update(None), None);
        assert!(state.active_game().is_none());

        // Idle -> GameA emits GameStarted.
        assert_eq!(
            state.update(Some(valorant.clone())),
            Some(AutoDetectEvent::GameStarted(valorant.clone()))
        );
        assert_eq!(state.active_game(), Some(&valorant));

        // Steady GameA emits nothing (no spam).
        assert_eq!(state.update(Some(valorant.clone())), None);

        // Single brief miss (Alt-Tab flash) does NOT trigger GameStopped.
        assert_eq!(state.update(None), None);
        assert_eq!(state.active_game(), Some(&valorant));

        // Returning to GameA resets miss counter cleanly.
        assert_eq!(state.update(Some(valorant.clone())), None);

        // Switching directly to GameB emits GameChanged.
        assert_eq!(
            state.update(Some(cs2.clone())),
            Some(AutoDetectEvent::GameChanged {
                previous: valorant,
                current: cs2.clone(),
            })
        );
        assert_eq!(state.active_game(), Some(&cs2));

        // Two consecutive misses exceed hysteresis -> GameStopped.
        assert_eq!(state.update(None), None);
        assert_eq!(state.update(None), Some(AutoDetectEvent::GameStopped(cs2)));
        assert!(state.active_game().is_none());
    }

    #[test]
    fn background_detector_starts_and_stops_cleanly() {
        let mut detector =
            GameAutoDetector::start(Vec::new(), Duration::from_millis(120), 2).expect("start");
        thread::sleep(Duration::from_millis(60));
        detector.stop();
    }

    #[test]
    fn alt_tab_keeps_game_active_while_process_alive_and_stops_on_exit() {
        let mut state = GameDetectorState::new(2);
        let roblox = sample_game(303, 9001, "RobloxPlayerBeta.exe", "Roblox");

        assert_eq!(
            state.update_with_liveness(Some(roblox.clone()), false),
            Some(AutoDetectEvent::GameStarted(roblox.clone()))
        );

        // Many unfocused polls while the game is still running in the background must NOT stop.
        for _ in 0..10 {
            assert_eq!(state.update_with_liveness(None, true), None);
            assert_eq!(state.active_game(), Some(&roblox));
        }

        // Once the game process actually exits, hysteresis stops it cleanly.
        assert_eq!(state.update_with_liveness(None, false), None);
        assert_eq!(
            state.update_with_liveness(None, false),
            Some(AutoDetectEvent::GameStopped(roblox))
        );
        assert!(state.active_game().is_none());
    }

    #[test]
    fn start_hysteresis_ignores_brief_popup_before_confirming_game() {
        let mut state = GameDetectorState::with_hysteresis(2, 2);
        let game = sample_game(404, 7777, "cs2.exe", "Counter-Strike 2");

        // Single brief hit followed by miss must NOT emit GameStarted.
        assert_eq!(state.update_with_liveness(Some(game.clone()), false), None);
        assert_eq!(state.update_with_liveness(None, false), None);
        assert!(state.active_game().is_none());

        // Two consecutive hits confirm a real game session.
        assert_eq!(state.update_with_liveness(Some(game.clone()), false), None);
        assert_eq!(
            state.update_with_liveness(Some(game.clone()), false),
            Some(AutoDetectEvent::GameStarted(game))
        );
    }
}
