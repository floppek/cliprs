# cliprs

**A lightweight, zero-login, zero-telemetry native Rust game clipper and instant-replay recorder (`v0.3.0`).**

`cliprs` is an open-source alternative to Medal.tv and Outplayed built in pure Rust — no Electron, no WebView, no mandatory cloud account, no background ads, and **zero disk writes while buffering**.

- **Primary target**: Windows 10/11 (`x86_64-pc-windows-msvc`), single double-clickable GUI executable with zero terminal window, embedded icon & `PerMonitorV2` HiDPI manifest, and zero external FFmpeg DLLs — powered directly by Windows Graphics Capture (WGC), Direct3D 11, Media Foundation hardware MFTs (NVENC / AMD AMF / Intel QuickSync), and WASAPI loopback / process loopback.
- **macOS Desktop App**: Native double-clickable `Cliprs.app` bundle & drag-to-Applications `.dmg` installer for Apple Silicon (`macos-arm64`), powered directly by **ScreenCaptureKit** (video + system audio) with automatic fallback to AVFoundation and CoreAudio/cpal mic capture.

---

## Install (No Terminal Required)

Use this repository’s Releases page when packages are available, or follow the build instructions below.

### Windows 10 / 11

Choose whichever option you prefer — no administrator rights or FFmpeg install needed:

1. **Direct Standalone App (Zero Install)**:
   - Download `cliprs-v0.3.0-windows-x86_64.exe` and double-click it.
   - Launches straight into the native desktop UI with **zero console window**, automatic single-instance focus, and a system tray icon (`Close to tray` enabled by default).
2. **Portable ZIP with Shortcuts**:
   - Download and extract `cliprs-v0.3.0-windows-x86_64.zip`.
   - Right-click `Install-Cliprs.ps1` → **Run with PowerShell** to install into `%LOCALAPPDATA%\Programs\cliprs` with Start Menu and Desktop shortcuts (includes `Uninstall-Cliprs.ps1` for clean removal).

### Linux test build (x86-64, X11 and Wayland)

Extract the archive and run `./start.sh` in the extracted directory. Run `./start.sh --test` for a five-second synthetic MP4 test without recording your screen or microphone. The test also works without an X11 session.

The prebuilt archive requires glibc 2.35+, OpenSSL 3, ALSA, a graphics driver and FFmpeg with libx264. The default microphone and system audio use `parec` with PulseAudio or PipeWire's PulseAudio service. Disable the microphone in Settings → Audio if you do not want voice recording.

- **Wayland** uses the system ScreenCast portal, PipeWire, GStreamer and Python 3 with PyGObject. Click **Choose game window** and approve one window. If your compositor supports only monitor sharing, explicitly enable **Clip everything** in General to choose a screen. Changing focus does not stop sharing. Use **Stop sharing** to end it. System audio includes other apps. Use **Save clip** in the window if your compositor blocks global shortcuts.
- **X11** detects foreground games by process and WM_CLASS. The whole X11 desktop, including other displays, is visible while recording. Add missing games under Settings → Capture.

On Debian 12 install `ffmpeg pulseaudio-utils libasound2 libssl3`. Wayland also needs `python3-gi python3-gst-1.0 gstreamer1.0-pipewire gstreamer1.0-plugins-base xdg-desktop-portal` and the portal backend for your desktop. Minimize the window during gameplay. Closing it exits Cliprs. There is no Linux tray icon or per-process audio isolation.

### macOS (Apple Silicon)

1. Download `cliprs-v0.3.0-macos-arm64.dmg` from this repository’s Releases page.
2. Open the `.dmg` and drag **Cliprs.app** into your **Applications** folder.
3. Double-click **Cliprs** in Applications to launch.
   - Default builds use ad-hoc signing and are not notarized. Rebuilding can require granting access again. For development, use the signed local build below.
   - Click **Allow screen recording** in the app. If the prompt does not appear, enable Cliprs in **System Settings → Privacy & Security → Screen & System Audio Recording** (called **Screen Recording** on older systems). Click **Retry capture** or quit and reopen Cliprs if macOS asks.
   - The microphone is enabled by default. Disable it in **Settings → Audio** to leave your voice out of clips. When screen capture falls back automatically to a test pattern, audio capture and clip saving are disabled.

---

## Core Features

- **Games only** is the default in **Settings → General → Replay buffer**. On Windows, macOS and X11, Cliprs checks focus every 250 ms. Switching away stops capture and keeps the last replay available to save until the next game session. Add missing games under **Settings → Capture → Game allowlist**. These platforms record the display, so overlays and brief focus transitions may appear.
- **Clip everything** enables continuous recording on Windows, macOS and X11. On Wayland both modes require a manual source selection. Games only requests a window and Clip everything also allows a monitor. Sharing continues until you stop it.
- **Settings → Storage → Auto-compress clips** uses 40% of your video bitrate (minimum 500 kbps) for new replays. It saves one MP4 at the configured frame rate and resolution. Fast motion may lose detail. Audio tracks are unchanged and Discord export remains separate. Applying capture changes resets the replay buffer.
- **Zero-Copy GPU Capture & Encoding (Windows)**: Pooled WGC `ID3D11Texture2D` surfaces → D3D11 GPU Video Processor (`BGRA8 → NV12` + hardware scaling + HDR format diagnostics) → Media Foundation hardware `IMFTransform` (auto-prioritizing **NVENC → AMF → QuickSync**).
- **Native macOS ScreenCaptureKit Capture**: GPU-scaled `SCStream` video & system audio capture with instant `CGPreflightScreenCaptureAccess()` permission checks and zero capture subprocesses.
- **Strictly In-Memory GOP-Aligned Ring Buffer**: Configurable replay window (15s / 30s / 60s / 120s) with hard RAM ceiling and **0 bytes/sec disk writes** until you press your save hotkey.
- **Instant Async Multi-Track MP4 Saves**: Pure-Rust ISO/IEC 14496-12 fast-start (`ftyp → moov → mdat`) muxer writing H.264/HEVC video alongside independent audio tracks:
  - Track 1: Game / System audio (WASAPI loopback or Windows 10/11 Process Loopback)
  - Track 2: Microphone input with built-in pure-Rust **RNNoise** (`nnnoiseless`) denoising
  - Track 3: Optional Voice Chat isolation (e.g. Discord process loopback)
- **Non-Intrusive Corner HUD Overlay**: Click-through, zero-focus-stealing status pill (`WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE` on Windows + matching in-app `egui` overlay) showing instant clip-save confirmation, recording state, and upload feedback — **zero game hooking, zero DLL injection, no game hooks**. Configure corner anchor (`TopRight`, `TopLeft`, `BottomRight`, `BottomLeft`) and display duration (`500–10,000 ms`) in **Settings → General**.
- **Built-In Clip Library, Player & Lossless Trimmer**: Native dark `egui` desktop GUI with 16:9 Clip Library (search, game filter, sort, 320px PNG thumbnail cache), smooth clip preview player with multi-track audio mixer, sub-second keyframe-aligned lossless trimming, and one-click **"Compress for Discord"** (`< 10 MB` / `25 MB` / `48 MB` presets).
- **Optional `nest.rip` Uploads (OAuth 2.0 & API Key)**: Share clips in one click from the Library, Editor, or CLI (`cliprs upload`) with automatic clipboard link copying — 100% opt-in.
- **Single-Instance & Background Tray Operation**: Double-clicking `cliprs` while already running brings the existing window to the foreground instead of spawning a duplicate recorder. On Windows and macOS, closing the window minimizes to the system tray (`close_to_tray = true`), with persistent runtime & crash diagnostics written automatically to disk.

---

## Keyboard Shortcuts

Global hotkeys work system-wide while gaming and can be rebound live in **Settings → Hotkeys**:

| Action | Default Shortcut | Scope |
| --- | --- | --- |
| Save Instant-Replay Clip | `F8` (Windows/Linux) · `Ctrl+Shift+S` (macOS) | Global |
| Toggle Recording / Pause Buffer | `Alt+F9` | Global |
| Toggle Microphone Mute | `Alt+M` | Global |
| Open / Focus Clip Library | `Alt+F11` | Global |
| Play / Pause Clip Preview | `Space` | Clip Editor |

---

## Corner HUD Overlay

`cliprs` renders an anti-aliased corner HUD pill whenever you save a clip, pause/resume the replay buffer, or complete a share upload:

- **External overlay**: Uses a standard Windows topmost click-through layered window (`UpdateLayeredWindow`) — never injects DLLs or hooks DirectX/Vulkan/OpenGL inside games.
- **Zero focus stealing**: Displayed with `WS_EX_NOACTIVATE` + `SW_SHOWNOACTIVATE` so fullscreen and borderless games never lose keyboard or mouse focus.
- **Customizable**: Enable/disable, choose any screen corner, set visibility duration, and preview the pill live from **Settings → General**.

---

## Optional `nest.rip` Setup (OAuth 2.0 or API Key)

`cliprs` never requires an account to record, trim, or compress clips. If you want one-click cloud sharing via [nest.rip](https://nest.rip):

1. Open **Settings → Sharing** inside `cliprs`.
2. Choose your environment (**Production (`nest.rip`)** or **Beta (`beta.nest.rip`)**) and authentication mode:
   - **OAuth 2.0 (Recommended)**:
     1. Register an OAuth application on `nest.rip` with redirect URI `http://127.0.0.1:24680/callback` (port configurable in Settings).
     2. Enter your **Client ID** (and **Client Secret** if required) and click **Sign in with nest.rip** — `cliprs` opens your browser, listens on loopback `127.0.0.1`, exchanges the token automatically, and verifies your account.
   - **API Key**:
     1. Paste your personal `nest.rip` API token and click **Verify & Save**.
3. Optionally select a destination folder, toggle **Copy share link on upload**, or enable **Auto-upload saved clips**.
4. Secrets (OAuth tokens, client secret, API key) are stored separately from `config.toml` in a restricted sibling `nestrip_credentials.json` file (`0600` on Unix).

---

## Resource Targets

| Metric | Target |
| --- | --- |
| Idle / Buffering RAM | **< 80 MB** (default 30s–60s replay) |
| CPU Overhead (Windows HW MFT) | **< 2%** |
| Disk I/O While Buffering | **0 B/s** |
| Async Clip Save / Lossless Trim Latency | **< 1 second** (typically 15–50 ms) |
| Binary Distribution | Single native Rust executable / `.app` bundle, zero telemetry |

See [BENCHMARKS.md](BENCHMARKS.md) for measured baseline results and reproducible benchmark scripts (`scripts/benchmark.ps1` and `scripts/benchmark.sh`).

---

## Architecture

```text
WGC (ID3D11Texture2D, GPU) ──► D3D11 VideoProc (BGRA→NV12) ──► MF Hardware MFT (NVENC/AMF/QSV)
                                                                          │
WASAPI Loopback / Process Loopback ──► [RNNoise] ──► MF AAC-LC MFT ───────┼──► Crossbeam MPSC
                                                                          ▼
                                                     In-Memory GOP Ring Buffer (0 B/s disk)
                                                                          │ (on hotkey: O(N) Arc clone)
                                                                          ▼
                                                     Async Pure-Rust Fast-Start MP4 Muxer
                                                                          │
                                                                          ▼
                                                     Pure-Rust Demuxer / Lossless Trimmer / egui UI
```

Workspace crates (detailed in [ARCHITECTURE.md](ARCHITECTURE.md)):

| Crate | Purpose |
| --- | --- |
| `crates/common` (`cliprs-common`) | Shared media packet types, `AppConfig` (TOML), `ClipError`, `ClipMetadata`, backend traits |
| `crates/capture` (`cliprs-capture`) | Windows WGC + D3D11 zero-copy capture, macOS live screen capture, fullscreen game detector, synthetic test backend |
| `crates/encoder` (`cliprs-encoder`) | Windows MF hardware MFT encoder (NVENC/AMF/QSV), D3D11 GPU scaler/CSC, Annex-B NAL tools, macOS VideoToolbox/x264 pipe |
| `crates/buffer` (`cliprs-buffer`) | Thread-safe GOP-aligned in-memory ring buffer, pure-Rust ISO BMFF multi-track MP4 muxer, async exporter |
| `crates/audio` (`cliprs-audio`) | Multi-track WASAPI loopback + process loopback + mic capture, pure-Rust RNNoise (`nnnoiseless`), AAC-LC encoding |
| `crates/editor` (`cliprs-editor`) | Pure-Rust ISO BMFF MP4 demuxer, smooth playback/audio decoder, lossless keyframe trimmer, Discord compressor, thumbnails |
| `crates/app` (`cliprs`) | Recording pipeline, CLI, system tray, global hotkeys, HUD overlay, nest.rip client, single-instance guard, logging, native `egui` UI |

---

## Building from Source

### Prerequisites

- Rust toolchain **1.95+** (verified on Rust 1.100.0)
- **Windows 10/11**: MSVC Build Tools (`x86_64-pc-windows-msvc`) + Windows SDK (`rc.exe` embeds the `.ico`, VersionInfo, and `PerMonitorV2` manifest automatically). Zero third-party DLLs or FFmpeg required.
- **macOS**: Native ScreenCaptureKit (`SCStream`) capture is built in (macOS 13+). Optional `ffmpeg` (`brew install ffmpeg`) is used for VideoToolbox/x264 encoding, AAC audio encoding, and clip preview decoding.

### Build, Bundle & Test Commands

```bash
# Run full workspace tests
cargo test --workspace

# Build optimized native release binary
cargo build --release -p cliprs

# Package double-clickable macOS dist/Cliprs.app (and optional drag-to-Applications .dmg)
./scripts/bundle-macos.sh
./scripts/bundle-macos.sh --dmg

# Optional signed development build with its own Screen Recording entry
# Pick the same Apple Development certificate on each build.
security find-identity -v -p codesigning
CLIPRS_SIGN_IDENTITY="<40-character fingerprint>" ./scripts/bundle-macos.sh --local
# Alternatively store just the fingerprint in ~/.config/cliprs/signing-identity
# and run ./scripts/bundle-macos.sh --local. Launch dist/Cliprs Local.app.

# Cross-check all Windows COM/WinRT/D3D11/MF/WASAPI modules from macOS/Linux
rustup target add x86_64-pc-windows-msvc
cargo check --workspace --all-targets --target x86_64-pc-windows-msvc
cargo clippy --workspace --all-targets --target x86_64-pc-windows-msvc -- -D warnings
```

---

## CLI Usage (Power Users & Automation)

Even though `cliprs.exe` is compiled as a zero-terminal Windows GUI app (`windows_subsystem = "windows"`), invoking CLI subcommands or `--help` / `--version` from PowerShell or CMD automatically attaches to the parent console so all output remains visible:

```bash
# Launch the native desktop GUI (Library, Clip Editor/Trimmer, Settings + live replay buffer)
cliprs

# Launch minimized as a headless tray + global hotkey daemon (Windows autostart mode)
cliprs --minimized

# Explicitly run the headless daemon with optional flags
cliprs daemon [--no-tray] [--no-hotkeys] [--max-seconds 10]

# Inspect detected hardware/software encoders, monitors, audio devices, active game, and config paths
cliprs info

# Losslessly trim a saved clip (keyframe-aligned, < 100 ms), optionally selecting audio tracks
cliprs trim highlight.mp4 --start 4.0 --end 18.5 --tracks 1,2 --out highlight_trim.mp4

# Frame-accurate re-encoded trim on arbitrary non-keyframe boundaries
cliprs trim highlight.mp4 --start 4.25 --end 18.75 --precise --out highlight_precise.mp4

# Compress a clip to fit Discord's 10 MB upload limit (9.5 MB default target) or a custom size
cliprs compress highlight.mp4 --target-mb 9.5 --out highlight_discord.mp4

# Upload a clip to nest.rip using configured OAuth 2.0 or API Key credentials
cliprs upload highlight.mp4 [--folder <folder-uuid>]

# Run a 15-second live capture -> encode -> in-memory ring buffer -> multi-track MP4 verification
cliprs test-capture --seconds 15 --window 15 --fps 30 --resolution 720p --bitrate-kbps 8000 --out cliprs_test.mp4
```

### Configuration & Diagnostic Log Paths

- **Config (`config.toml`)**:
  - Windows: `%APPDATA%\cliprs\cliprs\config\config.toml`
  - macOS: `~/Library/Application Support/org.cliprs.cliprs/config.toml`
  - Override at any time with `cliprs --config /path/to/config.toml ...`
- **Runtime & Crash Logs (`cliprs.log`, `cliprs-crash.log`)**:
  - Windows: `%LOCALAPPDATA%\cliprs\`
  - macOS: `~/Library/Application Support/cliprs/`
  - Linux: `~/.local/share/cliprs/`

---

## Contributing & Changelog

- See [CHANGELOG.md](CHANGELOG.md) for release notes across `0.1.0` → `0.3.0`.
- See [CONTRIBUTING.md](CONTRIBUTING.md) for local setup, CI gates, and pull request guidelines.

## License

Dual-licensed under either of:

- **MIT License** ([LICENSE-MIT](LICENSE-MIT))
- **Apache License, Version 2.0** ([LICENSE-APACHE](LICENSE-APACHE))

at your option.
