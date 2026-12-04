fn main() {
    // The UI only exists in the wasm build
    if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() != Ok("wasm32") {
        return;
    }
    slint_build::compile("ui/app.slint").expect("compile ui/app.slint");
}
