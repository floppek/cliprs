# Changelog

All notable changes to `cliprs` are documented in this file.

## [0.3.9] - 2026-12-29

### New
- **Automatic storage cleanup** — set a maximum library size (`10 GB`–`100 GB`) or maximum clip age (`7d`–`90d`) in **Settings → Storage** to automatically remove your oldest non-favorite clips after saving. Favorite clips and the clip currently open in the Editor are always protected, and you can trigger cleanup manually with **Run cleanup now**.
- **Library multi-select & bulk actions** — select multiple clips with the card checkbox, `Ctrl+Click`, or `Shift+Click` for ranges, then **Favorite/Unfavorite**, **Delete**, or **Select all** from the bottom action bar (`Esc` clears selection).
- **Playback speed & frame stepping in the Editor** — cycle preview speed between `0.25×`, `0.5×`, `1×`, and `2×` with synchronized audio, and press `,` or `.` to step backward/forward one frame at a time.
- **One-click diagnostic bundle** — **Settings → About** now includes a **Save diagnostic bundle** button that exports a redacted `.zip` with system info, encoder details, and logs for bug reports.

### Fixed
- **macOS & VFR playback timestamps** — fixed variable-frame-rate MP4 playback in the FFmpeg decoder so frame timestamps stay exact without shifting frame 0, restoring native macOS (`.dmg`) release builds.

### Improved
- **Automatic GitHub Release notes** — release pages now populate directly from `CHANGELOG.md`.

## [0.3.8] - 2026-12-28

### New
- **Screenshots from clips** — save the current frame as a PNG at full video resolution or copy it to the clipboard using the camera button (or a custom hotkey). Screenshots save to `<clips>/Screenshots` by default with an **Open folder** button.
- **Editor Undo & Redo** — undo and redo trim changes, track volumes, mutes, and export options (`Ctrl+Z` / `Ctrl+Shift+Z` / `Ctrl+Y` on Windows, `Cmd+Z` / `Cmd+Shift+Z` on macOS). Slider drags group into one step.
- **Open latest clip** — jump straight to your newest clip in the Editor from the tray menu or an optional global shortcut (suggested: `Ctrl+Shift+F8`). Waits for any in-progress save to finish first.
- **Clip information panel** — view real resolution, FPS, codec, bitrate, duration, and audio track details from the Library menu or Editor (`Ctrl+I` / `Cmd+I`). **Copy information** hides private paths and usernames by default.
- **Cache management** — Settings → Storage now shows clip and cache sizes, with buttons to clear thumbnails/metadata, remove unused cache entries, or rebuild library info safely.
- **Remembered editor preferences** — keeps your compression preset, export mode, keyframe snapping, loop toggle, and preview volume across restarts (with a Reset button in Settings → General).

### Fixed
- **Smoother, accurately synced editor playback** — fixed frozen previews, stale frames during rapid seeking, loop flashes, missing final frames, and heavy lag during high-motion 1080p/1440p playback.
- **Steadier 60 fps recording on high-refresh monitors** — fixed 57–59 fps capture pacing caused by Windows capture frame-rate throttling and startup delay, and reduced unnecessary fallbacks to backup capture mode.

### Improved
- **Better favorites** — star toggle directly on thumbnails (shows on hover, always visible when favorited), favorites count in the filter button, star button + `F` shortcut in the Editor, and a clearer warning when deleting a favorite clip.

## [0.3.7] - 2026-12-27

### New
- **Disk space checks** — Settings → Storage shows available space and warns below 1 GiB. Clip saves, trims, and compressed exports check the destination before writing.
- **Shortcut warnings** — if a global shortcut is unavailable at startup, open Settings → Hotkeys and choose **Rebind**.
- **Copy diagnostics** — click the recording timer or status dot to copy a report for bug reports. It includes capture and encoder details, FPS, queue drops, audio status, and memory use. Game titles, paths, credentials, and raw errors stay out of the report.

### Improved
- **Faster library updates** — saving a replay indexes just the new file. Refresh reuses cached metadata for unchanged clips, and thumbnail work starts with visible cards.
- **Short replay warnings** — save notifications explain when the buffer is still filling or the RAM cap has shortened the available history.
- **Background performance** — the GUI dispatcher wakes on input, the Windows tray daemon waits for system messages, and packet processing avoids building a full statistics report for each memory check.

## [0.3.6] - 2026-12-26

### New
- **Quick save shortcuts** — add two extra hotkeys for different replay lengths (defaults: 60s and 120s, unbound by default). Configure durations (5–300s) in Settings → Capture and bind keys in Settings → Hotkeys. Works from the tray too.
- **Recording health panel** — click the timer or status dot in the top bar to see live FPS, capture method, encoder, codec, audio status, buffer usage, and dropped frames (when supported).
- **Favorite clips** — mark clips as favorites from the three-dot menu and filter by them alongside search or game tags. Favorites persist across restarts and in-app renames.

### Improved
- **Safer deletion with Undo** — deleted clips now move to the Windows Recycle Bin or macOS Trash instead of being permanently erased, with 8 seconds to undo. Pending deletions finish automatically when quitting cliprs.
- **Clearer save notifications** — clip length and file size now appear first so long game names don't cut them off, and the overlay shows the exact shortcut used.

### Notes
- All three save shortcuts share one replay buffer and your existing RAM cap. Clips may be shorter while the buffer fills up or hits that limit.

## [0.3.5] - 2026-12-25

### New
- **Built-in HEVC playback on Windows** — thumbnails, seeking, and playback for H.265/HEVC clips now work out of the box, without needing the Windows HEVC extension or FFmpeg.
- **Safer Windows capture with automatic fallback** — screen/window capture now runs isolated so a capture crash won't close the app. If it crashes or fails, cliprs automatically switches to a backup capture mode (and you can force it with `CLIPRS_FORCE_DXGI=1`).

### Fixed
- **Smarter capture fallback** — a problem with a single game window or slow loading screen only uses backup capture for that session instead of turning off normal capture for all other games.
- **Better HEVC fallback** — if a clip isn't supported by the built-in HEVC decoder (e.g. 10-bit or over 4K), cliprs still falls back to FFmpeg when available.
- **Multi-monitor & fullscreen reliability** — backup capture now follows the game window across displays on the same GPU, reconnects after display mode changes, and keeps timestamps moving smoothly during a switch.
- **No accidental desktop recording** — if window capture fails, cliprs no longer falls back to recording your whole screen.
- **Cleaner editor errors** — long playback error messages now wrap cleanly instead of clipping off screen.
- **No hidden console flash** — capture helper starts cleanly without spawning a console window.

### Notes
- When backup capture is active for a game window, recording pauses on Alt+Tab and overlays on top of the game may appear in clips.
- Built-in software HEVC playback uses more CPU on high-resolution clips.

## [0.3.4] - 2026-12-24

### New
- **1-click updates** — Settings → About can now download and install new releases directly (still manual only, zero telemetry).
- **Custom recording settings** — set exact replay duration (5–300s), FPS cap (15–240 fps), and custom resolution (W × H).
- **Hardware encoding warning** — warns when AV1 or your selected setup will fall back to CPU encoding.

### Fixed
- **Recorder now respects your FPS cap** instead of following game/monitor refresh rate.
- **Encoder list only shows GPUs present on your system** (no more NVENC on AMD or AMF on NVIDIA).
- **Better video playback fallback on Windows** — falls back to FFmpeg automatically when system codecs are missing (`0xC00D5212`).

### Performance
- **True lightweight tray mode** — when idle, closing to tray hands off to a tiny background service (`~3 MB` private / `~15 MB` RAM) without interrupting active recordings.
- **Lower RAM, VRAM & binary size** — `18.1 MB` exe, `−69 MB` WS / `−171 MB` Private on open GUI vs `v0.3.2`, bounded thumbnail cache, smaller D3D11 copy pool, and fewer idle wakeups.

## [0.3.2] - 2026-12-24

### New
- Trim & compress support for WebM (AV1) clips.
- Codec, resolution & FPS badges in Library.
- Manual **Check for updates** button in Settings → About.

### Fixed
- Fixed a crash when checking for updates.
- Fixed a random crash on NVIDIA GPUs by using native DirectX 12 for the Windows UI.
- Improved game detection (ignores overlays and utility windows).
- Fixed fallback to desktop capture when a game closes during startup.
- Fixed duplicate encoders in Settings and mixed-language Windows errors.
- Improved audio error handling in the Editor and WebM trim accuracy.

### Performance
- Lower idle RAM/CPU usage and stopped background UI redraws when minimized to tray.
- Much faster Library startup with WebM clips and lower idle disk usage.
- Smoother AV1 recording on dual-GPU systems.

### Other
- Windows & macOS only for now (Linux support paused).

## [0.3.1] - 2026-12-23

### Added
- **Quality presets & live storage estimate:** Added one-click `Low`, `Medium`, `High`, and `Lossless` presets (with automatic `Custom` detection) plus live estimated clip size, per-minute rate, 10-clip estimate, and buffer RAM readout in **Settings → Capture**. Widened bitrate (`2–60 Mbps`) and memory cap (`32–512 MB`) sliders with automatic RAM headroom adjustment.
- **AV1 (WebM) recording with multi-track Opus audio:** Added `VideoCodec::Av1`, a pure-Rust EBML/Matroska WebM muxer (`crates/buffer/src/webm_muxer.rs`), Windows Media Foundation AV1 encoder support (including hybrid-GPU CPU-staged NV12 fallback and Intel QuickSync IVF header stripping), FFmpeg pipe AV1 backends (`nvenc`, `qsv`, `svt-av1`, `libaom`), and a streaming `ffmpeg`/`libopus` Opus audio encoder (`crates/audio/src/opus_encoder.rs`) with Ogg packet parsing and silence gap bridging.
- **WebM Library indexing, thumbnails & preview playback:** Added a pure-Rust EBML/WebM prober (`crates/editor/src/webm_probe.rs`), `.webm` indexing in Library (ignoring `.part.webm`), FFmpeg-backed thumbnailing and video/multi-track Opus playback on Windows for `.webm` clips (keeping zero-FFmpeg Media Foundation for `.mp4`), with `CREATE_NO_WINDOW`.
- **Optional Linux `ffmpeg-next` encoder backend:** Added feature-gated in-process `libavcodec` + `libswscale` encoder (`crates/encoder/src/linux_ffmpeg_next.rs`, `--features cliprs-encoder/ffmpeg-next`) supporting H.264/HEVC/AV1.
- **English UI & CLI error enforcement:** Translated `scripts/cliprs-linux.sh` to English, forced `LC_ALL=C` / `LANG=C` / `LC_MESSAGES=C` on subprocesses (`force_english_locale`), and set Windows preferred UI language to `en-US` (`SetProcessPreferredUILanguages` + `SetThreadUILanguage(0x0409)`).
- **Linux release packaging in CI:** Added a `build-linux` job to `.github/workflows/release.yml` packaging `cliprs-<version>-linux-x86_64.tar.gz` alongside Windows and macOS artifacts.

### Fixed
- **Per-window background capture & Alt-Tab retention:** `Games only` (`AutoGame`) now checks process/window liveness (`is_game_process_alive`) so Alt-Tabbing to Discord, Chrome, or Cliprs preserves the replay buffer until the game actually closes, and locks WGC onto the detected game's `HWND` (`CreateForWindow`, falling back to monitor capture only if `CreateForWindow` fails) so background recordings capture the game window rather than other desktop apps.
- **Windows Media Foundation stability & AV1 compatibility:** Fixed intermittent `0xC0000005` crashes during `MFShutdown` teardown via process-lifetime `OnceLock` initialization and `MtaUsageGuard`, fixed `MfRuntime` drop order, fixed `0xC00D6D76` (`MF_E_UNSUPPORTED_D3D_TYPE`) on hybrid GPUs (e.g., RTX 3070 + Intel UHD 770), stripped `DKIF` IVF framing emitted by Intel QuickSync AV1 MFT, and added recovery backoff in `maybe_bg_recover_pipeline`.
- **Windows Editor fidelity:** Fixed decoded MF frame display-aperture cropping, preserved MP4 `elst` audio start delays in `decode_audio_tracks_mf`, and added pure-Rust streaming `ensure_fast_start_mp4` box relocation after `IMFSinkWriter::Finalize`.

### Changed
- Bumped workspace version and Windows/macOS packaging metadata from `0.3.0` to `0.3.1`.

## [0.3.0] - 2026-12-22

### Fixed
- **Non-destructive game auto-detection (Windows & macOS):** Launching a game, Alt-Tabbing, swapping between launcher/game windows, or exiting a splash screen no longer restarts capture or wipes the in-memory replay buffer. `AutoGame` now seamlessly tracks the active game tag and PID while keeping the replay buffer intact.
- **Windows WGC game-window reliability:** `CaptureTarget::AutoGame` now captures the monitor hosting the detected game (falling back to the primary monitor) instead of locking onto fragile game `HWND`s that can black-screen on Vulkan/OpenGL/exclusive-fullscreen/anti-cheat games or terminate capture when a splash window closes. Explicit `WindowHwnd` targets remain available.
- **Windows D3D11 GPU texture pool & HDR guard:** Added an 8-slot rotating GPU texture pool in `D3D11CaptureDevice` (eliminating 60 `CreateTexture2D` allocations/sec) and explicit one-time diagnostics when a non-BGRA8/HDR surface is delivered to WGC or `GpuVideoProcessor`.

### Added
- **Native macOS ScreenCaptureKit video capture:** Added a direct Objective-C `SCStream` video backend (`crates/capture/src/macos_sck.m` + `macos_sck.rs`) with instant `CGPreflightScreenCaptureAccess()` permission checks, GPU-scaled `CVPixelBuffer` capture (capped cleanly at 4K for `Source` preset), display enumeration via `SCShareableContent`, and automatic fallback to AVFoundation when unavailable.
- **Capture source & game allowlist Settings UI:** Added a **Capture source** picker (`Auto-detect game`, per-display resolution labels, and `Rescan`) plus a **Game allowlist** input field in **Settings → Capture & Encoder**.
- **Open-source repository readiness:** Added `CHANGELOG.md`, `CONTRIBUTING.md`, GitHub issue templates, and updated `README.md` with accurate platform default hotkeys and `v0.3.0` release instructions.

### Changed
- Bumped workspace version and Windows/macOS packaging metadata from `0.2.0` to `0.3.0`.
- Updated `README.md` default hotkey documentation (`F8` on Windows/Linux, `Ctrl+Shift+S` on macOS).

## [0.2.0] - 2026-12-16

### Added
- Native double-clickable Windows GUI executable (`windows_subsystem = "windows"`, embedded `.ico`, `PerMonitorV2` HiDPI manifest) and macOS `Cliprs.app` / `.dmg` bundler (`scripts/bundle-macos.sh`).
- Single-instance focus guard, persistent runtime/crash logging, live A/V editor preview (`cpal`), clip renaming, instant hotkey recorder, and About & Diagnostics panel.
- Native macOS ScreenCaptureKit system audio capture, `NSPanel` clip-saved HUD overlay, and de-clicked live audio preview.

## [0.1.0] - 2026-12-15

### Added
- Initial pure-Rust workspace (`common`, `capture`, `encoder`, `buffer`, `audio`, `editor`, `app`).
- Windows Graphics Capture + D3D11 + Media Foundation hardware H.264/HEVC encoding (NVENC / AMF / QuickSync).
- Lock-free / low-contention in-memory GOP-aligned ring buffer with zero disk writes during buffering and pure-Rust multi-track fast-start MP4 muxer.
- Multi-track WASAPI loopback/process-loopback/mic capture with pure-Rust RNNoise (`nnnoiseless`).
- Native `egui` desktop UI with Clip Library, timeline trimmer, Discord `< 9.5 MB` compressor, HUD overlay, and optional `nest.rip` OAuth 2.0 / API key uploads.
