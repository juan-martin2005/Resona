fn main() {
    let config = slint_build::CompilerConfiguration::new()
        .with_bundled_translations("translations")
        .with_default_translation_context(slint_build::DefaultTranslationContext::None);
    slint_build::compile_with_config("ui/app.slint", config)
        .expect("Error al compilar ui/app.slint con slint-build");

    #[cfg(windows)]
    {
        println!("cargo:rerun-if-changed=assets/icons/icon.ico");
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icons/icon.ico");
        res.set("FileDescription", "Resona");
        res.set("ProductName", "Resona");
        res.set("LegalCopyright", "GPL-3.0-or-later - Resona Contributors");
        res.compile()
            .expect("Error al compilar recursos de Windows con winresource");
    }
}
