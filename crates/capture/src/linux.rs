//! Linux desktop capture via X11 or the Wayland ScreenCast portal.
use crate::{
    detector_logic, CaptureBackend, CaptureConfig, CapturedFrame, CapturedWindowInfo, Result,
    WindowRect,
};
use cliprs_common::{find_ffmpeg, linux_pipe::MediaPipe, ClipError};
use std::{
    process::Command,
    time::{Duration, Instant},
};
use x11rb::{
    connection::Connection,
    protocol::xproto::{AtomEnum, ConnectionExt},
};

pub fn x11_session() -> bool {
    std::env::var_os("DISPLAY").is_some()
        && std::env::var("XDG_SESSION_TYPE").map_or_else(
            |_| std::env::var_os("WAYLAND_DISPLAY").is_none(),
            |s| s != "wayland",
        )
}
pub fn detect(allowlist: &[String]) -> Option<CapturedWindowInfo> {
    if !x11_session() {
        return None;
    }
    let (c, screen) = x11rb::connect(None).ok()?;
    let root = c.setup().roots.get(screen)?.root;
    let scalar = |window, name: &[u8], ty: AtomEnum| {
        let atom = c.intern_atom(true, name).ok()?.reply().ok()?.atom;
        let prop = c
            .get_property(false, window, atom, ty, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        let value = prop.value32()?.next();
        value
    };
    let window = scalar(root, b"_NET_ACTIVE_WINDOW", AtomEnum::WINDOW)?;
    if window == 0 || window == root {
        return None;
    }
    let pid = scalar(window, b"_NET_WM_PID", AtomEnum::CARDINAL).unwrap_or(0);
    let class = c
        .get_property(false, window, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)
        .ok()?
        .reply()
        .ok()?
        .value;
    let names = String::from_utf8_lossy(&class);
    let mut fields = names.split('\0');
    let instance = fields.next()?;
    let class_name = fields.next().unwrap_or(instance);
    let exe = std::fs::read_link(format!("/proc/{pid}/exe")).unwrap_or_default();
    let process = exe.file_name().and_then(|s| s.to_str()).unwrap_or(instance);
    let candidates = [process, class_name, instance];
    let allowed = candidates
        .iter()
        .any(|n| crate::is_process_allowlisted(n, allowlist));
    let known = candidates.iter().any(|n| {
        detector_logic::known_game_process(n)
            || n.starts_with("steam_app_")
            || matches!(
                n.to_ascii_lowercase().as_str(),
                "minecraft" | "hl2_linux" | "dota2" | "cs2" | "steam_appid"
            )
    });
    if !allowed
        && (candidates.iter().any(|n| detector_logic::is_launcher(n))
            || !(known || exe.to_string_lossy().contains("/steamapps/common/")))
    {
        return None;
    }
    let tag = if class_name.is_empty() || class_name.starts_with("steam_app_") {
        process
    } else {
        class_name
    };
    Some(CapturedWindowInfo {
        hwnd: window as isize,
        pid,
        title: tag.into(),
        class_name: class_name.into(),
        process_name: process.into(),
        game_tag: crate::format_game_tag("", tag),
        rect: WindowRect::default(),
        is_fullscreen: false,
        is_borderless: false,
        is_allowlisted: allowed,
    })
}

#[derive(Default)]
pub struct LinuxCapture {
    portal: bool,
    source: Option<MediaPipe>,
    started: Option<Instant>,
    width: u32,
    height: u32,
}
impl CaptureBackend for LinuxCapture {
    fn name(&self) -> &str {
        if self.portal {
            "wayland-pipewire"
        } else {
            "ffmpeg-x11grab"
        }
    }
    fn start(&mut self, cfg: &CaptureConfig) -> Result<()> {
        self.portal = cliprs_common::config::wayland_session();
        if self.portal {
            let (w, h) = match cfg.resolution {
                crate::ResolutionPreset::Source => (0, 0),
                preset => preset.resolve(1920, 1080),
            };
            let mut command = Command::new("/usr/bin/python3");
            command.args([
                "-I",
                "-c",
                include_str!("wayland.py"),
                if cfg.target == crate::CaptureTarget::AutoGame {
                    "1"
                } else {
                    "0"
                },
                if cfg.capture_cursor { "1" } else { "0" },
                &w.to_string(),
                &h.to_string(),
                &cfg.fps.to_string(),
            ]);
            self.source = Some(MediaPipe::portal(&mut command)?);
            self.started = Some(Instant::now());
            self.width = 0;
            return Ok(());
        }
        if !x11_session() {
            return Err(ClipError::Capture(
                "Select an X11 / Xorg session to record the desktop.".into(),
            ));
        }
        let (c, i) = x11rb::connect(None).map_err(|e| ClipError::Capture(e.to_string()))?;
        let screen = &c.setup().roots[i];
        let (w, h) = (screen.width_in_pixels, screen.height_in_pixels);
        let (width, height) = cfg.resolution.resolve(w.into(), h.into());
        let display =
            std::env::var("DISPLAY").map_err(|_| ClipError::Capture("No X11 display".into()))?;
        let mut cmd = Command::new(
            find_ffmpeg()
                .ok_or_else(|| ClipError::Capture("Install FFmpeg with x11grab support".into()))?,
        );
        cmd.args([
            "-nostdin",
            "-loglevel",
            "error",
            "-f",
            "x11grab",
            "-video_size",
            &format!("{w}x{h}"),
            "-framerate",
            &cfg.fps.to_string(),
            "-draw_mouse",
            if cfg.capture_cursor { "1" } else { "0" },
            "-i",
            &display,
            "-vf",
            &format!("scale={width}:{height}:flags=fast_bilinear"),
            "-pix_fmt",
            "bgra",
            "-f",
            "rawvideo",
            "pipe:1",
        ]);
        self.source = Some(MediaPipe::spawn(
            &mut cmd,
            width as usize * height as usize * 4,
            2,
        )?);
        self.width = width;
        self.height = height;
        self.started = Some(Instant::now());
        Ok(())
    }
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>> {
        let (Some(pipe), Some(start)) = (&mut self.source, self.started) else {
            return Ok(None);
        };
        let frame = pipe.read(timeout)?;
        if self.portal && self.width == 0 && frame.is_some() {
            (self.width, self.height) = pipe
                .dimensions()
                .ok_or_else(|| ClipError::Capture("Missing portal stream dimensions".into()))?;
        }
        Ok(frame.map(|data| {
            CapturedFrame::from_cpu_bgra(
                start.elapsed().as_micros() as i64,
                self.width,
                self.height,
                self.width * 4,
                data.into(),
            )
        }))
    }
    fn is_running(&self) -> bool {
        self.source.is_some()
    }
    fn stop(&mut self) -> Result<()> {
        self.source = None;
        self.started = None;
        Ok(())
    }
    fn current_target_name(&self) -> Option<String> {
        Some(
            if self.portal {
                "Wayland"
            } else {
                "X11 desktop"
            }
            .into(),
        )
    }
}
