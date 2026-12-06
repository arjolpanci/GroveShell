//! Generates a multi-resolution `.ico` from `media/logo.png` at build time
//! and embeds it as this exe's resource ID 1 (both the file's own icon and,
//! loaded at runtime via `LoadImageW(.., PCWSTR(1 as _), ..)`, the tray
//! icon and settings-window title-bar icon). Generating this at build time
//! rather than committing a binary `.ico` avoids needing an external
//! image-conversion tool in this repo's toolchain.

use std::path::Path;

const ICON_SIZES: &[u32] = &[16, 32, 48, 256];
/// Side of the About page's logo, in pixels: 64 logical at up to 200%.
pub const ABOUT_LOGO: u32 = 128;

fn main() {
    if std::env::var("CARGO_CFG_WINDOWS").is_err() {
        return;
    }

    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set");
    let logo_path = Path::new(&manifest_dir).join("../../media/logo.png");
    println!("cargo:rerun-if-changed={}", logo_path.display());

    let source = image::open(&logo_path)
        .unwrap_or_else(|e| panic!("failed to open {}: {e}", logo_path.display()));

    let mut icon_dir = ico::IconDir::new(ico::ResourceType::Icon);
    for &size in ICON_SIZES {
        let resized = source.resize_exact(size, size, image::imageops::FilterType::Lanczos3);
        let rgba = resized.to_rgba8();
        let image = ico::IconImage::from_rgba_data(size, size, rgba.into_raw());
        let entry = ico::IconDirEntry::encode(&image)
            .unwrap_or_else(|e| panic!("failed to encode {size}x{size} icon: {e}"));
        icon_dir.add_entry(entry);
    }

    let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR is set");
    let ico_path = Path::new(&out_dir).join("icon.ico");
    let ico_file = std::fs::File::create(&ico_path)
        .unwrap_or_else(|e| panic!("failed to create {}: {e}", ico_path.display()));
    icon_dir
        .write(ico_file)
        .unwrap_or_else(|e| panic!("failed to write {}: {e}", ico_path.display()));

    // The About page's header picture: premultiplied BGRA, which is what
    // the canvas draws, so the page can `include_bytes!` it as is.
    let about = source.resize_exact(ABOUT_LOGO, ABOUT_LOGO, image::imageops::FilterType::Lanczos3).to_rgba8();
    let mut bgra = Vec::with_capacity((ABOUT_LOGO * ABOUT_LOGO * 4) as usize);
    for p in about.pixels() {
        let [r, g, b, a] = p.0;
        let pre = |c: u8| ((c as u32 * a as u32 + 127) / 255) as u8;
        bgra.extend_from_slice(&[pre(b), pre(g), pre(r), a]);
    }
    let bgra_path = Path::new(&out_dir).join("logo-about.bgra");
    std::fs::write(&bgra_path, bgra).unwrap_or_else(|e| panic!("failed to write {}: {e}", bgra_path.display()));

    let rc_path = Path::new(&out_dir).join("icon.rc");
    let ico_path_str = ico_path.display().to_string().replace('\\', "/");
    std::fs::write(&rc_path, format!("1 ICON \"{}\"\n", ico_path_str))
        .unwrap_or_else(|e| panic!("failed to write {}: {e}", rc_path.display()));

    embed_resource::compile(&rc_path, embed_resource::NONE);
}
