fn main() {
    #[cfg(feature = "ui")]
    {
        let generated = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("ui");
        std::fs::create_dir_all(&generated).expect("failed to create the generated UI directory");
        render_emblem(&generated.join("emblem.png"));

        slint_build::compile_with_config(
            "ui/app.slint",
            slint_build::CompilerConfiguration::new()
                .with_style("fluent-dark".into())
                .with_library_paths(std::collections::HashMap::from([(
                    "generated".to_string(),
                    generated,
                )])),
        )
        .expect("the UI failed to compile");
    }
}

/// Rasterize the goldboot emblem from the cilki crate. The header shows it
/// 512px wide, so it's drawn at twice that to stay sharp on HiDPI screens.
#[cfg(feature = "ui")]
fn render_emblem(path: &std::path::Path) {
    use resvg::tiny_skia::{Pixmap, Transform};

    const WIDTH: f32 = 1024.0;

    let svg = cilki::emblem::GOLDBOOT.to_svg_string(None);
    let tree = resvg::usvg::Tree::from_str(&svg, &resvg::usvg::Options::default())
        .expect("the emblem is not valid SVG");
    let size = tree.size();
    let scale = WIDTH / size.width();
    let mut pixmap = Pixmap::new(WIDTH as u32, (size.height() * scale).ceil() as u32)
        .expect("invalid emblem size");
    resvg::render(
        &tree,
        Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    pixmap.save_png(path).expect("failed to write the emblem");
}
