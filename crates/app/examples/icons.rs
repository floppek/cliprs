//! Regenerate the platform icons with `cargo run --release -p cliprs --example icons`.
use std::{fs::File, path::Path};

use cliprs::generate_tray_icon_rgba;
use image::{
    codecs::ico::{IcoEncoder, IcoFrame},
    ColorType, ImageResult,
};

fn main() -> ImageResult<()> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/icon");
    let mut frames = Vec::new();
    for size in [16, 20, 24, 32, 40, 48, 64, 128, 256, 1024] {
        let (pixels, w, h) = generate_tray_icon_rgba(size, true);
        if size <= 256 {
            frames.push(IcoFrame::as_png(&pixels, w, h, ColorType::Rgba8.into())?);
        }
        if matches!(size, 64 | 1024) {
            image::save_buffer(
                dir.join(format!("cliprs_{size}.png")),
                &pixels,
                w,
                h,
                ColorType::Rgba8,
            )?;
        }
    }
    IcoEncoder::new(File::create(dir.join("cliprs.ico"))?).encode_images(&frames)
}
