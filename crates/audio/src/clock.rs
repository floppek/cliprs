//! Shared monotonic media clock for tight audio/video PTS synchronization.
//!
//! Video capture and all audio capture tracks (`GameSystem`, `Microphone`, `VoiceChat`)
//! share one [`SharedMediaClock`] instance (backed by an `Arc<Instant>` origin) so every
//! `EncodedVideoPacket` and `EncodedAudioPacket` uses the exact same microsecond timeline.

use std::sync::Arc;
use std::time::Instant;

/// Cloneable monotonic microsecond clock shared across video and multi-track audio pipelines.
#[derive(Debug, Clone)]
pub struct SharedMediaClock {
    origin: Arc<Instant>,
}

/// Alias for [`SharedMediaClock`] when passed specifically to audio capture/engine APIs.
pub type AudioClock = SharedMediaClock;

impl SharedMediaClock {
    /// Create a new shared clock anchored at `Instant::now()`.
    pub fn now() -> Self {
        Self::from_origin(Instant::now())
    }

    /// Create a new shared clock anchored at a caller-provided [`Instant`].
    pub fn from_origin(origin: Instant) -> Self {
        Self {
            origin: Arc::new(origin),
        }
    }

    /// Return the underlying monotonic origin instant.
    #[inline]
    pub fn origin(&self) -> Instant {
        *self.origin
    }

    /// Return elapsed microseconds since the shared clock origin.
    #[inline]
    pub fn now_us(&self) -> i64 {
        self.elapsed_us_at(Instant::now())
    }

    /// Return the signed microsecond offset of `instant` relative to the clock origin.
    ///
    /// Returns a negative value if `instant` occurred before `self.origin()`, saturating
    /// cleanly to `i64::MIN..=i64::MAX` without panicking.
    #[inline]
    pub fn elapsed_us_at(&self, instant: Instant) -> i64 {
        let origin = *self.origin;
        if let Some(elapsed) = instant.checked_duration_since(origin) {
            i64::try_from(elapsed.as_micros()).unwrap_or(i64::MAX)
        } else if let Some(before) = origin.checked_duration_since(instant) {
            let us = i64::try_from(before.as_micros()).unwrap_or(i64::MAX);
            us.saturating_neg()
        } else {
            0
        }
    }
}

impl Default for SharedMediaClock {
    fn default() -> Self {
        Self::now()
    }
}

/// Monotonic PTS tracker for a single audio track anchored to a [`SharedMediaClock`].
///
/// Advances smoothly by exact sample count during continuous streaming (eliminating OS
/// wakeup jitter), while resynchronizing to `clock.now_us()` whenever drift exceeds
/// `max_drift_us` (for example after silent desktop loopback pauses where WASAPI stops
/// firing buffer events).
#[derive(Debug, Clone)]
pub struct TrackPtsTracker {
    clock: SharedMediaClock,
    sample_rate: u32,
    anchor_pts_us: Option<i64>,
    frames_since_anchor: u64,
    last_emitted_pts_us: Option<i64>,
    max_drift_us: i64,
}

impl TrackPtsTracker {
    /// Default drift threshold before re-anchoring to wall-clock (`50 ms`).
    pub const DEFAULT_MAX_DRIFT_US: i64 = 50_000;

    pub fn new(clock: SharedMediaClock, sample_rate: u32) -> Self {
        Self {
            clock,
            sample_rate: sample_rate.max(1),
            anchor_pts_us: None,
            frames_since_anchor: 0,
            last_emitted_pts_us: None,
            max_drift_us: Self::DEFAULT_MAX_DRIFT_US,
        }
    }

    /// Compute a smooth, strictly monotonic start PTS (in microseconds) for an incoming
    /// chunk of `frame_count` per-channel samples that just arrived at `clock.now_us()`.
    pub fn next_pts_us(&mut self, frame_count: usize) -> i64 {
        let now_us = self.clock.now_us();
        let chunk_dur_us = samples_to_us(frame_count as u64, self.sample_rate) as i64;
        // A captured audio buffer represents audio that just finished recording, so its
        // nominal start time is `now_us - chunk_dur_us`.
        let estimated_start_us = now_us.saturating_sub(chunk_dur_us).max(0);

        let pts_us = match self.anchor_pts_us {
            None => {
                self.anchor_pts_us = Some(estimated_start_us);
                self.frames_since_anchor = 0;
                estimated_start_us
            }
            Some(anchor) => {
                let predicted = anchor
                    .saturating_add(
                        samples_to_us(self.frames_since_anchor, self.sample_rate) as i64
                    );
                let drift = estimated_start_us.saturating_sub(predicted).abs();
                if drift > self.max_drift_us {
                    let reanchored = if let Some(last) = self.last_emitted_pts_us {
                        estimated_start_us.max(last.saturating_add(1))
                    } else {
                        estimated_start_us
                    };
                    self.anchor_pts_us = Some(reanchored);
                    self.frames_since_anchor = 0;
                    reanchored
                } else {
                    predicted
                }
            }
        };

        let monotonic_pts = match self.last_emitted_pts_us {
            Some(last) if pts_us <= last => last.saturating_add(1),
            _ => pts_us,
        };

        self.frames_since_anchor = self.frames_since_anchor.saturating_add(frame_count as u64);
        self.last_emitted_pts_us = Some(monotonic_pts);
        monotonic_pts
    }
}

/// Convert a per-channel sample frame count to microseconds at `sample_rate` Hz.
#[inline]
pub const fn samples_to_us(frame_count: u64, sample_rate: u32) -> u64 {
    if sample_rate == 0 {
        return 0;
    }
    ((frame_count as u128 * 1_000_000u128) / (sample_rate as u128)) as u64
}
