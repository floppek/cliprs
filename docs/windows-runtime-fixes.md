# Native Windows runtime findings — v0.3.0 (`472d6af`)

First native-Windows runtime report for `cliprs`. `README.md` documents the Windows column as
"Cross-compiled and `clippy -D warnings` verified cleanly from macOS. **Not yet runtime-tested on
native Windows hardware or with real games.**" This document records what that first run exposed,
what was fixed, and — just as importantly — what was *not* fixed and who verified what.

Three changes ship on top of `472d6af` (v0.3.0, still upstream `HEAD`; no rebase was needed):

| # | Commit | Area | Status |
|---|---|---|---|
| 1 | `fix(capture): make cc a host build-dependency so capture builds off macOS` | build | Fixed and verified |
| 2 | `fix(editor): stop setting MF_MPEG4SINK_MOOV_BEFORE_MDAT on the MPEG4 sink writer` | Media Foundation re-encode | Fixed; runtime verified by reporter only |
| 3 | `fix(capture): document WGC capture abort (0xC0000409)` | WGC screen capture | **Documentation only — not fixed** |

## Test environment

| | |
|---|---|
| OS | Windows 10 x64 (build 19045) |
| Toolchain | rustc 1.100.1, cargo 1.100.1, `x86_64-pc-windows-msvc` |
| MSVC | Visual Studio 2022 Build Tools (14.44.35207) + Windows SDK 10.0.26100.0 |
| GPU | AMD Radeon RX 6700 XT (AMD proprietary driver 26.11.2) |
| Displays | 2 × 2560×1440 |
| Audio | Realtek + USB headset; WASAPI loopback + capture both enumerate |

The fixes themselves were prepared and verified on **Linux x86_64** (rustc 1.100.1), which is where
this work ran. Windows runtime results are the reporter's. See
[Verification matrix](#verification-matrix).

---

## Change 1 — `cliprs-capture` did not compile on Windows or Linux

**File:** `crates/capture/Cargo.toml` (line 24), plus a two-line note in `crates/capture/build.rs`.

### Symptom

```
error[E0433]: cannot find module or crate `cc` in this scope
 --> crates/capture/build.rs:9:5
  |
9 |     cc::Build::new()
  |     ^^ use of unresolved module or unlinked crate `cc`
  |
  = help: if you wanted to use a crate named `cc`, use `cargo add cc` to add it to your `Cargo.toml`
```

```
error: could not compile `cliprs-capture` (build script) due to 1 previous error
```

The crate failed *before linking* on every non-macOS target, so this blocked the whole workspace
on Windows and Linux.

### Root cause

`crates/capture/build.rs` calls `cc::Build::new()` unconditionally in the body of `main()`. Rust
type-checks the whole function body regardless of the runtime guard above it:

```rust
let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
if target_os != "macos" {
    return;
}
```

`cc` was declared only as a macOS-target build-dependency, so it did not resolve anywhere else.

### Fix

```diff
-[target.'cfg(target_os = "macos")'.build-dependencies]
+[build-dependencies]
 cc = "1"
```

The runtime `CARGO_CFG_TARGET_OS` check is already correct and is left alone. A comment now records
why `cc` must be unconditional.

### The tempting wrong fix

Do **not** replace the runtime check with `#[cfg(target_os = "macos")] fn build_macos_sck()`.
Build scripts are compiled for the **host**, not the target, so a `cfg(target_os)` gate omits the
Objective-C bridge when cross-compiling *to* macOS and includes it when building *on* macOS for
another target — inverting the intent on exactly the platform the code exists for. That variant
fails with:

```
error[E0425]: cannot find function `build_macos_sck` in this scope
```

### Verification (Linux, performed here)

| Check | Result |
|---|---|
| `cargo build -p cliprs-capture` before the fix | fails with `E0433`, output above |
| `cargo build --release -p cliprs` after | `Finished \`release\` profile [optimized] target(s) in 3m 40s`, zero warnings |
| `cargo build -v -p cliprs-capture \| grep -iE 'macos_sck\|rustc-link-lib=framework'` | `OK: no macOS bridge or framework links in Linux build` |
| `git diff --stat Cargo.lock` | no output — `cc` was already locked as a macOS build-dep |

The third row is the check that separates this fix from the `cfg(target_os)` variant: the
Objective-C compile and the framework links must stay out of a Linux build.

### macOS

Unchanged by inspection only — **nobody verified macOS**. `build.rs` still early-returns unless
`CARGO_CFG_TARGET_OS == "macos"`, and `cc` is still declared (now unconditionally), so the bridge
still compiles on a macOS host. That is a code-reading claim, not a test result.

---

## Change 2 — every re-encode failed on Windows: `IMFSinkWriter::Finalize` → `0x80070005`

**File:** `crates/editor/src/compress.rs` (line 703 and line 844).

### Symptom

Both re-encoding entry points failed 100% of the time, because they share one sink-writer
configuration:

```
$ cliprs compress clip.mp4 --target-mb 1.0 --out out.mp4
Error: editor error: IMFSinkWriter::Finalize failed: Access is denied. (0x80070005)
$ cliprs trim clip.mp4 --start 0.4 --end 2.2 --precise --out out.mp4
Error: editor error: IMFSinkWriter::Finalize failed: Access is denied. (0x80070005)
```

The error path deletes its `.part.mp4`, so users lose the clip and get a message that reads like a
permissions problem even though the directory is fully writable (reproduced in `%TEMP%` and in the
user's own folders). The lossless `trim` path (pure-Rust muxer) was unaffected — only Media
Foundation re-encoding was dead.

### Root cause, isolated by ablation

`MF_MPEG4SINK_MOOV_BEFORE_MDAT` makes the MPEG-4 sink perform an extra copy/remux at `Finalize`.
That is only supported for the fragmented container; with `MFTranscodeContainerType_MPEG4` it fails.
Measured with a minimal standalone sink-writer probe:

| Container type | `MOOV_BEFORE_MDAT` | Finalize | Output file |
|---|---|---|---|
| `MPEG4` | 1 (upstream behaviour) | **fails `0x80070005`** | corrupt — `moov atom not found` |
| `MPEG4` | unset | OK | valid, `moov` after `mdat` |
| `FMPEG4` | 1 | OK | valid fragmented MP4 |

### Why not switch to `MFTranscodeContainerType_FMPEG4`

That is the combination Microsoft documents and it does fix `Finalize`, but it produces a
fragmented MP4 that cliprs' **own** pure-Rust demuxer cannot read:

```
$ cliprs compress clip.mp4 --target-mb 1.0 --out comp.mp4     # FMPEG4 build: succeeds
$ cliprs trim comp.mp4 --start 0 --end 1.0 --out out.mp4
Error: editor error: no supported video track (H.264/HEVC) found in 'comp.mp4'
```

An fMP4 "fix" would break the library and editor for the app's own output.

### Fix

```diff
-        MFVideoInterlace_Progressive, MF_MPEG4SINK_MOOV_BEFORE_MDAT, MF_MT_AAC_PAYLOAD_TYPE,
+        MFVideoInterlace_Progressive, MF_MT_AAC_PAYLOAD_TYPE,
```

```diff
             writer_attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
-            let _ = writer_attrs.SetUINT32(&MF_MPEG4SINK_MOOV_BEFORE_MDAT, 1);
```

Line 843 (`SetGUID(... MFTranscodeContainerType_MPEG4)`) is kept as-is; a comment where the deleted
line was explains why the attribute must not be set. The import removal shortened the adjacent
`use` list enough that `rustfmt` re-wrapped that block — the only formatting change in the diff, and
`cargo fmt --all -- --check` is clean.

### Tradeoff — a real regression worth stating

Output now has `moov` **after** `mdat`, i.e. no fast-start. Relative to the attribute's intent this
is a genuine regression for streaming/web playback.

Recommended follow-up (deliberately out of scope): after `Finalize`, remux to
`ftyp → moov → mdat` using `cliprs-buffer`'s existing pure-Rust fast-start muxer. That keeps both
fast-start *and* self-readability, which neither the attribute nor the fMP4 container can do alone.

### Runtime verification (Windows reporter — **not reproduced here**)

```
$ cliprs compress clip.mp4 --target-mb 1.0 --out comp.mp4
Output : comp.mp4 (980 KB)  · 1280x720 @ 30fps · Video 2.54 Mbps · Audio 128 kbps
Elapsed: 0.46s (attempts: 1)
$ cliprs trim clip.mp4 --start 0.4 --end 2.2 --precise --out prec.mp4
Mode   : precise (re-encoded)
Output : 1.9 MB · 54 video samples (2 keyframes), 2 audio tracks (168 samples)
$ ffprobe -> both outputs valid H.264 + AAC; durations 3.00s and 1.80s
$ cliprs trim comp.mp4 --start 0 --end 1.0   -> OK (app can read its own output)
$ ffprobe -v trace comp.mp4                  -> ftyp, mdat, moov
```

### Compile verification (Linux, performed here)

This path is `cfg(windows)`-gated, so it compiles out on Linux and can only be checked by
cross-compiling:

| Check | Result |
|---|---|
| `cargo check --workspace --all-targets --target x86_64-pc-windows-msvc -j 1` | success |
| `cargo clippy --workspace --all-targets --target x86_64-pc-windows-msvc -j 1 -- -D warnings` | clean |
| `grep -rn 'MF_MPEG4SINK_MOOV_BEFORE_MDAT' crates/` | only the explanatory comment; no code reference |
| `grep -n 'MFTranscodeContainerType_MPEG4' crates/editor/src/compress.rs` | still set at line 843 |

---

## Change 3 — real screen capture aborts the process (`0xC0000409`)

**Status: documented, not fixed. No behavioural change is claimed or shipped.**

### Symptom

```
$ cliprs test-capture --target primary --seconds 5 --window 4 --fps 30 --resolution 720p --out out.mp4
INFO cliprs_capture::windows::d3d11: created hardware D3D11 capture device feature_level="0xb100"
fatal runtime error: Rust cannot catch foreign exceptions, aborting
```

- Windows exit code **`0xC0000409`** (`STATUS_STACK_BUFFER_OVERRUN` / fast-fail).
- **No** error message, **no** `cliprs-crash.log`, **no** dialog — a silent process kill. The
  `install_panic_hook` never fires because this is not a Rust panic.
- Reproduces on every run; unaffected by the single-instance guard (reproduced with no other
  instance running).
- `--target test` (synthetic) is unaffected, which is why the existing CI/smoke path never caught it.

### Interpretation

A C++/WinRT projection threw an exception across the FFI boundary, which the Rust runtime refuses
to unwind; `panic = "abort"` in `[profile.release]` (`Cargo.toml:109`) turns it into a fail-fast.
So the code is *not* reaching the `?`-error paths that `start()` carefully handles.

`--release` hides the panic text; a debug build (`cargo build -p cliprs` — the dev profile keeps
`panic = "unwind"`) is what surfaced `fatal runtime error: Rust cannot catch foreign exceptions,
aborting`.

### Localization

The last successful log line is emitted near the end of `D3D11CaptureDevice::new()` in
`crates/capture/src/windows/d3d11.rs` (~line 122), so the crash is after that point — inside
`start()` in `crates/capture/src/windows/wgc.rs` (~lines 273-350) or in `from_parts()`
(`d3d11.rs` ~lines 148-168).

Untested candidates, in execution order:

1. `from_parts()`: `CreateDirect3D11DeviceFromDXGIDevice` / `inspectable.cast()` (`d3d11.rs` ~150-154)
2. `WinRtGuard::initialize_mta()` (`wgc.rs` ~line 284)
3. `GraphicsCaptureSession::IsSupported()` (`wgc.rs` ~line 286)
4. `resolve_capture_item()` → `windows_core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()`
   and `CreateForMonitor` (`wgc.rs` ~lines 588-600)
5. `Direct3D11CaptureFramePool::CreateFreeThreaded` (`wgc.rs` ~line 298)
6. `pool.CreateCaptureSession` (`wgc.rs` ~line 305)
7. `session.SetIsCursorCaptureEnabled` / `SetIsBorderRequired` (`wgc.rs` ~lines 313-323)

Candidates 7 are the most suspicious: they are wrapped in `if let Err(err) = ...`, but a **thrown**
C++/WinRT exception cannot become an `Err` — it aborts before the guard can handle it. These are
documented as unavailable on older Windows builds, which is exactly the case the code intends to
tolerate gracefully and instead crashes on.

### What shipped

Only a `//!` module-documentation block in `crates/capture/src/windows/wgc.rs` recording the
symptom, the exit code, the localization, the candidate list, and the next step. `start()` is
untouched.

Deliberately **not** done:

- No speculative restructuring of `start()`.
- No `catch_unwind` / process-abort guard / silenced panic hook. The abort happens in foreign code,
  so none of those address it.
- No blind edit to `wgc.rs` to make the issue feel resolved. A thrown C++/WinRT exception cannot be
  turned into an `Err` by wrapping the call, which is why "wrap the `SetIs*` setters" is only
  acceptable *with* marker evidence.

### Next step

Put `eprintln!`/`tracing::error!` markers between the calls above (or set
`RUST_LOG=cliprs_capture=debug` — no debug lines appear today, which already narrows it), rebuild
**debug**, rerun, and see which marker is last.

### Acceptance criteria

`cliprs test-capture --target primary` either completes and writes a valid MP4, or returns a
readable error. It must never abort the process.

---

## Minor observations (no fix claimed)

1. **Duplicate encoder enumeration.** `cliprs info` lists each AMD encoder twice:

   ```
   - AMDh264Encoder [HW] (mf-h264-amf, vendor: AMD AMF)
   - AMDh264Encoder [HW] (mf-h264-amf, vendor: AMD AMF)
   ```

   Same for `AMDh265Encoder`. Likely in `crates/encoder/src/windows/enumerate.rs`
   (`available_all_mf_encoders` line 75 → `enumerate_mfts_with_flags` line 180): `MFTEnumEx`
   returns the AMF MFT more than once across flag passes and results are not de-duplicated by
   CLSID. **Unconfirmed** — not investigated here.

2. **Compress drops audio tracks silently.** `compress --target-mb 1.0` on a 2-audio-track clip
   reported `Audio 128 kbps (1 track(s))`. The mixdown is presumably intentional (Discord ceiling),
   but the summary does not say a track was dropped. Consider logging it.

---

## Verification matrix

| Claim | Verified by | Where / how |
|---|---|---|
| `cliprs-capture` fails to build off macOS | me, on Linux | `cargo build -p cliprs-capture` → `E0433` at `build.rs:9:5` |
| Workspace builds after Change 1 | me, on Linux | `cargo build --release -p cliprs` → success, zero warnings |
| No macOS bridge in non-macOS build | me, on Linux | `cargo build -v -p cliprs-capture \| grep macos_sck` → no match |
| Lockfile unchanged | me, on Linux | `git diff --stat Cargo.lock` → empty |
| Change 2 type-checks for Windows | me, on Linux | `cargo check --workspace --all-targets --target x86_64-pc-windows-msvc -j 1` |
| Windows clippy gate stays clean | me, on Linux | `cargo clippy ... --target x86_64-pc-windows-msvc -- -D warnings` |
| `Finalize` failure and its ablation | **Windows reporter only** | probe matrix above — *not reproduced by me* |
| `compress` / `trim --precise` succeed | **Windows reporter only** | command output above — *not reproduced by me* |
| WGC abort `0xC0000409` | **Windows reporter only** | debug-build message + exit code — *not reproduced by me* |
| macOS unaffected | **nobody** | inspection only — labelled as such |

## What remains unverified

- macOS — not built, not run, not inspected beyond reading `build.rs`.
- Live gameplay capture.
- WASAPI capture under load.
- The HUD overlay.
- Tray behaviour.
- nest.rip upload.
- The GUI capture button, game detection, and Discord upload were **not** tested.

The Change 3 WGC abort (above) remains an open, unfixed defect.

## Reproducing this on Linux

```bash
sudo apt-get update
sudo apt-get install -y pkg-config libasound2-dev libssl-dev ffmpeg

cargo build --release -p cliprs
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace

rustup target add x86_64-pc-windows-msvc
cargo check  --workspace --all-targets --target x86_64-pc-windows-msvc -j 1
cargo clippy --workspace --all-targets --target x86_64-pc-windows-msvc -j 1 -- -D warnings
```

### Environment notes from this run

- The Windows cross-check needs `-j 1` in a memory-constrained container; the full workspace with
  the `windows` crate's feature set otherwise OOM-kills `rustc` (`signal: 9, SIGKILL`). This is a
  host resource limit, not a defect in the diff.
- `ffmpeg` is required for the app-crate audio tests; without it four tests fail with
  `Muxer("audio track 1 uses raw PCM; encode to AAC or Opus before MP4 muxing")`. The repo's Linux
  CI job installs it explicitly.
- `pipeline::tests::pipeline_buffers_in_memory_and_exports_playable_mp4` still fails where there is
  no sound card (`assertion failed: live_stats.audio_packets_encoded > 0`, and no `/proc/asound`
  exists). Pre-existing and environmental: it reproduces identically with Change 2 stashed.
