//! The standard ⇄ Control4 Zigbee mode toggle.
//!
//! One physical EM357, one NCP stack at a time. The toggle is a FIRMWARE SWAP
//! (see PROTOCOL.md §5), which openHC's `zigbee` tool already performs and has
//! proven on an EA1. We do not reimplement flashing — we drive that tool:
//!   * Control4 mode  → restore Control4's stock 4.7.2 image (`zigbee --restore-stock`)
//!   * Standard mode  → flash openHC's 6.7.8 image (`zigbee --flash <ebl>` / default)
//! then persist the choice so the right owner (c4zapd vs ohc-zigbee/z2m) takes the
//! radio on the next boot. Flashing is behind a `Flasher` trait so the state
//! machine is unit-tested without touching a radio.

use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Ordinary Zigbee 3.0 — EmberZNet 6.7.8, handed to ohc-zigbee / zigbee2mqtt / ZHA.
    Standard,
    /// Control4 AP — EmberZNet 4.7.2, driven by c4zapd as a Director access point.
    Control4,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Standard => "standard",
            Mode::Control4 => "control4",
        }
    }
    pub fn parse(s: &str) -> Option<Mode> {
        match s.trim().to_ascii_lowercase().as_str() {
            "standard" | "zigbee" | "z2m" | "zha" => Some(Mode::Standard),
            "control4" | "c4" | "ap" => Some(Mode::Control4),
            _ => None,
        }
    }
}

/// Performs the NCP firmware swap for a target mode. The daemon's impl shells out
/// to openHC's `zigbee` tool; tests use a recording fake.
pub trait Flasher {
    /// Put Control4's stock 4.7.2 image back (for Control4 mode).
    fn restore_stock(&mut self) -> Result<(), String>;
    /// Flash openHC's standard 6.7.8 image (for Standard mode).
    fn flash_standard(&mut self) -> Result<(), String>;
    /// The stack version currently on the radio, if known ("4.7.2.0" / "6.7.8.0").
    fn current_stack(&mut self) -> Option<String>;
}

/// Persisted mode, a one-line file under /data (survives reflash of the rootfs
/// only if /data is a real mount; on the EA it is a dir on p1 — acceptable, the
/// Director re-drives us regardless).
pub struct ModeStore {
    pub path: PathBuf,
}

impl ModeStore {
    pub fn new(path: impl AsRef<Path>) -> Self {
        ModeStore { path: path.as_ref().to_path_buf() }
    }

    /// Default location. `OHC_C4ZIGBEE_STATE` overrides it (board.env).
    pub fn default_path() -> PathBuf {
        std::env::var_os("OHC_C4ZIGBEE_STATE")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/data/ohc/c4zigbee.mode"))
    }

    pub fn load(&self) -> Mode {
        fs::read_to_string(&self.path)
            .ok()
            .and_then(|s| Mode::parse(&s))
            .unwrap_or(Mode::Standard) // default: don't hijack the radio from z2m
    }

    pub fn save(&self, mode: Mode) -> std::io::Result<()> {
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(&self.path, mode.as_str())
    }
}

/// Switch to `target`: swap firmware if needed, then persist. Returns the mode
/// now in effect. Idempotent — a no-op swap when the stack already matches.
pub fn switch(target: Mode, store: &ModeStore, flasher: &mut dyn Flasher) -> Result<Mode, String> {
    let already = match (target, flasher.current_stack()) {
        (Mode::Control4, Some(v)) => v.starts_with("4.7"),
        (Mode::Standard, Some(v)) => v.starts_with("6.7"),
        _ => false,
    };
    if !already {
        match target {
            Mode::Control4 => flasher.restore_stock()?,
            Mode::Standard => flasher.flash_standard()?,
        }
    }
    store.save(target).map_err(|e| e.to_string())?;
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct FakeFlasher {
        stack: Option<String>,
        restore_calls: u32,
        flash_calls: u32,
    }
    impl Flasher for FakeFlasher {
        fn restore_stock(&mut self) -> Result<(), String> {
            self.restore_calls += 1;
            self.stack = Some("4.7.2.0".into());
            Ok(())
        }
        fn flash_standard(&mut self) -> Result<(), String> {
            self.flash_calls += 1;
            self.stack = Some("6.7.8.0".into());
            Ok(())
        }
        fn current_stack(&mut self) -> Option<String> {
            self.stack.clone()
        }
    }

    #[test]
    fn parse_and_render() {
        assert_eq!(Mode::parse("Control4"), Some(Mode::Control4));
        assert_eq!(Mode::parse("z2m"), Some(Mode::Standard));
        assert_eq!(Mode::parse("nonsense"), None);
        assert_eq!(Mode::Control4.as_str(), "control4");
    }

    #[test]
    fn persist_roundtrip_and_default() {
        let dir = std::env::temp_dir().join(format!("c4z-test-{}", std::process::id()));
        let store = ModeStore::new(dir.join("mode"));
        assert_eq!(store.load(), Mode::Standard, "missing file defaults to standard");
        store.save(Mode::Control4).unwrap();
        assert_eq!(store.load(), Mode::Control4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn switch_to_control4_restores_stock_once() {
        let dir = std::env::temp_dir().join(format!("c4z-sw-{}", std::process::id()));
        let store = ModeStore::new(dir.join("mode"));
        let mut f = FakeFlasher::default();
        switch(Mode::Control4, &store, &mut f).unwrap();
        assert_eq!(f.restore_calls, 1);
        assert_eq!(store.load(), Mode::Control4);
        // idempotent: already on 4.7.2 → no second flash
        switch(Mode::Control4, &store, &mut f).unwrap();
        assert_eq!(f.restore_calls, 1, "no re-flash when stack already matches");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn switch_to_standard_flashes_678() {
        let dir = std::env::temp_dir().join(format!("c4z-std-{}", std::process::id()));
        let store = ModeStore::new(dir.join("mode"));
        let mut f = FakeFlasher { stack: Some("4.7.2.0".into()), ..Default::default() };
        switch(Mode::Standard, &store, &mut f).unwrap();
        assert_eq!(f.flash_calls, 1);
        assert_eq!(store.load(), Mode::Standard);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
