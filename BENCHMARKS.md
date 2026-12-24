# cliprs Benchmarks

Real measurements from the released **`cliprs v0.3.2`** single-file Windows binary (`19.33 MiB`, no bundled FFmpeg DLLs for MP4), plus an earlier macOS Apple Silicon baseline.

---

## Highlights (`v0.3.2` · Windows 11)

- **Background tray idle:** **`2.8 MiB` private RAM** (`14.9 MiB` working set) · **`0.00%` CPU** · **`0 B/s` disk writes**
- **Live 1080p NVENC buffering (H.264 / HEVC):** **`0.12–0.24%` CPU** · **`83–91 MiB` working set** · **`0 B` disk writes** while buffering
- **Instant clip save:** **`5.8–14.6 ms`** (MP4 & WebM)
- **Lossless MP4 trim (pure Rust):** **`10.8 ms`**

---

## Test Machine (Windows 11)

| Spec | Value |
| --- | --- |
| **Binary** | `cliprs v0.3.2` (`20,268,544` B / `19.33 MiB`, SHA-256 `91300e44...bfd81a`) |
| **OS** | Windows 11 Pro (Build `26300`) |
| **CPU** | Intel Core i5-13600K (`20` logical cores) |
| **RAM** | `31.8 GiB` |
| **GPU (Primary)** | NVIDIA GeForce RTX 3070 (driver `32.0.16.1656`) |
| **GPU (Secondary)** | Intel UHD Graphics 770 (driver `32.0.101.7085`) — used for HW AV1 |

---

## Idle Usage (8s window after 4s warmup)

| Mode | Working Set | Private Bytes | CPU | Disk Read | Disk Write | Other I/O |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| **Tray daemon (`--minimized`)** | `14.9 MiB` | `2.8 MiB` | `0.00%` | `0 B/s` | `0 B/s` | `110 B/s` |
| **Open GUI (DX12 `wgpu`, idle)** | `233.5 MiB` | `433.7 MiB` | `0.00%` | `0 B/s` | `0 B/s` | `137 B/s` |

> The open GUI stays heavier because Windows maps DirectX 12 and NVIDIA shader/driver DLLs (`nvgpucomp64.dll`, `nvwgf2umx.dll`) inside the process. While idle in the background, the window stops periodic redraws.

---

## Live Capture & Buffering (`v0.3.2` · `test-capture --target primary`)

Captured on the primary `1920×1080` monitor with live audio (Game/System + Microphone). On a mostly static desktop, Windows Graphics Capture only emits changed frames (~26–28 fps effective in these runs); high-motion games deliver the full 60 fps and higher encoded buffer sizes.

| Profile | Encoder Path | Window | Peak WS | Peak Private | Avg CPU | Buffer RAM | Save Latency | File Writes While Buffering |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| **H.264 1080p60 · 10 Mbps** | `mf-h264-nvenc` (zero-copy) | `15s` | `83.0 MiB` | `195.3 MiB` | **`0.12%`** | `2.20 MiB` | **`7.16 ms`** | **`0 B`** (no file created) |
| **H.264 1080p60 · 16 Mbps** | `mf-h264-nvenc` (zero-copy) | `30s` | `85.8 MiB` | `199.7 MiB` | **`0.24%`** | `4.48 MiB` | **`11.31 ms`** | **`0 B`** (no file created) |
| **HEVC 1080p60 · 12 Mbps** | `mf-hevc-nvenc` (zero-copy) | `15s` | `90.8 MiB` | `202.7 MiB` | **`0.13%`** | `6.71 MiB` | **`14.61 ms`** | **`0 B`** (no file created) |
| **AV1 1080p60 · 12 Mbps** | `mf-av1-quicksync` (dual-GPU staged) | `10s` | `215.6 MiB` | `304.4 MiB` | `3.79%` | `3.20 MiB` | **`5.79 ms`** | **`No file created`*** |

*\*Windows `GetProcessIoCounters().WriteTransferCount` also counts anonymous pipe IPC — for AV1/WebM, the `3.0 MB` counter comes from streaming PCM audio into the `ffmpeg`/`libopus` encoder pipe, not disk writes. No `.webm` or `.part` file exists until save.*

---

## Clip Editing & Export (`v0.3.2` · in-process elapsed time)

| Operation | Backend | Output | Elapsed |
| --- | --- | ---: | ---: |
| **Lossless MP4 trim** (10 s clip, keyframe-aligned) | Pure Rust (zero FFmpeg) | `1.46 MiB` | **`10.76 ms`** |
| **Compress for Discord** (`< 9.5 MB` target, 15 s input) | Native Media Foundation (1 pass) | `3.38 MiB` | **`1.70 s`** |
| **WebM (AV1) → MP4 trim** (5 s re-encode) | FFmpeg | `0.13 MiB` | **`404.97 ms`** |

---

## Earlier Baseline (macOS Apple Silicon)

Measured earlier via `./scripts/benchmark.sh` on **macOS `aarch64` (10 logical CPUs)** with a `12.11 MiB` release binary (`SyntheticCaptureBackend` 720p30 + VideoToolbox HW H.264 + 2× AAC 48 kHz + RNNoise):

| Metric | 12s Window (720p30, 8 Mbps) | 15s Window (720p30, 8 Mbps) |
| --- | ---: | ---: |
| **Peak Ring Buffer RAM** | `9.37 MiB` (6 GOPs) | `12.41 MiB` (8 GOPs) |
| **`cliprs` Sampled Peak RSS** | `34.75 MiB` | `41.56 MiB` |
| **OS Peak RSS (incl. VideoToolbox & AAC)** | `59.62 MiB` | `59.73 MiB` |
| **Average CPU Overhead** | `0.61%` normalized | `0.61%` normalized |
| **Disk Writes While Buffering** | `0 B/s` | `0 B/s` |
| **Async Clip Save Latency** | `22.61 ms` | `26.35 ms` |

---

## Reproduce

### Windows 10/11 (PowerShell)

```powershell
.\scripts\benchmark.ps1
# Custom profile:
.\scripts\benchmark.ps1 -Windows @(15, 30, 60) -Fps 60 -Resolution 1080p -BitrateKbps 10000 -Target primary
```

### macOS (Bash)

```bash
./scripts/benchmark.sh
# Custom profile (or --skip-build if target/release/cliprs is already built):
./scripts/benchmark.sh --seconds 15 --window 15 --fps 30 --resolution 720p --bitrate-kbps 8000
```
