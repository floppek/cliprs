//! Lock-free bounded frame queue helpers (drop-oldest backpressure and atomic monotonic
//! timestamp advancement) shared by the Windows WGC capture callback and cross-platform
//! unit tests.

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use crossbeam_channel::{Receiver, Sender, TrySendError};

/// Deadline-accumulating frame rate limiter ensuring WGC capture honors the configured FPS cap
/// even on high-refresh-rate displays (144 Hz / 240 Hz), without halving framerate on jittery
/// 60 Hz captures or bursting after static/idle desktop pauses.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[derive(Debug, Clone)]
pub(crate) struct FrameRateLimiter {
    interval_us: i64,
    grace_us: i64,
    next_due_us: Option<i64>,
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
impl FrameRateLimiter {
    pub(crate) fn new(target_fps: u32) -> Self {
        let fps = target_fps.max(1) as i64;
        let interval_us = 1_000_000 / fps;
        // 10% early-arrival grace prevents minor DWM jitter from halving 60 Hz -> 30 fps
        // while still cleanly rejecting intermediate 120/144/240 Hz frames.
        let grace_us = interval_us / 10;
        Self {
            interval_us,
            grace_us,
            next_due_us: None,
        }
    }

    /// Returns `true` if a frame arriving at `now_us` should be captured and encoded.
    pub(crate) fn should_emit(&mut self, now_us: i64) -> bool {
        let Some(due) = self.next_due_us else {
            self.next_due_us = Some(now_us.saturating_add(self.interval_us));
            return true;
        };
        if now_us.saturating_add(self.grace_us) < due {
            return false;
        }
        // Advance from `due` for steady cadence, or re-anchor to `now_us` after an idle gap
        // so returning motion never emits a catch-up burst.
        let next = if now_us > due.saturating_add(self.interval_us) {
            now_us.saturating_add(self.interval_us)
        } else {
            due.saturating_add(self.interval_us)
        };
        self.next_due_us = Some(next);
        true
    }
}

/// Advance an atomic microsecond timestamp watermark so every emitted frame has a strictly
/// monotonically increasing `timestamp_us`, even when concurrent or sub-microsecond
/// callbacks observe the same wall-clock reading.
pub(crate) fn next_monotonic_timestamp(last: &AtomicI64, raw_us: i64) -> i64 {
    let mut prev = last.load(Ordering::Relaxed);
    loop {
        let next = raw_us.max(prev.saturating_add(1));
        match last.compare_exchange_weak(prev, next, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(actual) => prev = actual,
        }
    }
}

/// Push `item` into a bounded channel without ever blocking the producer.
///
/// When the channel is full, the oldest queued item is evicted via `rx_drop.try_recv()`
/// and `dropped_count` is incremented so real-time capture callbacks never stall waiting on
/// a slow downstream encoder.
pub(crate) fn push_drop_oldest<T>(
    tx: &Sender<T>,
    rx_drop: &Receiver<T>,
    item: T,
    dropped_count: &AtomicU64,
    capacity: usize,
) {
    let mut pending = item;
    for _ in 0..=capacity {
        match tx.try_send(pending) {
            Ok(()) => return,
            Err(TrySendError::Full(returned)) => {
                if rx_drop.try_recv().is_ok() {
                    dropped_count.fetch_add(1, Ordering::Relaxed);
                }
                pending = returned;
            }
            Err(TrySendError::Disconnected(_)) => return,
        }
    }
    // Retry loop exhausted without delivering `pending`; count it as dropped.
    dropped_count.fetch_add(1, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::bounded;

    #[test]
    fn monotonic_timestamp_strictly_increases_on_equal_or_regressing_inputs() {
        let last = AtomicI64::new(-1);
        assert_eq!(next_monotonic_timestamp(&last, 0), 0);
        assert_eq!(next_monotonic_timestamp(&last, 0), 1);
        assert_eq!(next_monotonic_timestamp(&last, 0), 2);
        assert_eq!(next_monotonic_timestamp(&last, 16_666), 16_666);
        assert_eq!(next_monotonic_timestamp(&last, 10_000), 16_667);
    }

    #[test]
    fn push_drop_oldest_evicts_stale_frames_without_blocking() {
        let (tx, rx) = bounded::<u32>(3);
        let rx_drop = rx.clone();
        let dropped = AtomicU64::new(0);

        for frame_id in 0..6 {
            push_drop_oldest(&tx, &rx_drop, frame_id, &dropped, 3);
        }

        assert_eq!(dropped.load(Ordering::Relaxed), 3);
        let remaining: Vec<u32> = rx.try_iter().collect();
        assert_eq!(remaining, vec![3, 4, 5]);
    }

    #[test]
    fn push_drop_oldest_counts_unsent_item_when_retries_exhausted() {
        // Capacity-0 channel cannot buffer without a concurrent receiver, so `try_recv`
        // never succeeds and the retry loop exhausts cleanly counting 1 drop.
        let (tx, rx) = bounded::<u32>(0);
        let rx_drop = rx.clone();
        let dropped = AtomicU64::new(0);

        push_drop_oldest(&tx, &rx_drop, 42, &dropped, 0);
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn frame_rate_limiter_caps_144hz_and_240hz_to_target_fps() {
        // 144 Hz input (~6944 us) capped to 60 fps -> ~60 emitted frames over 1 second.
        let mut lim60 = FrameRateLimiter::new(60);
        let mut emitted = 0u32;
        for i in 0..144 {
            let now_us = (i * 1_000_000) / 144;
            if lim60.should_emit(now_us) {
                emitted += 1;
            }
        }
        assert!(
            (58..=61).contains(&emitted),
            "expected ~60 fps from 144 Hz source, got {emitted}"
        );

        // 240 Hz input capped to 60 fps -> ~60 emitted frames over 1 second.
        let mut lim60_240 = FrameRateLimiter::new(60);
        let mut emitted_240 = 0u32;
        for i in 0..240 {
            let now_us = (i * 1_000_000) / 240;
            if lim60_240.should_emit(now_us) {
                emitted_240 += 1;
            }
        }
        assert!(
            (59..=61).contains(&emitted_240),
            "expected ~60 fps from 240 Hz source, got {emitted_240}"
        );

        // 144 Hz input capped to 30 fps -> ~30 emitted frames over 1 second.
        let mut lim30 = FrameRateLimiter::new(30);
        let mut emitted_30 = 0u32;
        for i in 0..144 {
            let now_us = (i * 1_000_000) / 144;
            if lim30.should_emit(now_us) {
                emitted_30 += 1;
            }
        }
        assert!(
            (29..=31).contains(&emitted_30),
            "expected ~30 fps from 144 Hz source, got {emitted_30}"
        );

        // 170 Hz input capped to 60 fps -> 60 emitted frames over 1 second (never quantized to 57 fps).
        let mut lim60_170 = FrameRateLimiter::new(60);
        let mut emitted_170 = 0u32;
        for i in 0..170 {
            let now_us = (i * 1_000_000) / 170;
            if lim60_170.should_emit(now_us) {
                emitted_170 += 1;
            }
        }
        assert!(
            (59..=61).contains(&emitted_170),
            "expected ~60 fps from 170 Hz source, got {emitted_170}"
        );
    }

    #[test]
    fn frame_rate_limiter_tolerates_60hz_jitter_and_suppresses_idle_bursts() {
        let mut lim = FrameRateLimiter::new(60);
        let mut emitted = 0u32;
        // Simulate 60 Hz with ±1.0 ms DWM jitter; must keep all frames (never halve to 30 fps).
        for i in 0..60 {
            let jitter = if i % 2 == 0 { -900 } else { 900 };
            let now_us = ((i * 1_000_000) / 60 + jitter).max(0);
            if lim.should_emit(now_us) {
                emitted += 1;
            }
        }
        assert_eq!(emitted, 60);

        // After a 5-second idle static screen, the next frame emits once and re-anchors
        // (does NOT emit a catch-up burst on frames arriving 2 ms later).
        assert!(lim.should_emit(6_000_000));
        assert!(!lim.should_emit(6_002_000));
        assert!(!lim.should_emit(6_005_000));
    }
}
