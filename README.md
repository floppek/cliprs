# cliprs

**A lightweight, open-source game clipper and instant-replay recorder for Windows & macOS written in Rust.**

No account required. No ads. No watermarks. No telemetry. **Zero disk writes while buffering.**

[![Latest Release v0.3.8](https://img.shields.io/badge/release-v0.3.8-blue)](https://github.com/floppek/cliprs/releases/latest)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-green)](#license)

---

## Preview

| Library | Editor & Trimmer | Settings |
| --- | --- | --- |
| ![cliprs Library](docs/screenshots/library.png) | ![cliprs Editor](docs/screenshots/editor.png) | ![cliprs Settings](docs/screenshots/settings.png) |

---

## Download

Grab the latest published build from [**GitHub Releases**](https://github.com/floppek/cliprs/releases/latest):

- **Windows 10 / 11 (`x86_64`)** — `cliprs-v0.3.8-windows-x86_64.exe` (single file, no FFmpeg needed for MP4)
- **macOS 13+ (Apple Silicon)** — `cliprs-v0.3.8-macos-arm64.dmg`

> **Windows & macOS only for now** — Linux support is paused and will return later.
>
> Unsigned binaries: Windows SmartScreen or macOS Gatekeeper may warn on first launch.

---

## cliprs vs Medal.tv

| Feature | **cliprs** | **Medal.tv** |
| --- | --- | --- |
| **Open Source** | Yes (`MIT` / `Apache-2.0`) | No (proprietary) |
| **Account / Login** | None required | Required |
| **Ads & Upsells** | None | Free tier includes ads & paid Nitro-style perks |
| **Telemetry** | Zero | Included |
| **UI Stack** | Native Rust (`egui` / `eframe`) | Electron / desktop web app |
| **Disk Writes While Buffering** | **0 B/s** (in-memory GOP ring buffer) | Writes buffer data depending on settings |
| **Capture Mode** | Games-only (per-window, keeps buffering on Alt-Tab) or full display | Game capture & screen capture |
| **Audio Tracks** | Separate Game, Mic (built-in **RNNoise**), & Voice Chat tracks | Multi-track audio available |
| **Codecs / Containers** | H.264 / HEVC (`.mp4`) & AV1 + Opus (`.webm`) | H.264 / H.265 / AV1 (`.mp4`) |
| **Built-in Editor** | Library, player, lossless & precise trim, **<10 MB Discord compress** | Built-in editor & highlights |
| **Cloud Sharing** | Optional opt-in (`nest.rip`) | Built-in Medal cloud hosting |
| **Platform Support** | Windows 10/11, macOS 13+ *(Linux planned)* | Windows (primary), limited macOS/mobile |

---

## Key Features

- **In-memory instant replay** — Keeps the last 15 s / 30 s / 60 s / 120 s in RAM with a hard memory cap. Writes to disk only when you save a clip.
- **Background game capture** — In *Games only* mode, locks onto the game's window and keeps buffering across Alt-Tab until the game closes.
- **Quality presets & space estimator** — One-click `Low`, `Medium`, `High`, and `Lossless` presets with live estimated clip size, per-minute rate, and RAM usage.
- **Hardware encoding** — NVENC, AMD AMF, and Intel QuickSync on Windows; VideoToolbox on macOS.
- **Multi-track audio** — Separate Game/System, Microphone (pure-Rust RNNoise), and Voice Chat (Windows per-process loopback) tracks with failure isolation and silence-gap sync.
- **Built-in Library & Editor** — Browse `.mp4` and `.webm` clips, preview with multi-track mixer, trim losslessly or frame-accurately, and compress clips under 10 MB for Discord.
- **Zero-login sharing** — Keep everything local, or optionally upload to `nest.rip` (OAuth 2.0 or API key).

---

## Platforms

| Platform | Stack | Status |
| --- | --- | --- |
| **Windows 10 / 11** | WGC with DXGI fallback + D3D11 + Media Foundation (NVENC/AMF/QSV) + WASAPI | Tested on Windows 11 Build 26300 (zero-FFmpeg MP4, AV1 WebM + Opus) |
| **macOS 13+** | ScreenCaptureKit + VideoToolbox + CoreAudio | Tests pass on Apple Silicon (`v0.3.1`); ad-hoc `.dmg` built (`org.cliprs.app`) |

---

## Default Hotkeys

All global shortcuts can be rebound in **Settings → Hotkeys**:

| Action | Windows | macOS |
| --- | --- | --- |
| Save clip | `F8` | `Ctrl+Shift+S` |
| Pause / resume buffer | `Alt+F9` | `Alt+F9` |
| Mute / unmute mic | `Alt+M` | `Alt+M` |
| Open Library | `Alt+F11` | `Alt+F11` |
| Open latest clip *(optional, unbound)* | `Ctrl+Shift+F8` *(suggested)* | `Ctrl+Shift+F8` *(suggested)* |
| Save screenshot *(optional, unbound)* | User-configured | User-configured |
| Play / pause preview | `Space` | `Space` |
| Undo / Redo (Editor) | `Ctrl+Z` / `Ctrl+Shift+Z` / `Ctrl+Y` | `Cmd+Z` / `Cmd+Shift+Z` |
| Toggle favorite (Editor) | `F` | `F` |
| Clip information (Editor) | `Ctrl+I` | `Cmd+I` |

---

## New in v0.3.8

- **Playback & seeking fixes** — eliminated stale/out-of-order frames, premature clock start before first decoded frame, proactive short-loop jumps, Windows MF B-frame `elst` PTS offset, VFR frame dropping, near-EOF truncation, and 1440p/4K conversion overhead (verified against synthetic frame-numbered H.264, HEVC, and WebM test clips).
- **Screenshots from clips** — save the current frame at full original resolution as a timestamped PNG (or copy to clipboard) from the Editor camera menu or configurable shortcut, with an **Open folder** notification.
- **Per-clip Undo & Redo** — lightweight 100-entry editor history with drag coalescing and text-input-safe shortcuts.
- **Open latest clip** — tray command, optional global shortcut, and `cliprs --open-latest` handoff that waits for in-flight saves to finish without opening `.part` files or interrupting the replay buffer.
- **Cache management** — Settings → Storage displays clip/cache/free-space usage with safe async cleanup (refuses symlinks, junctions, and out-of-root paths) and metadata rebuild.
- **Improved favorites** — star toggle directly on Library thumbnails, favorites count badge, Editor star button + `F` shortcut, and stronger delete warning for favorites.
- **Editor preferences** — debounced persistence for export mode, compression preset, keyframe snapping, loop selection, and preview master volume without restarting capture, plus **Reset editor preferences**.
- **Clip information panel** — shared modal from Library or Editor (`Ctrl+I` / `Cmd+I`) showing MP4/WebM technical metadata with default path/username redaction on copy.

## New in v0.3.7

- **Recording health** — click the timer or status dot and choose **Copy diagnostics** to get a local, shareable summary. The report excludes game and window titles, device names, paths, credentials, and raw errors. Nothing is sent automatically.
- **Save warnings** — a short replay can mean the buffer is filling or older frames were evicted to stay under the RAM cap. For repeated RAM warnings, raise the memory cap or lower the bitrate in Settings → Capture.
- **Storage** — Settings → Storage shows free space and warns below 1 GiB. Exports check the destination when space information is available. Estimates include 1 MiB of headroom. Actual output sizes and free space can change during an export.
- **Shortcuts** — if the OS rejects a binding, use **Rebind** in Settings → Hotkeys.
- **Library** — local probe metadata is cached alongside thumbnails. Refresh checks file size and modification time. Saving a replay adds it without scanning the entire folder.

## New in v0.3.6

- **Quick saves** — Set A and B to 5–300 seconds in Settings → Capture, then assign shortcuts in Settings → Hotkeys. Both start unbound, with lengths of 60 and 120 seconds. The primary shortcut keeps its own replay duration. All three share one buffer and the existing RAM cap. A warm-up period or a low cap can shorten a save. Notifications show the actual length and size.
- **Recording health** — Click the header timer or status dot for measured FPS, capture queue drops when available, encoder, codec, audio status and memory use.
- **Favorites** — Open a clip’s three-dot menu and choose **Add to favorites**. Select **Favorites** to filter the current search and game. Favorites follow in-app renames and are stored locally by path.
- **Recoverable deletion** — After confirming deletion, select **Undo** within eight seconds. Quitting completes pending moves to the Recycle Bin or Trash. If the system refuses the move, cliprs leaves the clip in place.

## Good to Know

- **AV1 on hybrid GPUs (Windows):** GPUs without native AV1 encoding (e.g., RTX 3070 + Intel UHD 770) fall back to cross-GPU staging (~26–35 fps at 1080p). Use **H.264** or **HEVC** on those systems for zero-copy 60 fps.
- **WebM support:** Library, thumbnails, playback, trim, and Discord compression all support `.webm` (trim/compress use `ffmpeg` on Windows).
- **Windows MP4:** Record and preview H.264 and HEVC clips with the single EXE. If Windows lacks the HEVC decoder, cliprs uses its built-in software decoder for thumbnails, seeking and playback of 4:2:0 clips up to 4K. This can increase CPU usage during playback.
- **FFmpeg:** Still required for AV1/Opus/WebM workflows on Windows and on macOS.

---

<details>
<summary><b>Build from Source</b></summary>

Requires **Rust 1.95+**.

```bash
# Tests & release build
cargo test --workspace
cargo build --release -p cliprs

# macOS (.app + .dmg)
./scripts/bundle-macos.sh --dmg --tag v0.3.8
```

</details>

<details>
<summary><b>CLI Commands</b></summary>

```bash
cliprs                        # Launch GUI (--minimized to start in tray; --open-latest to open newest clip)
cliprs daemon                 # Headless background daemon
cliprs info                   # Inspect GPUs, encoders, monitors, audio devices
cliprs test-capture --target test --seconds 5 --window 5 --out test.mp4
cliprs trim clip.mp4 --start 2.0 --end 10.0 [--precise] [--tracks 1,2]
cliprs compress clip.mp4 --target-mb 9.5 --out clip_discord.mp4
cliprs upload clip.mp4 [--folder <uuid>]
```

</details>

<details>
<summary><b>Config, Clips & Logs</b></summary>

| | Windows | macOS |
| --- | --- | --- |
| **Config** | `%APPDATA%\cliprs\cliprs\config\config.toml` | `~/Library/Application Support/org.cliprs.cliprs/config.toml` |
| **Clips** | `%USERPROFILE%\Videos\cliprs` | `~/Movies/cliprs` |
| **Logs** | `%LOCALAPPDATA%\cliprs\` | `~/Library/Application Support/cliprs/` |

</details>

---

## Docs & License

[ARCHITECTURE.md](ARCHITECTURE.md) · [CHANGELOG.md](CHANGELOG.md) · [BENCHMARKS.md](BENCHMARKS.md) · [CONTRIBUTING.md](CONTRIBUTING.md)

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).
