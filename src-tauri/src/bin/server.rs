#[cfg(feature="desktop")]
fn main() {
    eprintln!("Build qgenie-server with --no-default-features --features server");
    std::process::exit(2);
}

#[cfg(not(feature="desktop"))]
fn main() {
    // Only the single-threaded entry point touches the process environment.
    // Never pass the WebUI credential down to plugins or other child processes.
    let token = std::env::var("QGENIE_WEB_TOKEN").ok();
    std::env::remove_var("QGENIE_WEB_TOKEN");
    if let Err(e) = qgenie_core::server(token) {
        eprintln!("qgenie-server: {e}");
        std::process::exit(1);
    }
}
