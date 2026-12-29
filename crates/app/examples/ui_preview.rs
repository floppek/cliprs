//! Capture real rendered UI preview screenshots into `docs/screenshots/` using synthetic clips
//! in a temporary directory (never touching user clips or config).
//!
//! Run with: `cargo run -p cliprs --example ui_preview`

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use cliprs::ui::{ActiveTab, CliprsApp};
use cliprs::{generate_tray_icon_rgba, AppConfig};
use cliprs_common::CaptureTarget;
use egui::{IconData, ScreenshotCallback, ViewportBuilder, ViewportCommand};
use image::{ColorType, RgbaImage};

fn generate_demo_clip(ffmpeg: &Path, path: &Path, video_src: &str, freq_hz: u32) {
    let status = Command::new(ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            video_src,
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency={freq_hz}:sample_rate=48000:duration=6"),
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            "128k",
            "-shortest",
            "-movflags",
            "+faststart",
        ])
        .arg(path)
        .status()
        .expect("run ffmpeg to generate synthetic preview clip");
    assert!(
        status.success(),
        "ffmpeg failed generating {}",
        path.display()
    );
}

fn save_color_image(path: &Path, img: &egui::ColorImage) {
    let w = img.width() as u32;
    let h = img.height() as u32;
    let mut raw = Vec::with_capacity((w * h * 4) as usize);
    for p in img.pixels() {
        raw.extend_from_slice(&p.to_array());
    }
    let rgba = RgbaImage::from_raw(w, h, raw).expect("valid RGBA image dimensions");
    rgba.save_with_format(path, image::ImageFormat::Png)
        .or_else(|_| image::save_buffer(path, &rgba, w, h, ColorType::Rgba8))
        .expect("save screenshot PNG");
    println!("Saved {} ({w}x{h})", path.display());
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    WaitLibrary,
    CaptureLibrary,
    WaitEditor,
    CaptureEditor,
    WaitSettings,
    CaptureSettings,
    Done,
}

struct PreviewApp {
    inner: CliprsApp,
    out_dir: PathBuf,
    temp_dir: PathBuf,
    stage: Stage,
    stage_started: Instant,
    pending_rx: Option<mpsc::Receiver<Arc<egui::ColorImage>>>,
}

impl PreviewApp {
    fn request_screenshot(&mut self, ctx: &egui::Context) {
        let (tx, rx) = mpsc::channel();
        let repaint_ctx = ctx.clone();
        ctx.send_viewport_cmd(ViewportCommand::Screenshot(ScreenshotCallback::new(
            move |img| {
                let _ = tx.send(img);
                repaint_ctx.request_repaint();
            },
        )));
        self.pending_rx = Some(rx);
    }

    fn poll_screenshot(&mut self) -> Option<Arc<egui::ColorImage>> {
        let rx = self.pending_rx.as_ref()?;
        match rx.try_recv() {
            Ok(img) => {
                self.pending_rx = None;
                Some(img)
            }
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.pending_rx = None;
                None
            }
        }
    }
}

impl eframe::App for PreviewApp {
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.inner.logic(ctx, frame);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        self.inner.ui(ui, frame);
        let ctx = ui.ctx().clone();
        ctx.request_repaint_after(Duration::from_millis(50));

        let elapsed = self.stage_started.elapsed();
        match self.stage {
            Stage::WaitLibrary => {
                let ready =
                    self.inner.library().clip_count() >= 3
                        && self.inner.library().clips().iter().all(|c| {
                            c.thumbnail_state != cliprs::ui::library::ThumbnailState::Pending
                        });
                if (ready && elapsed >= Duration::from_millis(1500))
                    || elapsed >= Duration::from_secs(10)
                {
                    self.stage = Stage::CaptureLibrary;
                    self.stage_started = Instant::now();
                    self.request_screenshot(&ctx);
                }
            }
            Stage::CaptureLibrary => {
                if let Some(img) = self.poll_screenshot() {
                    save_color_image(&self.out_dir.join("library.png"), &img);
                    if let Some(first) = self.inner.library().latest_clip().cloned() {
                        self.inner.open_clip_in_editor(first, &ctx);
                        self.stage = Stage::WaitEditor;
                    } else {
                        self.inner.set_active_tab(ActiveTab::Settings);
                        self.stage = Stage::WaitSettings;
                    }
                    self.stage_started = Instant::now();
                } else if elapsed >= Duration::from_secs(5) {
                    eprintln!("Timed out capturing library.png");
                    self.stage = Stage::Done;
                }
            }
            Stage::WaitEditor => {
                if elapsed >= Duration::from_millis(1500) {
                    self.stage = Stage::CaptureEditor;
                    self.stage_started = Instant::now();
                    self.request_screenshot(&ctx);
                }
            }
            Stage::CaptureEditor => {
                if let Some(img) = self.poll_screenshot() {
                    save_color_image(&self.out_dir.join("editor.png"), &img);
                    self.inner.set_active_tab(ActiveTab::Settings);
                    self.stage = Stage::WaitSettings;
                    self.stage_started = Instant::now();
                } else if elapsed >= Duration::from_secs(5) {
                    eprintln!("Timed out capturing editor.png");
                    self.stage = Stage::Done;
                }
            }
            Stage::WaitSettings => {
                if elapsed >= Duration::from_millis(500) {
                    self.stage = Stage::CaptureSettings;
                    self.stage_started = Instant::now();
                    self.request_screenshot(&ctx);
                }
            }
            Stage::CaptureSettings => {
                if let Some(img) = self.poll_screenshot() {
                    save_color_image(&self.out_dir.join("settings.png"), &img);
                    self.stage = Stage::Done;
                } else if elapsed >= Duration::from_secs(5) {
                    eprintln!("Timed out capturing settings.png");
                    self.stage = Stage::Done;
                }
            }
            Stage::Done => {
                let _ = fs::remove_dir_all(&self.temp_dir);
                ctx.send_viewport_cmd(ViewportCommand::Close);
            }
        }
    }

    fn on_exit(&mut self) {
        self.inner.on_exit();
        let _ = fs::remove_dir_all(&self.temp_dir);
    }
}

fn main() {
    let ffmpeg = cliprs_common::find_ffmpeg().expect("ffmpeg required for ui_preview example");
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root");
    let out_dir = root.join("docs/screenshots");
    fs::create_dir_all(&out_dir).expect("create docs/screenshots");

    let temp_dir = std::env::temp_dir().join(format!("cliprs_ui_preview_{}", std::process::id()));
    let clips_dir = temp_dir.join("clips");
    fs::create_dir_all(&clips_dir).expect("create temp clips dir");

    generate_demo_clip(
        &ffmpeg,
        &clips_dir.join("2026-12-20_21-15-00_Counter-Strike_2.mp4"),
        "testsrc2=size=1280x720:rate=30:duration=6",
        440,
    );
    generate_demo_clip(
        &ffmpeg,
        &clips_dir.join("2026-12-21_18-42-10_Minecraft.mp4"),
        "mandelbrot=size=1280x720:rate=30,trim=duration=6",
        523,
    );
    generate_demo_clip(
        &ffmpeg,
        &clips_dir.join("2026-12-22_14-08-33_VALORANT.mp4"),
        "smptebars=size=1280x720:rate=30:duration=6",
        659,
    );

    let config_path = temp_dir.join("config.toml");
    let mut config = AppConfig {
        output_dir: clips_dir,
        ..AppConfig::default()
    };
    config.capture.target = CaptureTarget::TestPattern;
    config.close_to_tray = false;
    config.audio.microphone.enabled = false;
    config.audio.voice_chat.enabled = false;
    // Use obscure bindings so a running cliprs instance does not trigger shortcut-conflict toasts.
    config.hotkeys.save_clip = "Ctrl+Alt+Shift+F12".to_string();
    config.hotkeys.toggle_recording = String::new();
    config.hotkeys.toggle_mic_mute = String::new();
    config.hotkeys.open_library = String::new();
    config.save(&config_path).expect("save temp preview config");

    let (icon_rgba, icon_w, icon_h) = generate_tray_icon_rgba(64, true);
    let viewport = ViewportBuilder::default()
        .with_title("cliprs")
        .with_inner_size([1280.0, 800.0])
        .with_min_inner_size([940.0, 620.0])
        .with_icon(Arc::new(IconData {
            rgba: icon_rgba,
            width: icon_w,
            height: icon_h,
        }));

    let native_options = eframe::NativeOptions {
        viewport,
        centered: true,
        ..Default::default()
    };

    eframe::run_native(
        "cliprs-preview",
        native_options,
        Box::new(move |cc| {
            let mut inner = CliprsApp::new(cc, config, config_path);
            inner.set_active_tab(ActiveTab::Library);
            Ok(Box::new(PreviewApp {
                inner,
                out_dir,
                temp_dir,
                stage: Stage::WaitLibrary,
                stage_started: Instant::now(),
                pending_rx: None,
            }))
        }),
    )
    .expect("run ui_preview");
}
