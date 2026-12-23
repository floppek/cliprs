//! Linux desktop capture via X11 or the Wayland ScreenCast portal.
use crate::{
    detector_logic, CaptureBackend, CaptureConfig, CapturedFrame, CapturedWindowInfo, Result,
    WindowRect,
};
use cliprs_common::{find_ffmpeg, linux_pipe::MediaPipe, ClipError};
use std::{
    path::Path,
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
pub fn is_game_process_alive(pid: u32, _hwnd: isize) -> bool {
    pid != 0 && Path::new(&format!("/proc/{pid}")).exists()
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
    let read_title = |win| -> String {
        for (name, ty) in [
            (b"_NET_WM_NAME".as_slice(), b"UTF8_STRING".as_slice()),
            (b"WM_NAME".as_slice(), b"STRING".as_slice()),
        ] {
            let Some(atom_r) = c
                .intern_atom(true, name)
                .ok()
                .and_then(|ck| ck.reply().ok())
            else {
                continue;
            };
            let Some(ty_r) = c.intern_atom(true, ty).ok().and_then(|ck| ck.reply().ok()) else {
                continue;
            };
            if atom_r.atom == 0 || ty_r.atom == 0 {
                continue;
            }
            if let Some(prop) = c
                .get_property(false, win, atom_r.atom, ty_r.atom, 0, 256)
                .ok()
                .and_then(|ck| ck.reply().ok())
            {
                let text = String::from_utf8_lossy(&prop.value).trim().to_string();
                if !text.is_empty() {
                    return text;
                }
            }
        }
        String::new()
    };
    let is_ewmh_fullscreen = |win| -> bool {
        let Some(state_atom) = c
            .intern_atom(true, b"_NET_WM_STATE")
            .ok()
            .and_then(|ck| ck.reply().ok())
        else {
            return false;
        };
        let Some(fs_atom) = c
            .intern_atom(true, b"_NET_WM_STATE_FULLSCREEN")
            .ok()
            .and_then(|ck| ck.reply().ok())
        else {
            return false;
        };
        if state_atom.atom == 0 || fs_atom.atom == 0 {
            return false;
        }
        c.get_property(false, win, state_atom.atom, AtomEnum::ATOM, 0, 32)
            .ok()
            .and_then(|ck| ck.reply().ok())
            .and_then(|reply| Some(reply.value32()?.any(|atom| atom == fs_atom.atom)))
            .unwrap_or(false)
    };
    let title = read_title(window);
    let fullscreen = is_ewmh_fullscreen(window);
    let exe = std::fs::read_link(format!("/proc/{pid}/exe")).unwrap_or_default();
    let process = exe.file_name().and_then(|s| s.to_str()).unwrap_or(instance);
    let candidates = [process, class_name, instance];
    let allowed = candidates
        .iter()
        .any(|n| crate::is_process_allowlisted(n, allowlist));
    let exe_str = exe.to_string_lossy();
    let known = candidates.iter().any(|n| {
        detector_logic::known_game_process(n)
            || detector_logic::is_known_game_window(n, class_name, &title, &exe_str)
            || n.starts_with("steam_app_")
            || matches!(
                n.to_ascii_lowercase().as_str(),
                "minecraft" | "hl2_linux" | "dota2" | "cs2" | "steam_appid"
            )
    });
    let excluded_app = candidates
        .iter()
        .any(|n| detector_logic::is_launcher(n) || detector_logic::is_non_game_desktop_app(n));
    if !allowed && (excluded_app || !(known || fullscreen)) {
        return None;
    }
    let tag_fallback = if class_name.is_empty() || class_name.starts_with("steam_app_") {
        process
    } else {
        class_name
    };
    Some(CapturedWindowInfo {
        hwnd: window as isize,
        pid,
        title: if title.is_empty() {
            tag_fallback.into()
        } else {
            title.clone()
        },
        class_name: class_name.into(),
        process_name: process.into(),
        game_tag: crate::format_game_tag(&title, tag_fallback),
        rect: WindowRect::default(),
        is_fullscreen: fullscreen,
        is_borderless: false,
        is_allowlisted: allowed,
    })
}

#[derive(Default)]
pub struct LinuxCapture {
    portal: bool,
    source: Option<MediaPipe>,
    started: Option<Instant>,
    last_timestamp_us: i64,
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
            let python = if Path::new("/usr/bin/python3").is_file() {
                "/usr/bin/python3"
            } else {
                "python3"
            };
            let mut command = Command::new(python);
            cliprs_common::force_english_locale(&mut command);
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
            self.last_timestamp_us = -1;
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
        cliprs_common::force_english_locale(&mut cmd);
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
            &format!(
                "scale={width}:{height}:force_original_aspect_ratio=decrease:force_divisible_by=2:flags=fast_bilinear,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2:color=black"
            ),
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
        self.last_timestamp_us = -1;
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
            let raw_ts = start.elapsed().as_micros() as i64;
            let ts = raw_ts.max(self.last_timestamp_us.saturating_add(1));
            self.last_timestamp_us = ts;
            CapturedFrame::from_cpu_bgra(ts, self.width, self.height, self.width * 4, data.into())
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
