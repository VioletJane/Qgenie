fn main() {
    use flate2::{write::GzEncoder, Compression};
    use sha2::{Digest, Sha256};
    use std::io::Write;
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    for file in ["index.html", "main.js", "style.css", "logo.png", "favicon.ico"] {
        let path = if file == "favicon.ico" { "icons/icon.ico".into() } else { format!("../src/{file}") };
        println!("cargo:rerun-if-changed={path}");
        let bytes = std::fs::read(path).unwrap();
        let hash: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
        std::fs::write(out.join(format!("{file}.etag")), format!("W/\"{hash}\"")).unwrap();
        if !file.ends_with(".png") && !file.ends_with(".ico") {
            let mut gzip = GzEncoder::new(Vec::new(), Compression::fast());
            gzip.write_all(&bytes).unwrap();
            std::fs::write(out.join(format!("{file}.gz")), gzip.finish().unwrap()).unwrap();
        }
    }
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
