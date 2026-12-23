fn main() {
    use flate2::{write::GzEncoder, Compression};
    use sha2::{Digest, Sha256};
    use std::io::Write;
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    if std::env::var("QGENIE_RELEASE_BUNDLE").as_deref()!=Ok("1") {
        println!("cargo:rerun-if-env-changed=QGENIE_DEBUG_HELPER_META");
        let meta = std::env::var("QGENIE_DEBUG_HELPER_META").unwrap_or_else(|_| "src/helper-debug.json".into());
        println!("cargo:rerun-if-changed={meta}");
        std::fs::copy(meta, out.join("helper-debug.json")).expect("Debug Helper metadata");
    }
    // Only release builds explicitly opt in. Never include untracked local plugin data.
    println!("cargo:rerun-if-env-changed=QGENIE_RELEASE_BUNDLE");
    println!("cargo:rustc-check-cfg=cfg(release_bundle)");
    if std::env::var("QGENIE_RELEASE_BUNDLE").as_deref()==Ok("1") {
        println!("cargo:rustc-cfg=release_bundle");
        println!("cargo:rerun-if-env-changed=QGENIE_HELPER_DIR");
        let helper=std::env::var_os("QGENIE_HELPER_DIR").map(std::path::PathBuf::from)
            .unwrap_or_else(|| "../dist".into());
        for file in ["helper.apk", "helper-release.json"] {
            let src=helper.join(file);
            println!("cargo:rerun-if-changed={}",src.display());
            std::fs::copy(src,out.join(file)).expect("Run tools/release-helper.py before bundling");
        }
        println!("cargo:rerun-if-changed=../plugins");
        let files=std::process::Command::new("git").current_dir("..")
            .args(["ls-files","-z","plugins"]).output().expect("git ls-files");
        assert!(files.status.success());
        let mut data=String::from("&[\n");
        for file in std::str::from_utf8(&files.stdout).unwrap().split_terminator('\0') {
            let (id,name)=file.strip_prefix("plugins/").unwrap().split_once('/').unwrap();
            let path=std::path::Path::new("..").join(file);
            assert!(path.is_file() && !path.is_symlink());
            data.push_str(&format!("({id:?},{name:?},include_bytes!({:?}) as &[u8]),\n",path.canonicalize().unwrap()));
        }
        std::fs::write(out.join("official.rs"),data+"]").unwrap();
    }
    for file in ["index.html", "main.js", "locale.js", "en.js", "style.css", "logo.png", "favicon.ico"] {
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
