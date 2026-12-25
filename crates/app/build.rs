//! Cargo build script embedding Windows application resources (`.ico` icon, `VERSIONINFO`
//! metadata, Common Controls v6 visual styles, and `PerMonitorV2` HiDPI manifest) into
//! `cliprs.exe` when building on a Windows host.
//!
//! When cross-checking `--target x86_64-pc-windows-msvc` from macOS or Linux, resource
//! compilation is cleanly skipped so `cargo check` / `cargo clippy` succeed without requiring
//! `rc.exe` or a MinGW windres cross-toolchain.

const WINDOWS_MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0" xmlns:asmv3="urn:schemas-microsoft-com:asm.v3">
  <assemblyIdentity version="@VERSION@" processorArchitecture="*" name="org.cliprs.cliprs" type="win32"/>
  <description>Lightweight native game clipper</description>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly>
  </dependency>
  <asmv3:application>
    <asmv3:windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
    </asmv3:windowsSettings>
  </asmv3:application>
</assembly>
"#;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/icon/cliprs.ico");
    println!("cargo:rerun-if-changed=src/macos_overlay.m");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();

    if target_os == "windows"
        && (cfg!(target_os = "windows") || std::env::var_os("WINDRES").is_some())
    {
        embed_windows_resources();
    }

    #[cfg(target_os = "macos")]
    if target_os == "macos" {
        compile_macos_overlay();
    }
}

#[cfg(target_os = "macos")]
fn compile_macos_overlay() {
    cc::Build::new()
        .file("src/macos_overlay.m")
        .flag("-fobjc-arc")
        .flag("-Wall")
        .flag("-Wextra")
        .compile("cliprs_macos_overlay");

    println!("cargo:rustc-link-lib=framework=AppKit");
    println!("cargo:rustc-link-lib=framework=CoreGraphics");
    println!("cargo:rustc-link-lib=framework=Foundation");
    println!("cargo:rustc-link-lib=framework=QuartzCore");
}

fn embed_windows_resources() {
    let version = env!("CARGO_PKG_VERSION");
    let assembly_version = format!(
        "{}.{}.{}.0",
        env!("CARGO_PKG_VERSION_MAJOR"),
        env!("CARGO_PKG_VERSION_MINOR"),
        env!("CARGO_PKG_VERSION_PATCH")
    );
    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/icon/cliprs.ico")
        .set("ProductName", "cliprs")
        .set("FileDescription", "Lightweight native game clipper")
        .set("OriginalFilename", "cliprs.exe")
        .set("InternalName", "cliprs")
        .set("FileVersion", version)
        .set("ProductVersion", version)
        .set_manifest(&WINDOWS_MANIFEST.replace("@VERSION@", &assembly_version));

    res.compile()
        .expect("failed to compile Windows resources (cliprs.ico, VersionInfo, DPI manifest)");
}
