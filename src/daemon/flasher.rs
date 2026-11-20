//! The mode toggle's firmware swap, driven through openHC's existing `zigbee`
//! tool (which already flips 6.7.8 ⇄ 4.7.2, proven on an EA1) — we don't
//! reimplement NCP flashing. The tool must be stopped from owning the port while
//! we flash; the daemon takes the port only after the swap.

use c4zap::mode::Flasher;
use std::process::Command;

pub struct ZigbeeToolFlasher {
    /// The openHC NCP tool, default `ohc-zigbee` (overridable for `zigbee`).
    pub tool: String,
}

impl Default for ZigbeeToolFlasher {
    fn default() -> Self {
        ZigbeeToolFlasher {
            tool: std::env::var("OHC_ZIGBEE_TOOL").unwrap_or_else(|_| "ohc-zigbee".into()),
        }
    }
}

impl ZigbeeToolFlasher {
    fn run(&self, args: &[&str]) -> Result<String, String> {
        let out = Command::new(&self.tool)
            .args(args)
            .output()
            .map_err(|e| format!("{} {:?}: {e}", self.tool, args))?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            Err(format!(
                "{} {:?} failed: {}",
                self.tool,
                args,
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    }
}

impl Flasher for ZigbeeToolFlasher {
    fn restore_stock(&mut self) -> Result<(), String> {
        self.run(&["--restore-stock"]).map(|_| ())
    }
    fn flash_standard(&mut self) -> Result<(), String> {
        // No arg → the tool flashes its configured standard image (6.7.8).
        self.run(&["--flash-standard"]).or_else(|_| self.run(&["--flash"])).map(|_| ())
    }
    fn current_stack(&mut self) -> Option<String> {
        // `--info` prints the running stack; also cached at /run/zigbee.ncp.
        self.run(&["--info"])
            .ok()
            .and_then(|s| {
                s.split_whitespace()
                    .find(|w| w.split('.').count() >= 3 && w.chars().next().is_some_and(|c| c.is_ascii_digit()))
                    .map(|w| w.to_string())
            })
            .or_else(|| std::fs::read_to_string("/run/zigbee.ncp").ok().map(|s| s.trim().to_string()))
    }
}
