//! Desktop Duplication uses the encoder's D3D11 device. A window target
//! must remain in the foreground; never widen a failed crop to the desktop.
use super::{detector::*, D3D11CaptureDevice};
use cliprs_common::{
    CaptureConfig, CaptureTarget, CapturedFrame, ClipError, D3D11TextureHandle, FramePayload,
    Result,
};
use std::time::{Duration, Instant};
use windows::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::{
        Direct3D11::D3D11_BOX,
        Dxgi::*,
        Gdi::{ClientToScreen, HMONITOR},
    },
    UI::WindowsAndMessaging::{GetClientRect, GetForegroundWindow, IsIconic, IsWindow},
};
use windows_core::Interface;

pub(super) struct Desktop {
    duplication: IDXGIOutputDuplication,
    monitor: isize,
    bounds: RECT,
    window: Option<isize>,
    pub label: String,
    interval: Duration,
    due: Instant,
    last: Option<CapturedFrame>,
}

fn crop(r: RECT, display: RECT) -> Option<D3D11_BOX> {
    let left = r.left.max(display.left);
    let top = r.top.max(display.top);
    let right = r.right.min(display.right);
    let bottom = r.bottom.min(display.bottom);
    if right <= left || bottom <= top {
        return None;
    }
    Some(D3D11_BOX {
        left: (left - display.left) as u32,
        top: (top - display.top) as u32,
        right: (right - display.left) as u32,
        bottom: (bottom - display.top) as u32,
        front: 0,
        back: 1,
    })
}

impl Desktop {
    pub fn start(gpu: &D3D11CaptureDevice, c: &CaptureConfig) -> Result<Self> {
        let (monitor, window) = match c.target {
            CaptureTarget::PrimaryMonitor => (primary_monitor()?, None),
            CaptureTarget::MonitorIndex(i) => (monitor_by_index(i)?.0, None),
            CaptureTarget::WindowHwnd(raw) => {
                let hwnd = HWND(raw as *mut _);
                (
                    monitor_for_window(hwnd)
                        .ok_or_else(|| ClipError::Capture("target window closed".into()))?,
                    Some(raw),
                )
            }
            _ => return Err(ClipError::Capture("unresolved DXGI target".into())),
        };
        let label = window
            .and_then(|raw| inspect_window(HWND(raw as *mut _), &c.game_process_allowlist))
            .map(|(info, _)| info.game_tag)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| monitor_label(monitor));
        let (duplication, bounds) = Self::open_output(gpu, monitor)?;
        tracing::info!(target = %label, window = ?window, fps = c.fps, "started DXGI Desktop Duplication session");
        Ok(Self {
            duplication,
            monitor: monitor.0 as isize,
            bounds,
            window,
            label,
            interval: Duration::from_secs_f64(1.0 / c.fps as f64),
            due: Instant::now(),
            last: None,
        })
    }

    fn open_output(
        gpu: &D3D11CaptureDevice,
        monitor: HMONITOR,
    ) -> Result<(IDXGIOutputDuplication, RECT)> {
        let adapter = unsafe { gpu.device().cast::<IDXGIDevice>()?.GetAdapter()? };
        for i in 0.. {
            let output = match unsafe { adapter.EnumOutputs(i) } {
                Ok(o) => o,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => return Err(e.into()),
            };
            let desc = unsafe { output.GetDesc()? };
            if desc.Monitor != monitor || !desc.AttachedToDesktop.as_bool() {
                continue;
            }
            if desc.Rotation != Common::DXGI_MODE_ROTATION_IDENTITY {
                return Err(ClipError::Capture(
                    "DXGI rotated display unsupported".into(),
                ));
            }
            let duplication = unsafe {
                output
                    .cast::<IDXGIOutput1>()?
                    .DuplicateOutput(gpu.device())?
            };
            return Ok((duplication, desc.DesktopCoordinates));
        }
        Err(ClipError::Capture(
            "DXGI display unavailable on capture adapter".into(),
        ))
    }

    fn window_region(&self, foreground: &impl Fn() -> HWND) -> Result<Option<(HMONITOR, RECT)>> {
        let Some(raw) = self.window else {
            return Ok(None);
        };
        let hwnd = HWND(raw as *mut _);
        unsafe {
            if !IsWindow(Some(hwnd)).as_bool() {
                return Err(ClipError::Capture("target window closed".into()));
            }
            if foreground() != hwnd || IsIconic(hwnd).as_bool() {
                return Ok(None);
            }
            let mut rect = RECT::default();
            GetClientRect(hwnd, &mut rect)?;
            let mut origin = POINT::default();
            ClientToScreen(hwnd, &mut origin).ok()?;
            rect.left += origin.x;
            rect.top += origin.y;
            rect.right += origin.x;
            rect.bottom += origin.y;
            let monitor = monitor_for_window(hwnd)
                .ok_or_else(|| ClipError::Capture("target window closed".into()))?;
            Ok(Some((monitor, rect)))
        }
    }

    pub fn next(
        &mut self,
        gpu: &D3D11CaptureDevice,
        timeout: Duration,
    ) -> Result<Option<CapturedFrame>> {
        self.next_with_focus(gpu, timeout, || unsafe { GetForegroundWindow() })
    }

    fn next_with_focus(
        &mut self,
        gpu: &D3D11CaptureDevice,
        timeout: Duration,
        foreground: impl Fn() -> HWND,
    ) -> Result<Option<CapturedFrame>> {
        let start = Instant::now();
        let delay = self.due.saturating_duration_since(start);
        if !delay.is_zero() {
            std::thread::sleep(delay.min(timeout));
        }
        if Instant::now() < self.due {
            return Ok(None);
        }
        let now = Instant::now();
        self.due += self.interval;
        if self.due <= now {
            self.due = now + self.interval
        }
        let region = if self.window.is_some() {
            let Some((monitor, rect)) = self.window_region(&foreground)? else {
                self.last = None;
                return Ok(None);
            };
            // A duplication interface belongs to one output for its entire lifetime.
            // Follow the same HWND even when no new game-detection event is emitted.
            if monitor.0 as isize != self.monitor {
                self.last = None;
                let (duplication, bounds) = Self::open_output(gpu, monitor)?;
                self.duplication = duplication;
                self.bounds = bounds;
                self.monitor = monitor.0 as isize;
                tracing::info!(window = ?self.window, display = %monitor_label(monitor), "DXGI followed game to another display");
            }
            if crop(rect, self.bounds).is_none() {
                self.last = None;
                return Ok(None);
            }
            Some((monitor, rect))
        } else {
            None
        };
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        let wait = if self.last.is_some() {
            0
        } else {
            timeout.saturating_sub(start.elapsed()).as_millis().min(100) as u32
        };
        match unsafe {
            self.duplication
                .AcquireNextFrame(wait, &mut info, &mut resource)
        } {
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                if region != self.window_region(&foreground)? {
                    self.last = None;
                }
                return Ok(self.last.clone());
            }
            Err(e) => return Err(e.into()),
            Ok(()) => {}
        }
        // Always release a successfully acquired frame, including on copy errors.
        let copied = (|| -> Result<Option<CapturedFrame>> {
            // Don't use the old desktop pixels if the window moved or lost focus
            // while AcquireNextFrame was waiting.
            if region != self.window_region(&foreground)? {
                return Ok(None);
            }
            let region = region.and_then(|(_, rect)| crop(rect, self.bounds));
            let src = resource
                .ok_or_else(|| ClipError::Capture("missing DXGI surface".into()))?
                .cast()?;
            let (tex, width, height) = gpu.copy_region(&src, region)?;
            Ok(Some(CapturedFrame {
                timestamp_us: 0,
                width,
                height,
                payload: FramePayload::D3D11Texture(D3D11TextureHandle::new(tex)),
            }))
        })();
        unsafe {
            self.duplication.ReleaseFrame()?;
        }
        self.last = copied?;
        Ok(self.last.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires two displays on the same GPU and an interactive desktop"]
    fn follows_window_between_displays() -> Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, MoveWindow, WS_EX_NOACTIVATE, WS_POPUP, WS_VISIBLE,
        };
        use windows_core::w;

        struct TestWindow(HWND);
        impl Drop for TestWindow {
            fn drop(&mut self) {
                unsafe {
                    let _ = DestroyWindow(self.0);
                }
            }
        }

        let monitors = enumerate_monitors();
        assert!(monitors.len() >= 2);
        let gpu = D3D11CaptureDevice::new()?;
        let window = TestWindow(unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!("Cliprs DXGI test"),
                WS_VISIBLE | WS_POPUP,
                60,
                60,
                300,
                160,
                None,
                None,
                None,
                None,
            )?
        });
        let hwnd = window.0;
        let config = CaptureConfig {
            target: CaptureTarget::WindowHwnd(hwnd.0 as isize),
            ..Default::default()
        };
        let mut session = Desktop::start(&gpu, &config)?;
        for index in [0, 1, 0] {
            let m = &monitors[index];
            let width = 300 + index as i32 * 100;
            unsafe {
                MoveWindow(
                    window.0,
                    m.rect.left + 60,
                    m.rect.top + 60,
                    width,
                    160,
                    true,
                )?;
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                // Simulate focus without taking it away from the user's application.
                if let Some(frame) =
                    session.next_with_focus(&gpu, Duration::from_millis(50), || hwnd)?
                {
                    assert_eq!(session.monitor, m.handle);
                    assert_eq!((frame.width, frame.height), (width as u32, 160));
                    break;
                }
                assert!(Instant::now() < deadline, "no frame on display {index}");
            }
        }
        assert!(session
            .next_with_focus(&gpu, Duration::from_millis(50), HWND::default)?
            .is_none());
        assert!(session.last.is_none());
        Ok(())
    }

    #[test]
    fn clips_window_on_left_monitor_without_wrapping() {
        let display = RECT {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
        };
        let r = RECT {
            left: -1500,
            top: -5,
            right: 200,
            bottom: 550,
        };
        let b = crop(r, display).unwrap();
        assert_eq!((b.left, b.top, b.right, b.bottom), (420, 0, 1920, 550));
        assert!(crop(RECT { left: 1, ..r }, display).is_none());
    }
}
