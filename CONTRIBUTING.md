# Contributing to cliprs

Thanks for helping make `cliprs` a fast, lightweight, zero-bloat open-source game clipper!

## Prerequisites

- **Rust 1.95+** (via [rustup](https://rustup.rs/))
- **Windows 10/11 (primary target):** MSVC Build Tools + Windows SDK (`x86_64-pc-windows-msvc`). No FFmpeg DLLs required.
- **macOS (Apple Silicon):** Xcode Command Line Tools (for native ScreenCaptureKit + AppKit Objective-C shims). Optional `brew install ffmpeg` for VideoToolbox/x264 encoding and editor preview decoding.

## Local build storage

The dev and test profiles omit debug symbols and disable incremental compilation to keep `target/debug` smaller. Cargo still reuses unchanged dependencies. Rebuilding an edited crate may take longer.

To opt back in for a debugging session, set `CARGO_PROFILE_DEV_DEBUG=2` and `CARGO_INCREMENTAL=1`. For test debug symbols, set `CARGO_PROFILE_TEST_DEBUG=2`. These settings leave the release profile unchanged. Changing build settings can create another set of artifacts.

## Before Opening a Pull Request

Run the same checks enforced by GitHub Actions CI:

```bash
cargo fmt --all -- --check
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

When developing on macOS or Linux, also cross-check Windows COM/WinRT/D3D11/MF/WASAPI modules:

```bash
rustup target add x86_64-pc-windows-msvc
cargo check --workspace --all-targets --target x86_64-pc-windows-msvc
cargo clippy --workspace --all-targets --target x86_64-pc-windows-msvc -- -D warnings
```

## Guidelines

- Keep buffering strictly in-memory (**0 B/s disk writes** while buffering).
- Never introduce Electron, WebView, telemetry, or mandatory cloud accounts.
- Avoid unrequested stubs or `TODO` placeholders in core capture/encode/mux paths.
- Keep `crates/app` UI aligned with the design system tokens in `crates/app/src/ui/theme.rs` and reusable widgets in `crates/app/src/ui/components/`.
- Prefer small, focused commits with clear messages.

## Reporting Issues

When filing a bug report, please include:
- OS version, GPU model, and `cliprs` version (`cliprs --version`).
- Whether capture fell back to `Test pattern` or reported an error in **Settings → About & Diagnostics**.
- Relevant tail lines from `cliprs.log` (removing any personal paths or credentials first).
