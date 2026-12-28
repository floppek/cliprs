# cliprs Benchmarks

## v0.3.8 development build · Windows x86-64

### Background daemon comparison

| Windows release | CPU across logical processors | Mean private memory | Peak sampled private memory | Binary size |
| --- | ---: | ---: | ---: | ---: |
| 0.3.7 | 0.253% | 83.48 MiB | 83.72 MiB | `20,008,448` B (`19.08 MiB`) |
| 0.3.8 *(pre-NV12 build)* | 0.346% | 83.71 MiB | 83.77 MiB | `20,324,352` B (`19.38 MiB`) |

Current packaged `dist/cliprs-v0.3.8-windows-x86_64.exe` (rebuilt with native `MFVideoFormat_NV12`, clock-aware frame skipping, and capture pacing/WGC stability fixes): **`20,335,104` B (`19.39 MiB`, `+326,656` B / `+0.31 MiB` vs `0.3.7`)**, SHA-256: `787b602d09a93d68620e67b593b21a8349195270bccacddb7157e6f56ef04225`.

Each build ran once with a 6-second warm-up and a 15-second sample, using a generated 320×180 pattern at 30 FPS, software encoding, synthetic audio, and a 5-second replay buffer. The tray and global shortcuts were disabled. Memory was nearly identical (`+0.23 MiB` mean, `+0.05 MiB` peak). CPU measured slightly higher in this single short run (`0.346%` vs `0.253%`); a single synthetic sample cannot predict live gameplay performance. The 15-second background sample above was taken on the earlier pre-NV12 `v0.3.8` build (`20,324,352` B).

```powershell
./scripts/measure-background.ps1 -Executables 'dist/cliprs-v0.3.7-windows-x86_64.exe','dist/cliprs-v0.3.8-windows-x86_64.exe' -Seconds 15
```

### Editor high-motion playback decode (Windows Media Foundation `NV12` vs `RGB32`)

Release-mode benchmark over 120 high-motion frames (`max_width = 960` preview output):

| Clip | Before (`RGB32` + DSP + bilinear) | After (`NV12` + fused integer downscale) | Same-run bare `RGB32` `ReadSample` |
| --- | ---: | ---: | ---: |
| 1080p60 H.264 | 24.97 ms/f (40.1 fps) | **4.63 ms/f (216.2 fps)** (`NV12` read 2.53 ms + scale 2.10 ms) | 11.20 ms/f (89.3 fps) |
| 1440p60 H.264 | 45.24 ms/f (22.1 fps) | **6.13 ms/f (163.1 fps)** (`NV12` read 4.34 ms + scale 1.79 ms) | 22.49 ms/f (44.5 fps) |
| 1080p60 HEVC | 20.56 ms/f (48.6 fps) | **2.67 ms/f (374.7 fps)** (`NV12` read 1.95 ms + scale 0.72 ms) | 9.81 ms/f (101.9 fps) |

Host load varied ~2× between the earlier `Before` run and the `After` run; against the same-run bare `RGB32` `ReadSample` baseline (excluding conversion and scaling), the full `NV12` decode+convert+scale pipeline is **2.4×–3.7× faster** and **2.7×–6.2× faster** than 60 fps real-time.

### Capture pacing on 1440p @ 170 Hz (Windows `mf-h264-nvenc`, 5s `test-capture`)

| Run | Before | After |
| --- | --- | --- |
| `DXGI @ 60` (`primary`) | `298` frames, **`58.71 fps`**, frame 0 delta `126.32 ms` | **`300` frames, `59.98 fps`**, `p50=16.64 ms`, `max=18.66 ms` (`r_frame_rate=60/1`) |
| `WGC @ 240` (`testsrc2` 170 Hz) | `211` frames, `52.63 fps`, **`p50=17.68 ms`** | **`415` frames, `103.37 fps`, `p50=6.10 ms`** |
| `WGC @ 60` (`testsrc2` 170 Hz) | `268` frames, `52.95 fps`, `r_frame_rate=57/1`, `p50=17.7 ms` | **`285–288` frames, `56.66–57.14 fps`, `r_frame_rate=120/1`** *(software `ffplay` desktop `testsrc2` triggers event-driven DWM updates below 100% refresh; direct in-process `WGC@60` measured `drops=0`)* |

Full 60.0 fps WGC verification inside an actual GPU-rendered 144 Hz game requires live tester re-check.

## v0.3.7 development build · Windows x86-64

The recording pipeline used to collect all buffer statistics, including a new list of active audio tracks, when it needed only the current byte count. The new path reads that count directly under the same read lock.

| One million occupancy reads, median of five rounds | Time |
| --- | ---: |
| Previous path, `ring.stats().retained_bytes` | 162.55 ms |
| New path, `ring.retained_bytes()` | 33.33 ms |

This microbenchmark measures a single operation. It does not measure total recorder CPU usage. Both paths ran in the same optimized binary, with other build work on the machine.

The test also fed one simulated hour of timestamped video at 60 FPS plus three synthetic audio tracks through a 30-second replay buffer. All 60 one-minute checkpoints exported successfully. Retained packet payload was 1,114,830 bytes at every checkpoint. The simulation runs faster than real time and measures ring payload, not total process memory or GPU load.

```sh
cargo test --release -p cliprs-buffer replay_workload_benchmark -- --ignored --nocapture
```

### Background daemon comparison

| Windows release | CPU across logical processors | Mean private memory | Peak sampled private memory |
| --- | ---: | ---: | ---: |
| 0.3.6 | 0.49% | 83.48 MiB | 83.68 MiB |
| 0.3.7 | 0.37% | 83.81 MiB | 83.82 MiB |

Each build ran once with a 6-second warm-up and a 15-second sample, using a generated 320×180 pattern at 30 FPS, software encoding, synthetic audio, and a 5-second replay buffer. The tray and global shortcuts were disabled. CPU was lower in this run and memory was similar. This short synthetic comparison cannot predict live gameplay performance.

```powershell
./scripts/measure-background.ps1 -Executables 'dist/cliprs-v0.3.6-windows-x86_64.exe','target/release/cliprs.exe' -Seconds 15
```

### Local build storage

After rebuilding the Windows test suite and running Clippy, `target/debug` occupied 2.29 GiB with zero incremental files. This is a snapshot of a recently cleaned workspace. An older accumulated cache is not a comparable baseline.

## Previous releases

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
