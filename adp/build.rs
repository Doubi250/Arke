fn main() {
    winfsp::build::winfsp_link_delayload();
    // Ship the same Arke artwork to Explorer in the sizes used by Windows.
    for name in ["cloud", "drive"] {
        let source = format!("../crates/ui/assets/icons/{name}.svg");
        println!("cargo:rerun-if-changed={source}");
        let svg = std::fs::read_to_string(source)
            .unwrap()
            .replace("black", "#16a9ed");
        let tree = resvg::usvg::Tree::from_str(&svg, &Default::default()).unwrap();
        let mut dir = ico::IconDir::new(ico::ResourceType::Icon);
        for n in [16, 20, 24, 32, 40, 48, 64, 96, 128, 256] {
            let scale = n as f32 / 16.0;
            let mut bitmap = resvg::tiny_skia::Pixmap::new(n, n).unwrap();
            resvg::render(
                &tree,
                resvg::tiny_skia::Transform::from_scale(scale, scale),
                &mut bitmap.as_mut(),
            );
            let rgba = bitmap.take_demultiplied();
            let frame = ico::IconImage::from_rgba_data(n, n, rgba);
            dir.add_entry(ico::IconDirEntry::encode(&frame).unwrap());
        }
        let path = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap())
            .join(format!("{name}.ico"));
        dir.write(std::fs::File::create(path).unwrap()).unwrap();
    }
}
