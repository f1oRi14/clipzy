fn main() {
    slint_build::compile("ui/app.slint").expect("failed to compile clipzy UI");

    #[cfg(target_os = "windows")]
    {
        let manifest_dir =
            std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is not set");
        let icon_path = std::path::Path::new(&manifest_dir).join("../../assets/clipzy.ico");

        println!("cargo:rerun-if-changed={}", icon_path.display());

        winres::WindowsResource::new()
            .set_icon(icon_path.to_str().expect("icon path is not valid UTF-8"))
            // Keep the product-facing Windows name consistent with the window title.
            .set("FileDescription", "clipzy.")
            .set("ProductName", "clipzy.")
            // The Cargo package and executable filename remain valid filesystem identifiers.
            .set("InternalName", "clipzy")
            .set("OriginalFilename", "clipzy.exe")
            .compile()
            .expect("failed to embed clipzy Windows icon and version metadata");
    }
}
