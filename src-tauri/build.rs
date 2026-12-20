fn main() {
    #[cfg(feature = "desktop")]
    {
        let mut attrs = tauri_build::Attributes::new();
        if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
            // Tauri normally adds this manifest only to binaries. Library test
            // executables also load WebView2 and require Common Controls v6.
            attrs = attrs.windows_attributes(tauri_build::WindowsAttributes::new_without_app_manifest());
            println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
            println!("cargo:rerun-if-changed=desktop.manifest");
            println!("cargo:rustc-link-arg=/MANIFESTINPUT:{}/desktop.manifest", env!("CARGO_MANIFEST_DIR"));
        }
        tauri_build::try_build(attrs).expect("desktop build");
    }
}
