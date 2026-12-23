# cliprs

**A lightweight, zero-login, zero-telemetry native Rust game clipper and instant-replay recorder (`v0.3.1`).**

`cliprs` is an open-source alternative to Medal.tv and Outplayed built in Rust with a native `egui`/`eframe` interface — no Electron, no WebView, no mandatory cloud account, no ads, and **zero disk writes while buffering**.

---

## UI Preview

Real screenshots captured from the desktop UI via `cargo run -p cliprs --example ui_preview` using synthetic test clips:

| Clip Library | Clip Editor & Trimmer | Settings |
| --- | --- | --- |
| ![cliprs Library view](docs/screenshots/library.png) | ![cliprs Editor view](docs/screenshots/editor.png) | ![cliprs Settings view](docs/screenshots/settings.png) |

---

## Supported Platforms & Verification Status

| Platform | Video & Audio Stack | Current Verification Status |
| --- | --- | --- |
| **macOS** (13+, Apple Silicon / Intel) | **ScreenCaptureKit** (`SCStream` video + system audio) with **AVFoundation** fallback; **VideoToolbox** / `libx264` encoding via FFmpeg; CoreAudio microphone (`cpal`) + pure-Rust RNNoise; `.app` bundle & `--local` signing | Full workspace test suite passes on Apple Silicon (`v0.3.1`), `cliprs-v0.3.1-macos-arm64.dmg` built with ad-hoc signing (`org.cliprs.app`). Live Screen Recording capture & real games require user-granted TCC permission and manual testing. |
| **Windows 10 / 11** (`x86_64-pc-windows-msvc`) | **Windows Graphics Capture (WGC)** per-window/monitor capture + D3D11 zero-copy GPU scaling (`BGRA → NV12`); Media Foundation hardware MFT (**NVENC / AMF / QuickSync**, H.264 / HEVC / AV1); WASAPI loopback + microphone + Track 3 per-process Voice Chat loopback; Opus via `ffmpeg` for AV1 WebM; click-through corner HUD overlay | **Runtime-tested on Windows 11 Build 26300** (RTX 3070 + Intel UHD 770): full workspace suite passes, zero-FFmpeg MP4 capture/trim/compress verified, live H.264 zero-copy 60 fps (`0` drops) and AV1 WebM + multi-track Opus verified. |
| **Linux x64** (**X11 & Wayland**) | **X11**: `ffmpeg x11grab` + EWMH fullscreen/process/title game detection. **Wayland**: `xdg-desktop-portal` ScreenCast + PipeWire + GStreamer (via Python 3 / PyGObject). Audio: PulseAudio / PipeWire `parec` + `pactl` device enumeration. Optional `ffmpeg-next` in-process encoder feature | Core Linux crates updated and `scripts/cliprs-linux.sh` translated to English. Native Linux build (`build-linux` CI job) and live X11/Wayland runtime testing pending on a Linux host. |

---

## Core Features

- **Games only & Clip everything** (**Settings → General → Replay buffer**):
  - **Games only** (default): On Windows, macOS, and X11, polls foreground focus every 250 ms with a 3-poll (750 ms) stop hysteresis. Once a game is detected on Windows, `AutoGame` locks WGC onto that game's own window (`CreateForWindow`, falling back to the hosting monitor only if window capture fails) and keeps buffering while the game process stays alive — so Alt-Tabbing to Discord, Chrome, or `cliprs` preserves the replay buffer and records the game window instead of the desktop until the game closes. Add custom titles under **Settings → Capture → Game allowlist**.
  - **Clip everything**: Continuously buffers the selected display. On Wayland, both modes require a manual source selection via the system portal dialog (**Games only** requests a window; **Clip everything** also allows a monitor), and sharing continues until you click **Stop sharing**.
- **Quality Presets & Live Storage Estimate** (**Settings → Capture**): One-click `Low`, `Medium`, `High`, and `Lossless` presets (auto-detecting `Custom`), widened bitrate (`2–60 Mbps`) and memory cap (`32–512 MB`) sliders, plus live estimated clip size, per-minute rate, 10-clip estimate, and buffer RAM readout.
- **In-Memory GOP-Aligned Ring Buffer**: Configurable replay duration (15 s / 30 s / 60 s / 120 s) with a hard RAM cap and **0 B/s disk writes** until you save a clip.
- **Fast Async Multi-Track MP4 & WebM Saves**: Pure-Rust ISO/IEC 14496-12 fast-start (`ftyp → moov → mdat`) MP4 muxer (H.264/HEVC + AAC/PCM) and pure-Rust EBML/Matroska WebM muxer (AV1 + Opus via `ffmpeg`/`libopus`), writing independent audio tracks:
  - Track 1: Game / System audio (WASAPI loopback on Windows, ScreenCaptureKit system audio on macOS, PulseAudio/PipeWire monitor on Linux)
  - Track 2: Microphone input with built-in pure-Rust **RNNoise** (`nnnoiseless`) noise suppression
  - Track 3: Optional per-process Voice Chat isolation (**Windows 10/11 only**)
  - **Failure isolation**: Individual audio track startup/encoder errors are logged and skipped so e.g. a missing or disconnected microphone does not disable game/system audio capture.
  - **Silence gap bridging**: Both FFmpeg AAC and Windows Media Foundation AAC encoders bridge forward timestamp gaps with digital silence so audio stays synced across silent loading screens.
- **Built-In Library, Editor, Trimmer & Compressor**:
  - 16:9 Clip Library indexing both `.mp4` and `.webm` clips with search, game tag filtering, sorting, and 320 px cached PNG thumbnails.
  - Preview player with playhead scrubbing, keyframe snapping, multi-track audio mixer, lossless keyframe-aligned trimming, and frame-accurate re-encoded trimming (`--precise`).
  - **Compress for Discord**: Two-pass target-size compression (`< 10 MB` / `25 MB` / `48 MB` presets, or custom `--target-mb`).
  - **Auto-compress clips** (**Settings → Storage**): Encodes new replays at 40% of the configured video bitrate (minimum 500 kbps).
- **Consistent English Diagnostics**: Subprocess invocations force `LC_ALL=C`/`LANG=C`/`LC_MESSAGES=C`, Windows forces `en-US` UI language for OS/MF errors, and `scripts/cliprs-linux.sh` outputs English messages.
- **Optional `nest.rip` Uploads**: 100% opt-in OAuth 2.0 or API Key integration with one-click sharing and automatic clipboard link copy. Credentials are stored separately from `config.toml` in `nestrip_credentials.json` (`0600` on Unix).
- **Single-Instance, System Tray & Diagnostics**: On Windows and macOS, closing the window can minimize to the tray (`close_to_tray`) while recording continues, and `start_minimized` is honored on launch. Persistent runtime and crash logs are written automatically to disk.

---

## Installation & Building from Source

Prebuilt packages may appear on the repository's **Releases** page when published. To build from source today:

### Prerequisites

- **Rust toolchain 1.95+** (verified on Rust 1.100.0)
- **Windows 10/11**: MSVC Build Tools (`x86_64-pc-windows-msvc`) + Windows SDK. `rc.exe` embeds the app icon, VersionInfo, and `PerMonitorV2` HiDPI manifest automatically. No external FFmpeg DLLs are required for capture/encoding.
- **macOS 13+**: Xcode Command Line Tools (for ScreenCaptureKit Objective-C bridge) and FFmpeg (`brew install ffmpeg`) for VideoToolbox/x264 encoding, AAC audio, thumbnailing, and preview decoding.
- **Linux (Debian/Ubuntu example)**:
  - Build deps: `pkg-config libasound2-dev libssl-dev`
  - Runtime deps: `ffmpeg pulseaudio-utils libasound2 libssl3` (or `libssl3t64` on newer Ubuntu/Debian)
  - Wayland portal deps: `python3-gi python3-gst-1.0 gstreamer1.0-pipewire gstreamer1.0-plugins-base xdg-desktop-portal` plus the portal backend for your desktop environment (`xdg-desktop-portal-gnome`, `-kde`, `-wlr`, `-hyprland`, etc.)

### Build & Bundle Commands

```bash
# Run full workspace tests
cargo test --workspace

# Build optimized release binary
cargo build --release -p cliprs

# macOS: package dist/Cliprs.app (and optional .dmg installer)
./scripts/bundle-macos.sh
./scripts/bundle-macos.sh --dmg

# macOS: optional signed local development build with its own Screen Recording TCC entry
security find-identity -v -p codesigning
CLIPRS_SIGN_IDENTITY="<40-character fingerprint>" ./scripts/bundle-macos.sh --local
# Alternatively save the fingerprint to ~/.config/cliprs/signing-identity and run:
# ./scripts/bundle-macos.sh --local   (outputs dist/Cliprs Local.app)

# Linux: build/package helper script
./scripts/cliprs-linux.sh

# Regenerate UI preview screenshots in docs/screenshots/ (uses temp synthetic clips only)
cargo run -p cliprs --example ui_preview

# Cross-check Windows target from macOS / Linux
rustup target add x86_64-pc-windows-msvc
cargo check --workspace --all-targets --target x86_64-pc-windows-msvc
cargo clippy --workspace --all-targets --target x86_64-pc-windows-msvc -- -D warnings
```

---

## Usage

### Desktop GUI & macOS Permissions

Launch `cliprs` (or `Cliprs.app` / `Cliprs Local.app` on macOS).

- **macOS Screen Recording permission**:
  - Default `dist/Cliprs.app` builds use ad-hoc signing and are not notarized — rebuilding may require re-granting permission. Use `./scripts/bundle-macos.sh --local` with a consistent Apple Development signing identity for development.
  - Grant access in **System Settings → Privacy & Security → Screen & System Audio Recording**. When access transitions to granted while `cliprs` is open, display enumeration refreshes and fallback capture retries automatically (you can also click **Retry capture** or quit and reopen `cliprs` if macOS requires a restart).
  - Run `cliprs info` to see detected displays and current Screen Recording permission status.
- **Linux**:
  - On **Wayland**, click **Choose game window** (or **Choose screen or window** in **Clip everything** mode) to open the system ScreenCast dialog. If sharing fails or is cancelled, `cliprs` displays the portal/GStreamer error reason in the banner.
  - On **X11**, foreground games are detected by process name, `WM_CLASS`, window title, and `_NET_WM_STATE_FULLSCREEN` (with launcher and desktop-app exclusions). Add missing games under **Settings → Capture**.
  - Minimize the window during gameplay. Closing the window exits `cliprs` on Linux (no tray icon).

### Keyboard Shortcuts

Global hotkeys can be rebound in **Settings → Hotkeys**:

| Action | Default Shortcut | Scope |
| --- | --- | --- |
| Save Instant-Replay Clip | `F8` (Windows/Linux) · `Ctrl+Shift+S` (macOS) | Global |
| Toggle Recording / Pause Buffer | `Alt+F9` | Global |
| Toggle Microphone Mute | `Alt+M` | Global |
| Open / Focus Clip Library | `Alt+F11` | Global |
| Play / Pause Clip Preview | `Space` | Clip Editor |

> On Wayland, compositors may block global shortcuts — use **Save clip** in the header button when needed.

### CLI Commands

Even on Windows (`windows_subsystem = "windows"`), CLI subcommands and `--help` / `--version` attach to the parent console so output is visible:

```bash
# Launch the desktop GUI (or pass --minimized to start minimized)
cliprs
cliprs --minimized

# Run the headless daemon (tray + global hotkeys + auto-detection)
cliprs daemon [--no-tray] [--no-hotkeys] [--max-seconds 10]

# Inspect encoders, displays, permissions (macOS), audio devices, active game, and paths
cliprs info

# Capture a synthetic test clip through the real ring buffer and MP4 muxer (no screen access needed)
cliprs test-capture --target test --seconds 5 --window 5 --fps 30 --resolution 720p --out test.mp4

# Losslessly trim a clip (keyframe-aligned), optionally selecting audio tracks
cliprs trim highlight.mp4 --start 4.0 --end 18.5 --tracks 1,2 --out highlight_trim.mp4

# Frame-accurate re-encoded trim on arbitrary non-keyframe boundaries
cliprs trim highlight.mp4 --start 4.25 --end 18.75 --precise --out highlight_precise.mp4

# Compress a clip to fit a target size ceiling (default: 9.5 MB for Discord's 10 MB limit)
cliprs compress highlight.mp4 --target-mb 9.5 --out highlight_discord.mp4

# Upload a clip to nest.rip using configured OAuth 2.0 or API Key credentials
cliprs upload highlight.mp4 [--folder <folder-uuid>]
```

---

## Configuration, Clips & Logs

| Item | Windows | macOS | Linux |
| --- | --- | --- | --- |
| **Config (`config.toml`)** | `%APPDATA%\cliprs\cliprs\config\config.toml` | `~/Library/Application Support/org.cliprs.cliprs/config.toml` | `~/.config/cliprs/config.toml` |
| **Default Clips Folder** | `%USERPROFILE%\Videos\cliprs` | `~/Movies/cliprs` | `~/Videos/cliprs` |
| **Logs (`cliprs.log`, `cliprs-crash.log`)** | `%LOCALAPPDATA%\cliprs\` | `~/Library/Application Support/cliprs/` | `~/.local/share/cliprs/` |

Override the config path on any platform with `cliprs --config /path/to/config.toml`.

---

## Known Limitations

- **Hardware & OS notes**:
  - **Windows AV1 on hybrid GPUs**: GPUs without native AV1 NVENC (e.g., RTX 3070 paired with Intel UHD 770 QuickSync AV1) use a cross-GPU CPU-staged NV12 readback path, which can limit 1080p AV1 encoding to ~26–35 fps. Use **H.264** or **HEVC** on those systems for zero-copy 60 fps (`0` dropped frames).
  - **WebM editing**: Library indexing, thumbnails, and preview playback support `.webm`, while `trim` and `compress` currently operate on `.mp4` files only.
  - **AV1 Opus audio & WebM playback on Windows**: Require `ffmpeg` (with `libopus`) on `PATH`. H.264/HEVC MP4 recording, trimming, compression, thumbnails, and playback remain zero-FFmpeg on Windows.
  - **Linux runtime verification**: Live X11/Wayland desktop testing (and optional `--features cliprs-encoder/ffmpeg-next` builds) still needs to be executed on a Linux host.
- **Linux Wayland**: Requires manual source selection each session (system portal security model); global hotkeys may be blocked by the compositor.
- **Linux system tray**: Not currently implemented; closing the window exits `cliprs`.
- **Per-process Voice Chat audio (Track 3)**: Windows 10/11 only (`ActivateAudioInterfaceAsync`). On macOS Track 3 captures silence; on Linux it is skipped with a warning log.
- **Linux cross-compilation from macOS**: The full `cliprs` app crate depends on `ureq`/`openssl-sys` and requires a Linux OpenSSL sysroot to cross-link; non-OpenSSL workspace crates cross-check cleanly without it.
- **Unsigned binaries**: Windows builds are not code-signed (SmartScreen may show a warning on first launch), and default macOS builds use ad-hoc signing (not notarized).

---

## Architecture & Docs

Workspace crates (see [ARCHITECTURE.md](ARCHITECTURE.md) for details):

| Crate | Purpose |
| --- | --- |
| `crates/common` (`cliprs-common`) | Shared media packet types, `AppConfig` (TOML), errors, metadata, Linux `MediaPipe`, backend traits |
| `crates/capture` (`cliprs-capture`) | Windows WGC + D3D11, macOS ScreenCaptureKit + AVFoundation, Linux X11/Wayland, pure-Rust game detector logic, synthetic backend |
| `crates/encoder` (`cliprs-encoder`) | Windows MF hardware MFT (NVENC/AMF/QSV, H.264/HEVC/AV1), D3D11 GPU scaler/CSC, Annex-B/OBU NAL tools, FFmpeg pipe backends, optional Linux `ffmpeg-next` backend |
| `crates/buffer` (`cliprs-buffer`) | Thread-safe GOP-aligned in-memory ring buffer, pure-Rust ISO BMFF MP4 muxer & EBML/Matroska WebM muxer, async exporter |
| `crates/audio` (`cliprs-audio`) | Multi-track WASAPI / CoreAudio / ScreenCaptureKit / PulseAudio capture, RNNoise denoising, MF/FFmpeg AAC-LC, FFmpeg Opus, & PCM encoders |
| `crates/editor` (`cliprs-editor`) | Pure-Rust ISO BMFF MP4 demuxer & EBML WebM prober, playback/audio decoder, lossless & frame-accurate MP4 trimmer, two-pass compressor, thumbnails |
| `crates/app` (`cliprs`) | Pipeline, auto-detector, CLI, system tray, global hotkeys, HUD overlay, `nest.rip` client, single-instance guard, `egui` UI |

- [BENCHMARKS.md](BENCHMARKS.md) — baseline measurements & benchmark scripts (`scripts/benchmark.ps1`, `scripts/benchmark.sh`)
- [CHANGELOG.md](CHANGELOG.md) — release notes
- [CONTRIBUTING.md](CONTRIBUTING.md) — development & CI guidelines

## License

Dual-licensed under either:

- **MIT License** ([LICENSE-MIT](LICENSE-MIT))
- **Apache License, Version 2.0** ([LICENSE-APACHE](LICENSE-APACHE))

at your option.
