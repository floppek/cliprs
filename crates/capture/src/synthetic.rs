//! Real-time paced deterministic BGRA8 synthetic capture backend.
//!
//! Used for `CaptureTarget::TestPattern` on Windows and as the default cross-platform
//! capture backend on macOS/Linux so the full capture -> encode -> ring buffer -> MP4
//! pipeline can be exercised end-to-end with zero disk I/O and smoothly animated frames.

use std::thread;
use std::time::{Duration, Instant};

use bytes::BytesMut;
use cliprs_common::{CaptureBackend, CaptureConfig, CapturedFrame, ClipError, Result};

/// Default virtual source width when `ResolutionPreset::Source` is selected.
const DEFAULT_SOURCE_WIDTH: u32 = 1920;
/// Default virtual source height when `ResolutionPreset::Source` is selected.
const DEFAULT_SOURCE_HEIGHT: u32 = 1080;
/// Number of entries in the cyclic color-sweep palette.
const PALETTE_LEN: usize = 256;

/// Smoothly animated BGRA8 test-pattern [`CaptureBackend`].
///
/// Generates real-time paced BGRA8 frames containing:
/// - A smooth diagonal moving color sweep
/// - A 64-pixel alignment grid
/// - A bright vertical sweep bar moving smoothly across the frame
/// - A bottom live frame-index progress bar with 1-second phase indicator
pub struct SyntheticCaptureBackend {
    source_width: u32,
    source_height: u32,
    realtime_pacing: bool,
    target_label: String,
    running: bool,
    width: u32,
    height: u32,
    fps: u32,
    start_instant: Option<Instant>,
    frame_index: u64,
    last_timestamp_us: i64,
    /// Precomputed 256-entry BGRA rainbow palette repeated for fast scanline copies.
    sweep_row: Vec<u8>,
}

impl Default for SyntheticCaptureBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl SyntheticCaptureBackend {
    /// Create a real-time paced synthetic backend backed by a 1920x1080 virtual canvas.
    pub fn new() -> Self {
        Self {
            source_width: DEFAULT_SOURCE_WIDTH,
            source_height: DEFAULT_SOURCE_HEIGHT,
            realtime_pacing: true,
            target_label: "TestPattern".to_string(),
            running: false,
            width: DEFAULT_SOURCE_WIDTH,
            height: DEFAULT_SOURCE_HEIGHT,
            fps: 60,
            start_instant: None,
            frame_index: 0,
            last_timestamp_us: -1,
            sweep_row: Vec::new(),
        }
    }

    /// Override the virtual source dimensions used when `ResolutionPreset::Source` is chosen.
    pub fn with_source_dimensions(mut self, width: u32, height: u32) -> Self {
        self.source_width = width.max(64) & !1;
        self.source_height = height.max(64) & !1;
        self
    }

    /// Enable or disable real-time frame pacing (enabled by default).
    /// Disabling pacing is useful in deterministic unit tests.
    pub fn with_pacing(mut self, realtime_pacing: bool) -> Self {
        self.realtime_pacing = realtime_pacing;
        self
    }

    /// Override the label returned by [`CaptureBackend::current_target_name`].
    pub fn with_target_label(mut self, label: impl Into<String>) -> Self {
        self.target_label = label.into();
        self
    }

    /// Current resolved output dimensions `(width, height)`.
    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Number of frames emitted since the last [`CaptureBackend::start`].
    pub fn frames_emitted(&self) -> u64 {
        self.frame_index
    }

    fn build_sweep_row(width: u32) -> Vec<u8> {
        // Allocate `width + PALETTE_LEN` pixels so any starting phase in `0..PALETTE_LEN`
        // can copy a contiguous `width * 4` byte slice for each scanline.
        let total_pixels = (width as usize) + PALETTE_LEN;
        let mut row = Vec::with_capacity(total_pixels * 4);

        for x in 0..total_pixels {
            // Smooth 256-step HSV-like color wheel mapped cleanly into dark-to-vivid tones
            // so the grid and frame-index HUD remain crisp and readable.
            let phase = (x / 4) % PALETTE_LEN;
            let (r, g, b) = color_wheel_rgb(phase as u8);
            // BGRA8 byte order (alpha = 255).
            row.push(b);
            row.push(g);
            row.push(r);
            row.push(0xFF);
        }

        row
    }

    fn render_frame(&self, frame_idx: u64, timestamp_us: i64) -> CapturedFrame {
        let width = self.width as usize;
        let height = self.height as usize;
        let stride = width * 4;
        let mut buf = BytesMut::zeroed(stride * height);
        let pixels = buf.as_mut();

        // 1. Diagonal moving color sweep via fast per-row memcpy from precomputed sweep row.
        let base_shift = ((frame_idx.wrapping_mul(3)) % (PALETTE_LEN as u64)) as usize;
        for y in 0..height {
            let phase_px = (base_shift + (y / 3)) % PALETTE_LEN;
            let src_start = phase_px * 4;
            let dst_start = y * stride;
            pixels[dst_start..dst_start + stride]
                .copy_from_slice(&self.sweep_row[src_start..src_start + stride]);
        }

        // 2. Crisp 64-pixel alignment grid (subtle translucent brightening).
        let grid_step = 64usize;
        for y in (0..height).step_by(grid_step) {
            let row_start = y * stride;
            for px in pixels[row_start..row_start + stride].as_chunks_mut::<4>().0 {
                px[0] = px[0].saturating_add(48);
                px[1] = px[1].saturating_add(48);
                px[2] = px[2].saturating_add(48);
            }
        }
        for y in 0..height {
            let row_start = y * stride;
            for x in (0..width).step_by(grid_step) {
                let idx = row_start + x * 4;
                pixels[idx] = pixels[idx].saturating_add(48);
                pixels[idx + 1] = pixels[idx + 1].saturating_add(48);
                pixels[idx + 2] = pixels[idx + 2].saturating_add(48);
            }
        }

        // 3. Smoothly moving vertical sweep bar.
        let bar_w = (width / 64).clamp(6, 24);
        let speed_px = ((width / 120).max(3)) as u64;
        let bar_x = ((frame_idx.wrapping_mul(speed_px)) as usize) % width;
        let bar_end = (bar_x + bar_w).min(width);
        for y in 0..height {
            let row_start = y * stride;
            for x in bar_x..bar_end {
                let idx = row_start + x * 4;
                pixels[idx] = 0xFF;
                pixels[idx + 1] = 0xF5;
                pixels[idx + 2] = 0xE8;
                pixels[idx + 3] = 0xFF;
            }
        }

        // 4. Bottom live frame-index progress bar + 1-second heartbeat block.
        let fps = u64::from(self.fps.max(1));
        let bar_margin_x = (width / 16).min(64);
        let bar_track_w = width.saturating_sub(bar_margin_x * 2).max(16);
        let bar_h = (height / 24).clamp(12, 36);
        let bar_bottom = height.saturating_sub((height / 24).clamp(8, 28));
        let bar_top = bar_bottom.saturating_sub(bar_h);

        // Progress cycles cleanly once every 5 seconds of frames.
        let cycle_frames = fps.saturating_mul(5).max(1);
        let filled_w = (((frame_idx % cycle_frames) + 1) as usize).saturating_mul(bar_track_w)
            / (cycle_frames as usize);

        // Dark track background with bright cyan/amber fill.
        for y in bar_top..bar_bottom {
            let row_start = y * stride;
            let is_border = y == bar_top || y + 1 == bar_bottom;
            for rel_x in 0..bar_track_w {
                let x = bar_margin_x + rel_x;
                let idx = row_start + x * 4;
                if is_border || rel_x == 0 || rel_x + 1 == bar_track_w {
                    pixels[idx] = 0xEE;
                    pixels[idx + 1] = 0xEE;
                    pixels[idx + 2] = 0xEE;
                    pixels[idx + 3] = 0xFF;
                } else if rel_x < filled_w {
                    // Bright teal-cyan fill (BGRA)
                    pixels[idx] = 0xF0;
                    pixels[idx + 1] = 0xD8;
                    pixels[idx + 2] = 0x24;
                    pixels[idx + 3] = 0xFF;
                } else {
                    // Dark slate trough
                    pixels[idx] = 0x26;
                    pixels[idx + 1] = 0x20;
                    pixels[idx + 2] = 0x1C;
                    pixels[idx + 3] = 0xFF;
                }
            }
        }

        // 16-bit binary frame-index strip just above the progress bar so every single frame
        // has a unique, machine-verifiable visual signature.
        let bit_count = 16usize;
        let bit_cell_w = (bar_track_w / (bit_count * 2)).clamp(4, 24);
        let bit_cell_h = (bar_h / 2).clamp(6, 16);
        let bit_bottom = bar_top.saturating_sub(6);
        let bit_top = bit_bottom.saturating_sub(bit_cell_h);
        if bit_top < bit_bottom {
            for bit in 0..bit_count {
                let is_set = ((frame_idx >> (bit_count - 1 - bit)) & 1) == 1;
                let cell_x0 = bar_margin_x + bit * (bit_cell_w + 4);
                let cell_x1 = (cell_x0 + bit_cell_w).min(width);
                let (b, g, r) = if is_set {
                    (0x40, 0xFF, 0x80) // bright green
                } else {
                    (0x38, 0x30, 0x2C) // muted dark
                };
                for y in bit_top..bit_bottom {
                    let row_start = y * stride;
                    for x in cell_x0..cell_x1 {
                        let idx = row_start + x * 4;
                        pixels[idx] = b;
                        pixels[idx + 1] = g;
                        pixels[idx + 2] = r;
                        pixels[idx + 3] = 0xFF;
                    }
                }
            }
        }

        // Top-left 1-second alternating heartbeat block (useful for checking A/V sync & GOP cadence).
        let heartbeat_size = (height / 18).clamp(16, 48);
        let heartbeat_on = (frame_idx / fps).is_multiple_of(2);
        let (hb_b, hb_g, hb_r) = if heartbeat_on {
            (0x55, 0xCC, 0xFF) // warm amber-orange
        } else {
            (0xFF, 0x70, 0x40) // cool blue
        };
        let hb_margin = 16usize.min(width / 8).min(height / 8);
        let hb_y1 = (hb_margin + heartbeat_size).min(height);
        let hb_x1 = (hb_margin + heartbeat_size).min(width);
        for y in hb_margin..hb_y1 {
            let row_start = y * stride;
            for x in hb_margin..hb_x1 {
                let idx = row_start + x * 4;
                pixels[idx] = hb_b;
                pixels[idx + 1] = hb_g;
                pixels[idx + 2] = hb_r;
                pixels[idx + 3] = 0xFF;
            }
        }

        CapturedFrame::from_cpu_bgra(
            timestamp_us,
            self.width,
            self.height,
            stride as u32,
            buf.freeze(),
        )
    }
}

impl CaptureBackend for SyntheticCaptureBackend {
    fn name(&self) -> &str {
        "test-pattern"
    }

    fn start(&mut self, config: &CaptureConfig) -> Result<()> {
        config.validate()?;

        let (w, h) = config
            .resolution
            .resolve(self.source_width, self.source_height);
        self.width = w;
        self.height = h;
        self.fps = config.fps;
        self.sweep_row = Self::build_sweep_row(w);
        self.start_instant = Some(Instant::now());
        self.frame_index = 0;
        self.last_timestamp_us = -1;
        self.running = true;

        tracing::info!(
            backend = self.name(),
            width = self.width,
            height = self.height,
            fps = self.fps,
            realtime_pacing = self.realtime_pacing,
            "started synthetic capture backend"
        );
        Ok(())
    }

    fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>> {
        if !self.running {
            return Err(ClipError::Capture(
                "synthetic capture backend is not running".to_string(),
            ));
        }

        let start = self
            .start_instant
            .ok_or_else(|| ClipError::Capture("synthetic capture missing start clock".into()))?;

        let nominal_us = self
            .frame_index
            .saturating_mul(1_000_000)
            .checked_div(u64::from(self.fps.max(1)))
            .unwrap_or(0);

        let timestamp_us = if self.realtime_pacing {
            let deadline = start + Duration::from_micros(nominal_us);
            let now = Instant::now();
            if now < deadline {
                let remaining = deadline.saturating_duration_since(now);
                if remaining > timeout {
                    if !timeout.is_zero() {
                        thread::sleep(timeout);
                    }
                    return Ok(None);
                }
                if !remaining.is_zero() {
                    thread::sleep(remaining);
                }
            }
            let elapsed_us = Instant::now()
                .saturating_duration_since(start)
                .as_micros()
                .min(i64::MAX as u128) as i64;
            elapsed_us.max(self.last_timestamp_us.saturating_add(1))
        } else {
            let candidate = nominal_us.min(i64::MAX as u64) as i64;
            candidate.max(self.last_timestamp_us.saturating_add(1))
        };

        let frame_idx = self.frame_index;
        self.frame_index = self.frame_index.saturating_add(1);
        self.last_timestamp_us = timestamp_us;

        Ok(Some(self.render_frame(frame_idx, timestamp_us)))
    }

    fn stop(&mut self) -> Result<()> {
        if self.running {
            tracing::info!(
                backend = self.name(),
                frames_emitted = self.frame_index,
                "stopped synthetic capture backend"
            );
        }
        self.running = false;
        self.start_instant = None;
        Ok(())
    }

    fn is_running(&self) -> bool {
        self.running
    }

    fn current_target_name(&self) -> Option<String> {
        if self.running {
            Some(self.target_label.clone())
        } else {
            None
        }
    }
}

/// Smooth 256-step RGB color wheel tuned to balanced saturation for clean test-pattern video.
fn color_wheel_rgb(phase: u8) -> (u8, u8, u8) {
    let region = phase / 85;
    let offset = (phase % 85) * 3;
    let (r, g, b) = match region {
        0 => (255 - offset, offset, 40),
        1 => (40, 255 - offset, offset),
        _ => (offset, 40, 255 - offset),
    };
    // Scale slightly down to keep background pleasant behind bright grid and HUD bars.
    (
        24 + ((u16::from(r) * 165) >> 8) as u8,
        24 + ((u16::from(g) * 165) >> 8) as u8,
        30 + ((u16::from(b) * 165) >> 8) as u8,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use cliprs_common::{CaptureTarget, FramePayload, PixelFormat, ResolutionPreset};

    fn test_config(resolution: ResolutionPreset, fps: u32) -> CaptureConfig {
        CaptureConfig {
            target: CaptureTarget::TestPattern,
            fps,
            resolution,
            capture_cursor: false,
            capture_border: false,
            game_process_allowlist: Vec::new(),
        }
    }

    #[test]
    fn generates_animated_bgra_frames_with_monotonic_timestamps() {
        let mut backend = SyntheticCaptureBackend::new().with_pacing(false);
        let cfg = test_config(
            ResolutionPreset::Custom {
                width: 320,
                height: 180,
            },
            30,
        );

        assert!(!backend.is_running());
        assert!(backend.next_frame(Duration::from_millis(10)).is_err());

        backend.start(&cfg).expect("start synthetic backend");
        assert!(backend.is_running());
        assert_eq!(
            backend.current_target_name().as_deref(),
            Some("TestPattern")
        );

        let f0 = backend
            .next_frame(Duration::from_millis(50))
            .expect("frame 0")
            .expect("some frame 0");
        let f1 = backend
            .next_frame(Duration::from_millis(50))
            .expect("frame 1")
            .expect("some frame 1");
        let f2 = backend
            .next_frame(Duration::from_millis(50))
            .expect("frame 2")
            .expect("some frame 2");

        assert_eq!(f0.width, 320);
        assert_eq!(f0.height, 180);
        assert_eq!(f0.pixel_format(), PixelFormat::Bgra8);
        assert!(f0.timestamp_us < f1.timestamp_us);
        assert!(f1.timestamp_us < f2.timestamp_us);
        assert_eq!(f1.timestamp_us - f0.timestamp_us, 33_333);

        let (d0, d1) = match (&f0.payload, &f1.payload) {
            (
                FramePayload::CpuBgra {
                    stride: s0,
                    data: d0,
                },
                FramePayload::CpuBgra {
                    stride: s1,
                    data: d1,
                },
            ) => {
                assert_eq!(*s0, 320 * 4);
                assert_eq!(*s1, 320 * 4);
                assert_eq!(d0.len(), 320 * 180 * 4);
                assert_eq!(d1.len(), 320 * 180 * 4);
                // Verify alpha channel is opaque across sampled pixels.
                assert_eq!(d0[3], 0xFF);
                assert_eq!(d0[d0.len() - 1], 0xFF);
                (d0, d1)
            }
            #[cfg(target_os = "windows")]
            _ => panic!("expected CpuBgra payload from SyntheticCaptureBackend"),
        };

        // Animated sweep & live frame bar must produce distinct frames.
        assert_ne!(d0, d1);

        backend.stop().expect("stop backend");
        assert!(!backend.is_running());
        assert_eq!(backend.current_target_name(), None);
    }

    #[test]
    fn resolves_standard_presets_from_virtual_1080p_source() {
        let mut backend = SyntheticCaptureBackend::new().with_pacing(false);
        backend
            .start(&test_config(ResolutionPreset::P720, 60))
            .expect("start P720");
        assert_eq!(backend.dimensions(), (1280, 720));

        backend
            .start(&test_config(ResolutionPreset::P1080, 60))
            .expect("start P1080");
        assert_eq!(backend.dimensions(), (1920, 1080));
        backend.stop().expect("stop");
    }

    #[test]
    fn realtime_pacing_respects_short_timeout_and_cadence() {
        let mut backend = SyntheticCaptureBackend::new();
        let cfg = test_config(
            ResolutionPreset::Custom {
                width: 160,
                height: 90,
            },
            30, // ~33.3 ms per frame
        );
        backend.start(&cfg).expect("start paced backend");

        // Frame 0 arrives immediately.
        let first = backend
            .next_frame(Duration::from_millis(5))
            .expect("frame 0 result")
            .expect("frame 0 should be immediate");
        assert!(first.timestamp_us >= 0);

        // Immediately polling with a 1ms timeout should return Ok(None) because ~33ms remain.
        let early = backend
            .next_frame(Duration::from_millis(1))
            .expect("early poll should succeed");
        assert!(early.is_none());

        // Polling with a sufficient timeout yields frame 1 with strictly greater timestamp.
        let second = backend
            .next_frame(Duration::from_millis(100))
            .expect("frame 1 result")
            .expect("frame 1 should arrive within 100ms");
        assert!(second.timestamp_us > first.timestamp_us);
        assert!(second.timestamp_us >= 20_000);

        backend.stop().expect("stop");
    }

    #[test]
    fn restarts_cleanly_and_renders_full_1080p_frame() {
        let mut backend = SyntheticCaptureBackend::new().with_pacing(false);
        let cfg = test_config(ResolutionPreset::P1080, 60);
        backend.start(&cfg).expect("start 1080p");

        let frame = backend
            .next_frame(Duration::from_millis(10))
            .expect("frame")
            .expect("some frame");
        assert_eq!(frame.width, 1920);
        assert_eq!(frame.height, 1080);
        assert_eq!(backend.frames_emitted(), 1);

        backend.stop().expect("stop 1080p");
        backend.start(&cfg).expect("restart 1080p");
        assert_eq!(backend.frames_emitted(), 0);
        let restarted = backend
            .next_frame(Duration::from_millis(10))
            .expect("restarted frame")
            .expect("some restarted frame");
        assert_eq!(restarted.timestamp_us, 0);
        backend.stop().expect("stop after restart");
    }
}
