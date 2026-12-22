# Changelog

All notable changes to `cliprs` are documented in this file.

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
