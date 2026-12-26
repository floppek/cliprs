use super::{detect_active_game, dxgi::Desktop, isolated::Worker, D3D11CaptureDevice};
use cliprs_common::{
    CaptureBackend, CaptureConfig, CaptureTarget, CapturedFrame, ClipError, Result,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

// After a worker failure avoid relaunching the broken capture service on each game change.
static SKIP_WGC: AtomicBool = AtomicBool::new(false);

enum Source {
    Wgc(Worker),
    Desktop(Desktop),
}

pub(crate) struct WindowsCapture {
    gpu: D3D11CaptureDevice,
    config: CaptureConfig,
    source: Option<Source>,
    start: Instant,
    last_us: i64,
}

impl WindowsCapture {
    pub fn new(gpu: D3D11CaptureDevice) -> Self {
        Self {
            gpu,
            config: CaptureConfig::default(),
            source: None,
            start: Instant::now(),
            last_us: -1,
        }
    }

    fn fallback(&mut self, error: ClipError, disable_wgc: bool) -> Result<()> {
        tracing::warn!(%error, disable_wgc, "WGC unavailable; trying DXGI Desktop Duplication");
        self.source = None;
        let desktop = Desktop::start(&self.gpu, &self.config)
            .map_err(|e| ClipError::Capture(format!("WGC: {error}; DXGI: {e}")))?;
        if disable_wgc {
            SKIP_WGC.store(true, Ordering::Relaxed);
        }
        self.source = Some(Source::Desktop(desktop));
        Ok(())
    }
}

impl CaptureBackend for WindowsCapture {
    fn queue_drops(&self) -> Option<u64> {
        match &self.source {
            Some(Source::Wgc(worker)) => Some(worker.queue_drops),
            _ => None,
        }
    }

    fn name(&self) -> &str {
        match self.source {
            Some(Source::Desktop(_)) => "dxgi-desktop-duplication",
            _ => "wgc-d3d11",
        }
    }
    fn start(&mut self, c: &CaptureConfig) -> Result<()> {
        c.validate()?;
        self.stop()?;
        self.config = c.clone();
        if c.target == CaptureTarget::AutoGame {
            self.config.target = detect_active_game(&c.game_process_allowlist)
                .map(|g| CaptureTarget::WindowHwnd(g.hwnd))
                .unwrap_or(CaptureTarget::PrimaryMonitor);
        }
        self.start = Instant::now();
        self.last_us = -1;
        if SKIP_WGC.load(Ordering::Relaxed)
            || std::env::var_os("CLIPRS_FORCE_DXGI").as_deref() == Some(std::ffi::OsStr::new("1"))
        {
            self.source = Some(Source::Desktop(Desktop::start(&self.gpu, &self.config)?));
            return Ok(());
        }
        match Worker::start(&self.config) {
            Ok(worker) => {
                self.source = Some(Source::Wgc(worker));
                Ok(())
            }
            Err(err) => {
                let disable_wgc = err.is_permanent();
                self.fallback(err.into_clip_error(), disable_wgc)
            }
        }
    }
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>> {
        let mut frame = match &mut self.source {
            Some(Source::Wgc(w)) => match w.next(&self.gpu, timeout) {
                Ok(None) if self.last_us < 0 && self.start.elapsed() > Duration::from_secs(8) => {
                    self.fallback(
                        ClipError::Capture("WGC did not deliver a first frame".into()),
                        false,
                    )?;
                    return Ok(None);
                }
                Ok(frame) => {
                    if let Some(f) = &frame {
                        self.last_us = f.timestamp_us;
                        self.start = Instant::now();
                    }
                    return Ok(frame);
                }
                Err(err) => {
                    let disable_wgc = err.is_permanent();
                    self.fallback(err.into_clip_error(), disable_wgc)?;
                    return Ok(None);
                }
            },
            Some(Source::Desktop(d)) => match d.next(&self.gpu, timeout) {
                Err(ClipError::Windows(e))
                    if e.code() == windows::Win32::Graphics::Dxgi::DXGI_ERROR_ACCESS_LOST =>
                {
                    // A fullscreen mode change invalidates the duplication interface.
                    self.source = None;
                    self.source = Some(Source::Desktop(Desktop::start(&self.gpu, &self.config)?));
                    return Ok(None);
                }
                result => result?,
            },
            None => return Err(ClipError::Capture("capture stopped".into())),
        };
        if let Some(f) = &mut frame {
            self.last_us = self.last_us.max(0) + (self.start.elapsed().as_micros() as i64).max(1);
            self.start = Instant::now();
            f.timestamp_us = self.last_us;
        }
        Ok(frame)
    }
    fn stop(&mut self) -> Result<()> {
        self.source = None;
        Ok(())
    }
    fn is_running(&self) -> bool {
        self.source.is_some()
    }
    fn current_target_name(&self) -> Option<String> {
        match &self.source {
            Some(Source::Wgc(w)) => w.label.clone(),
            Some(Source::Desktop(d)) => Some(d.label.clone()),
            None => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(c: &mut WindowsCapture) -> CapturedFrame {
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            if let Some(frame) = c.next_frame(Duration::from_millis(50)).unwrap() {
                assert!(frame.width > 0 && frame.height > 0);
                return frame;
            }
        }
        panic!("no frame from {}", c.name())
    }

    #[test]
    fn worker_error_classification_scopes_skip_wgc() {
        use super::super::isolated::WorkerError;

        let session = WorkerError::Session(ClipError::Capture("bad hwnd".into()));
        assert!(!session.is_permanent());
        assert!(matches!(session.into_clip_error(), ClipError::Capture(_)));

        let permanent = WorkerError::Permanent(ClipError::Capture("worker crashed".into()));
        assert!(permanent.is_permanent());
        assert!(matches!(permanent.into_clip_error(), ClipError::Capture(_)));
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop and CLIPRS_TEST_EXE pointing at cliprs.exe"]
    fn worker_crash_keeps_capture_alive() {
        let mut c = WindowsCapture::new(D3D11CaptureDevice::new().unwrap());
        let config = CaptureConfig {
            target: CaptureTarget::PrimaryMonitor,
            ..Default::default()
        };
        c.start(&config).unwrap();
        let before = frame(&mut c);
        let Some(Source::Wgc(w)) = &mut c.source else {
            panic!("expected live WGC")
        };
        w.simulate_crash();
        let after = frame(&mut c);
        assert_eq!(c.name(), "dxgi-desktop-duplication");
        assert!(after.timestamp_us > before.timestamp_us);
        assert_eq!((before.width, before.height), (after.width, after.height));
        assert!(frame(&mut c).timestamp_us > after.timestamp_us);
        c.stop().unwrap();
        c.start(&config).unwrap();
        assert_eq!(c.name(), "dxgi-desktop-duplication");
        c.stop().unwrap();
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop; run without CLIPRS_TEST_EXE to simulate startup failure"]
    fn worker_startup_failure_uses_dxgi() {
        // The Rust test harness rejects the private worker flag and exits.
        let mut c = WindowsCapture::new(D3D11CaptureDevice::new().unwrap());
        c.start(&CaptureConfig {
            target: CaptureTarget::PrimaryMonitor,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(c.name(), "dxgi-desktop-duplication");
        frame(&mut c);
        c.stop().unwrap();
        assert!(c
            .start(&CaptureConfig {
                target: CaptureTarget::WindowHwnd(0),
                ..Default::default()
            })
            .is_err());
        assert!(!c.is_running());
    }
}
