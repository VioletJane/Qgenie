#[cfg(feature="desktop")]
fn main() {
    eprintln!("Build qgenie-server with --no-default-features --features server");
    std::process::exit(2);
}

#[cfg(not(feature="desktop"))]
fn main() {
    if let Err(e) = qgenie_core::server() {
        eprintln!("qgenie-server: {e}");
        std::process::exit(1);
    }
}
