fn main() {
    println!("cargo:rerun-if-changed=src/macos_sck.m");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "macos" {
        return;
    }

    // Build scripts compile for the host, so `cc` must be available on every platform; the
    // target-OS check above keeps the Objective-C bridge macOS-only.
    cc::Build::new()
        .file("src/macos_sck.m")
        .flag("-fobjc-arc")
        .flag("-Wall")
        .flag("-Wextra")
        .compile("cliprs_macos_capture_sck");

    println!("cargo:rustc-link-lib=framework=ScreenCaptureKit");
    println!("cargo:rustc-link-lib=framework=CoreMedia");
    println!("cargo:rustc-link-lib=framework=CoreVideo");
    println!("cargo:rustc-link-lib=framework=CoreGraphics");
    println!("cargo:rustc-link-lib=framework=Foundation");
    println!("cargo:rustc-link-lib=framework=AppKit");
}
