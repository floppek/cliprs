//! Lock-free bounded frame queue helpers (drop-oldest backpressure and atomic monotonic
//! timestamp advancement) shared by the Windows WGC capture callback and cross-platform
//! unit tests.

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use crossbeam_channel::{Receiver, Sender, TrySendError};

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
}
