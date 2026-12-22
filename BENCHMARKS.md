# cliprs Benchmarks & Resource Budgets

`cliprs` is engineered from the ground up to eliminate the memory bloat, background CPU spikes, and continuous SSD wear common in Electron/WebView game clippers.

## Target Resource Budgets (Windows 10/11 Primary Target)

| Metric | `cliprs` Target | How It Is Achieved |
| --- | --- | --- |
| **Idle / Buffering RAM** | **< 80 MB** (default 30s–60s replay) | Compressed H.264/HEVC + AAC `bytes::Bytes` packets only; zero uncompressed frames retained; hard `max_memory_mb` cap with whole-GOP eviction. |
| **CPU Overhead** | **< 2%** (modern desktop CPU) | Zero-copy Windows GPU path: WGC `ID3D11Texture2D` -> D3D11 Video Processor (`BGRA8 -> NV12`) -> Media Foundation hardware MFT (NVENC / AMF / QuickSync). |
| **Disk Writes While Buffering** | **0 B/s** | Strictly in-memory GOP-aligned ring buffer (`ReplayRingBuffer`). Filesystem is touched only when the user saves a clip or edits settings. |
| **Clip Save Latency** | **< 1,000 ms** (target < 100 ms) | Non-blocking O(N) `Bytes` refcount snapshot handed to background `cliprs-muxer` pure-Rust fast-start ISO BMFF writer. |
| **Lossless Trim Latency** | **< 1,000 ms** (target < 100 ms) | Pure-Rust ISO BMFF demux + keyframe-aligned stream copy without re-encoding. |
| **Binary Footprint** | **Single native executable** | Thin-LTO stripped Rust binary (`cliprs.exe`), zero Electron/WebView runtime, zero bundled FFmpeg DLLs on Windows. |

### Ring Buffer Memory Scaling Reference

Estimated encoded packet RAM across replay window lengths (excluding ~12–18 MB base native Rust runtime RSS):

| Replay Window | Video Bitrate | Audio (2× AAC 192 kbps) | Encoded Buffer RAM | Estimated Total RSS |
| --- | --- | --- | --- | --- |
| 15 seconds | 8 Mbps | 384 kbps | ~15.7 MB | ~30–34 MB |
| 30 seconds | 10 Mbps | 384 kbps | ~38.9 MB | ~52–57 MB |
| 60 seconds | 8 Mbps | 384 kbps | ~62.9 MB | ~75–80 MB |
| 120 seconds | 8 Mbps | 384 kbps | ~125.8 MB | ~140 MB *(opt-in)* |

---

## Measured Local Baseline (macOS Apple Silicon — Final Multi-Track A/V + Native GUI Release Binary)

Captured locally via `./scripts/benchmark.sh` on **macOS `aarch64` (10 logical CPUs)** using the final stripped single-file release binary (`target/release/cliprs`, thin LTO — including full `eframe`/`egui` native GUI, pure-Rust RNNoise, multi-track audio engine, and pure-Rust MP4 demuxer/trimmer), real-time synthetic 720p30 BGRA frame rendering (`SyntheticCaptureBackend`), Apple VideoToolbox hardware H.264 encoding (`ffmpeg-h264-videotoolbox`), 2 simultaneous AAC-LC 48 kHz stereo audio tracks (Game/System + RNNoise-denoised Microphone), strictly in-memory `ReplayRingBuffer`, and pure-Rust fast-start ISO BMFF MP4 muxing:

| Benchmark Metric | 12s Window (720p30, 8 Mbps, 2× AAC) | 15s Window (720p30, 8 Mbps, 2× AAC) | Budget Check |
| --- | --- | --- | --- |
| **Release Binary Size (incl. GUI/RNNoise/Editor)** | `12.11 MiB` (`12,700,656` bytes) | `12.11 MiB` (`12,700,656` bytes) | Single native binary |
| **Peak Ring Buffer RAM** | `9.37 MiB` (`9,820,750` bytes, 6 GOPs) | `12.41 MiB` (`13,008,234` bytes, 8 GOPs) | Strictly bounded |
| **`cliprs` Sampled Peak RSS** | `34.75 MiB` | `41.56 MiB` | **< 80 MB PASS** |
| **OS Peak RSS (incl. VideoToolbox & AAC children)** | `59.62 MiB` | `59.73 MiB` | **< 80 MB PASS** |
| **Average CPU Overhead** | `0.61%` normalized (`6.14%` of 1 core, incl. CPU frame synthesis & RNNoise) | `0.61%` normalized (`6.06%` of 1 core) | **< 2% PASS** |
| **Disk Writes During Buffering** | `0 B/s` (`PASS` — neither `.mp4` nor `.mp4.part` created) | `0 B/s` (`PASS`) | **0 B/s PASS** |
| **Async Clip Save Latency** | `22.61 ms` total (`22.50 ms` muxer I/O) | `26.35 ms` total (`26.18 ms` muxer I/O) | **< 1,000 ms PASS** |
| **Output MP4 Size** | `9.16 MiB` (360 video frames, 6 IDR keyframes, 2 audio tracks / 1,134 AAC samples) | `12.15 MiB` (450 video frames, 8 IDR keyframes, 2 audio tracks / 1,422 AAC samples) | Playable multi-track fast-start MP4 |

> **Note on Windows vs. macOS measurements**: On Windows 10/11, WGC capture and Media Foundation hardware MFT encoding run in-process directly on GPU surfaces (`ID3D11Texture2D` -> `IMFDXGIDeviceManager`), eliminating both the synthetic CPU BGRA renderer and the macOS `ffmpeg` pipe subprocess. Consequently, Windows hardware-accelerated RSS and CPU overhead are expected to stay even lower than the macOS subprocess baseline.

---

## Reproducing Benchmarks

### Windows 10/11 (PowerShell)

Measures `cliprs.exe` idle daemon RSS/CPU, 15s/30s/60s replay-buffer `WorkingSet64` / `PrivateMemorySize64`, CPU %, exact Win32 `GetProcessIoCounters` write bytes/sec during buffering, and async save latency:

```powershell
.\scripts\benchmark.ps1
# Custom profile:
.\scripts\benchmark.ps1 -Windows @(15, 30, 60) -Fps 60 -Resolution 1080p -BitrateKbps 10000 -Target primary
```

### macOS / Linux (Bash)

Builds `--release`, measures sampled RSS + OS peak RSS (`/usr/bin/time`), CPU %, 0-disk-write assertion while buffering, and async save latency:

```bash
./scripts/benchmark.sh
# Custom profile (or --skip-build if target/release/cliprs is already built):
./scripts/benchmark.sh --seconds 15 --window 15 --fps 30 --resolution 720p --bitrate-kbps 8000
```
