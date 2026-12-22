# cliprs Architecture

`cliprs` is an open-source, native Rust game clipping and instant-replay application (MIT OR Apache-2.0 dual-licensed). It is designed as a lightweight, zero-login, zero-telemetry alternative to Medal.tv and Outplayed with Windows 10/11 (`x86_64-pc-windows-msvc`) as the primary target and clean backend abstractions for macOS (ScreenCaptureKit / local E2E verification) and Linux (PipeWire / VAAPI).

## Design Constraints & Performance Budget

| Metric | Target | Enforcement Mechanism |
| --- | --- | --- |
| Idle / Buffering RAM | **< 80 MB** (default 30–60s @ 1080p60 8–12 Mbps) | Encoded packets stored in-memory as compact `bytes::Bytes` slices; zero uncompressed YUV/BGRA frames retained in ring buffer. Configurable `max_memory_mb` hard cap. |
| CPU Overhead (Windows) | **< 2%** on modern desktop CPUs | Zero-copy GPU pipeline: WGC `ID3D11Texture2D` -> DXGI `IMFDXGIDeviceManager` -> Media Foundation Hardware MFT (NVENC / AMF / QuickSync). No CPU pixel readback during normal operation. |
| Disk I/O While Buffering | **0 bytes/sec** | Strictly in-memory GOP-aligned ring buffer. Disk is touched **only** when the user saves a clip (or explicitly updates config). |
| Runtime Dependencies | **Zero external DLLs** on Windows | Uses official `windows` crate (WGC, D3D11, DXGI, Media Foundation, WASAPI), pure-Rust ISO BMFF MP4 muxing/demuxing, pure-Rust `nnnoiseless` (RNNoise), and native `eframe`/`egui` + `tray-icon` + `global-hotkey`. |
| Privacy & Distribution | **Zero accounts / zero telemetry** | Local-only storage (`%USERPROFILE%\Videos\cliprs`), TOML config, no WebView/Electron, no outbound network calls. |

### Memory Budget Breakdown (Default Profile: 1080p60, 10 Mbps H.264, 30s–60s Replay)

- **Encoded video stream**:
  - 30s @ 10 Mbps ≈ 37.5 MB; 60s @ 8 Mbps ≈ 60.0 MB (user-configurable duration/bitrate).
  - Pre-allocated GOP index (`VecDeque<GopChunk>`) adds < 256 KB overhead.
- **Encoded multi-track audio** (up to 3 AAC-LC tracks @ 192 kbps each):
  - 30s × 3 tracks ≈ 2.1 MB; 60s × 3 tracks ≈ 4.3 MB.
- **Native Rust runtime + capture/encoder threads + tray icon** (UI window closed/minimized to tray):
  - ~12–18 MB RSS (D3D11 frame pool holds at most 2–3 GPU-resident swap textures; `eframe` window is only materialized on demand or kept parked).
- **Total idle/buffering RSS** (30s @ 10 Mbps or 60s @ 8 Mbps): **~52–78 MB**, staying comfortably under the 80 MB ceiling while writing **0 B/s** to disk.

## End-to-End Media Pipeline

```text
+---------------------------------------------------------------------------+
|                         CAPTURE & AUDIO THREADS                           |
+------------------------------------+--------------------------------------+
| Video (cliprs-capture)             | Audio (cliprs-audio)                 |
|  Windows: WGC Direct3D11Capture    |  Track 1: WASAPI Loopback / Process  |
|           FramePool ->             |           Loopback (Game/System)     |
|           ID3D11Texture2D (GPU)    |  Track 2: WASAPI Capture (Mic)       |
|  Cross-platform / Test:            |           -> nnnoiseless (RNNoise)   |
|           CpuBgra test generator   |  Track 3: WASAPI Process Loopback    |
|                                    |           (Voice Chat / Discord)     |
+------------------+-----------------+------------------+-------------------+
                   | CapturedFrame                      | AudioPcmFrame (f32)
                   | (D3D11TextureHandle / CpuBgra)     |
                   v                                    v
+------------------------------------+--------------------------------------+
| Video Encoder (cliprs-encoder)     | Audio Encoder (cliprs-audio / enc)   |
|  Windows: Media Foundation         |  Windows: MF AAC-LC Hardware/OS MFT  |
|           IMFTransform Hardware    |  Cross-platform / Test:              |
|           MFT (NVENC / AMF / QSV)  |           ADTS/AAC or PCM framing    |
|           bound to shared          |                                      |
|           IMFDXGIDeviceManager     |                                      |
|           (H.264 / HEVC, 2s GOP)   |                                      |
|  Fallback/Test: Annex-B / ffmpeg   |                                      |
+------------------+-----------------+------------------+-------------------+
                   | EncodedVideoPacket                 | EncodedAudioPacket
                   +-----------------+------------------+
                                     | crossbeam-channel (bounded)
                                     v
+---------------------------------------------------------------------------+
|              GOP-ALIGNED IN-MEMORY RING BUFFER (cliprs-buffer)            |
|  - Groups video packets into complete GOPs starting on IDR keyframes      |
|  - Synchronizes audio packets by monotonic microsecond PTS                |
|  - Evicts oldest whole GOP when duration or max_memory_mb ceiling is hit  |
|  - ZERO disk writes during continuous capture                             |
+------------------------------------+--------------------------------------+
                                     | On Save-Clip Hotkey (snapshot Arc/Bytes,
                                     | O(N) refcount clone — non-blocking!)
                                     v
+---------------------------------------------------------------------------+
|            ASYNC PURE-RUST ISO BMFF MP4 MUXER (cliprs-buffer)             |
|  - Runs on background I/O worker thread so capture never stalls           |
|  - Writes ftyp + moov (fast-start) or mdat + moov with:                   |
|      * Track 1: avc1 (H.264) or hvc1 (HEVC) video                         |
|      * Track 2..N: mp4a (AAC-LC) independent audio tracks                 |
|  - Emits ClipMetadata + optional thumbnail & save chime                   |
+------------------------------------+--------------------------------------+
                                     |
                                     v
+---------------------------------------------------------------------------+
|          NON-DESTRUCTIVE CLIP EDITOR & SHELL (cliprs-editor / app)        |
|  - Pure-Rust MP4 demuxer + keyframe-aligned lossless trim/remux           |
|  - Multi-track volume/mute metadata & export mixdown                      |
|  - System tray (`tray-icon`), global hotkeys (`global-hotkey`),           |
|    native UI library/settings/trimmer (`eframe` / `egui`)                 |
+---------------------------------------------------------------------------+
```

## Crate Dependency Graph

```text
                        +---------------+
                        | cliprs-common |  (types, config, errors, traits)
                        +-------+-------+
                                ^
        +-----------+-----------+-----------+-----------+
        |           |           |           |           |
+-------+-------+ +-+-----------+-+ +-------+-------+ +-+-----------+
|cliprs-capture | |cliprs-encoder | | cliprs-buffer | |cliprs-audio |
| (WGC/D3D11 +  | | (MF MFT H264/ | | (GOP ring buf | | (WASAPI +   |
|  game detect) | |  HEVC + test) | |  + MP4 muxer) | |  RNNoise)   |
+-------+-------+ +-------+-------+ +-------+-------+ +------+------+
        |                 |                 ^                |
        |                 |         +-------+-------+        |
        |                 |         | cliprs-editor |        |
        |                 |         | (MP4 demux,   |        |
        |                 |         |  trim, remux) |        |
        |                 |         +-------+-------+        |
        |                 |                 |                |
        +-----------------+--------+--------+----------------+
                                   |
                                   v
                            +------+------+
                            |   cliprs    |  (crates/app: CLI, pipeline
                            |  (binary)   |   orchestrator, tray, hotkeys,
                            +-------------+   egui library/editor/settings)
```

## Cross-Platform Strategy

1. **Windows 10/11 (`x86_64-pc-windows-msvc`)**: Full zero-copy native implementation using official `windows 0.101.0` bindings (WGC, D3D11, DXGI, Media Foundation hardware MFTs, WASAPI loopback + process loopback, Win32 clipboard, registry autostart, `PlaySoundW`).
2. **macOS / Linux**: All shared types, config, ring buffer, ISO BMFF MP4 muxer/demuxer, RNNoise denoiser, clip trimmer, CLI, and `egui` UI compile and run natively. A deterministic synthetic `TestPattern` capture backend + H.264/AAC test pipeline allows full end-to-end verification of playable multi-track MP4 files on macOS without Windows hardware, while leaving clean trait entry points for future ScreenCaptureKit and PipeWire/VAAPI backends.

## Verified Crate Versions

All versions verified against crates.io for Rust 1.100.0 (workspace MSRV 1.95) and cross-checked cleanly for both native `aarch64-apple-darwin` and `x86_64-pc-windows-msvc` with zero C build-script failures:

| Crate | Version | Role | Platform Scope |
| --- | --- | --- | --- |
| `windows` | `0.101.0` | WGC, D3D11, DXGI, Media Foundation, WASAPI, Shell, Registry | `cfg(windows)` |
| `windows-core` | `0.101.0` | COM/WinRT core types, `Error`, `#[implement]` proc-macros | `cfg(windows)` |
| `eframe` | `0.38.1` | Native desktop windowing & rendering host for `egui` | All |
| `egui` | `0.38.1` | Immediate-mode native GUI (library, trimmer, settings) | All |
| `egui_extras` | `0.38.1` | Image loaders and layout extras for `egui` | All |
| `tray-icon` | `0.28.0` | Native system tray icon and context menu | All |
| `global-hotkey` | `0.11.0` | System-wide hotkeys (save clip, toggle record, mute) | All |
| `nnnoiseless` | `0.5.2` | Pure-Rust RNNoise real-time microphone noise suppression | All |
| `serde` | `1.0.230` | Serialization for config and clip metadata | All |
| `serde_json` | `1.0.157` | Sidecar metadata and structured CLI output | All |
| `toml` | `1.2.3` | Human-editable TOML configuration persistence | All |
| `thiserror` | `2.0.21` | Typed error definitions (`ClipError`) | All |
| `tracing` | `0.1.45` | Structured diagnostics and performance spans | All |
| `tracing-subscriber` | `0.3.24` | Log formatting and `RUST_LOG` env filtering | All |
| `clap` | `4.6.10` | CLI flags and subcommands (`run`, `doctor`, `trim`, etc.) | All |
| `crossbeam-channel` | `0.5.17` | Lock-free bounded MPSC queues between media threads | All |
| `parking_lot` | `0.13.0` | Low-overhead mutexes/rwlocks for ring buffer snapshots | All |
| `directories` | `6.0.0` | Standard OS config and Videos folder discovery | All |
| `bytes` | `1.12.2` | Zero-copy ref-counted packet payloads (`Bytes`, `BytesMut`) | All |
| `image` | `0.25.10` | Pure-Rust PNG/JPEG/ICO handling (thumbnails & tray icon) | All |
| `chrono` | `0.4.46` | UTC clip timestamps and filenames | All |
| `rfd` | `0.18.0` | Native OS file/folder picker dialogs | All |
| `tempfile` | `3.27.0` | Temporary directories for unit/integration tests | Dev |
