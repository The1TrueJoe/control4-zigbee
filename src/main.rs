//! c4zapd — the daemon. Core logic lives in the `c4zap` lib; this is the wiring
//! (serial NCP, the 7910 ZapServer, the HTTP/MQTT control surface), all behind
//! the `daemon` feature so the lib's tests build without the heavy deps.

#[cfg(feature = "daemon")]
mod daemon;

#[cfg(feature = "daemon")]
fn main() {
    if let Err(e) = daemon::run() {
        eprintln!("c4zapd: {e}");
        std::process::exit(1);
    }
}

#[cfg(not(feature = "daemon"))]
fn main() {
    eprintln!("c4zapd was built without the `daemon` feature (lib/test build only).");
}
