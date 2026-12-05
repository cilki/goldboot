fn main() {
    #[cfg(feature = "ui")]
    slint_build::compile_with_config(
        "ui/app.slint",
        slint_build::CompilerConfiguration::new().with_style("fluent-dark".into()),
    )
    .expect("the UI failed to compile");
}
