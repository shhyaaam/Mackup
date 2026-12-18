//! Renders the app icon (`assets/mackup.svg`) at build time:
//! * `icon-256.png` and `icon-64.png` in OUT_DIR, for the window icon and the in-app logo;
//! * `mackup.ico` (16–256 px), embedded in the exe so Explorer and the taskbar show it.

use std::path::{Path, PathBuf};

fn render(tree: &resvg::usvg::Tree, size: u32) -> resvg::tiny_skia::Pixmap {
    let mut pixmap = resvg::tiny_skia::Pixmap::new(size, size).expect("pixmap");
    let s = size as f32 / tree.size().width();
    resvg::render(tree, resvg::tiny_skia::Transform::from_scale(s, s), &mut pixmap.as_mut());
    pixmap
}

fn rgba(p: &resvg::tiny_skia::Pixmap) -> Vec<u8> {
    p.pixels()
        .iter()
        .flat_map(|c| {
            let c = c.demultiply();
            [c.red(), c.green(), c.blue(), c.alpha()]
        })
        .collect()
}

fn main() {
    let svg_path = Path::new("assets/mackup.svg");
    println!("cargo:rerun-if-changed={}", svg_path.display());
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let data = std::fs::read(svg_path).expect("read assets/mackup.svg");
    let tree = resvg::usvg::Tree::from_data(&data, &resvg::usvg::Options::default()).expect("parse svg");

    for size in [256, 64] {
        render(&tree, size).save_png(out.join(format!("icon-{size}.png"))).expect("write png");
    }

    let mut dir = ico::IconDir::new(ico::ResourceType::Icon);
    for size in [16, 20, 24, 32, 40, 48, 64, 128, 256] {
        let img = ico::IconImage::from_rgba_data(size, size, rgba(&render(&tree, size)));
        dir.add_entry(ico::IconDirEntry::encode(&img).expect("encode icon"));
    }
    let ico_path = out.join("mackup.ico");
    dir.write(std::fs::File::create(&ico_path).expect("create ico")).expect("write ico");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let rc = out.join("mackup.rc");
        let ico = ico_path.display().to_string().replace(std::path::MAIN_SEPARATOR, "/");
        std::fs::write(&rc, format!("1 ICON \"{ico}\"\n")).expect("write rc");
        embed_resource::compile(&rc, embed_resource::NONE).manifest_optional().expect("embed icon");
    }
}
