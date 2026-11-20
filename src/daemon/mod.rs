//! c4zapd wiring: configuration from board.env, the shared status the control
//! surface reads, and the TCP-7910 ZapServer loop that bridges the Director's
//! zserver to the local EM357.

mod control;
mod flasher;
mod ncp_serial;

use c4zap::bridge;
use c4zap::ezsp::Ncp;
use c4zap::mode::{self, Flasher, Mode, ModeStore};
use c4zap::wire::{self, ZapCommand};
use flasher::ZigbeeToolFlasher;
use ncp_serial::NcpSerial;
use std::io;
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Everything the control surface reads and the mode switch mutates.
pub struct Shared {
    mode: Mutex<Mode>,
    pub stack: Mutex<Option<String>>,
    pub ap_listening: AtomicBool,
    pub director_connected: AtomicBool,
    // Zap control state, driven over MQTT by openhc-control4's driver and read
    // back for GET_ZAP_INFO/GET_IS_IDENTIFIED. `identified` is derived from the
    // NCP being up (ap_listening), not stored here.
    pub enabled: AtomicBool,
    pub coordinator: AtomicBool,
    pub owner: AtomicU32,
    store: ModeStore,
}

impl Shared {
    pub fn mode(&self) -> Mode {
        *self.mode.lock().unwrap()
    }
}

/// Apply a mode change: firmware swap (via openHC's tool) + persist + refresh
/// status. A swap away from the running role takes effect fully on the next
/// start of c4zapd/ohc-zigbee (one radio, one owner) — the caller should restart
/// the services; we do the durable part here.
pub fn apply_mode(sh: &Shared, target: Mode) -> Result<Mode, String> {
    let mut flasher = ZigbeeToolFlasher::default();
    let m = mode::switch(target, &sh.store, &mut flasher)?;
    *sh.mode.lock().unwrap() = m;
    *sh.stack.lock().unwrap() = flasher.current_stack();
    Ok(m)
}

struct Config {
    tty: Option<String>,
    baud: u32,
    ap_bind: String,
    http_addr: String,
    mqtt_host: String,
    mqtt_port: u16,
    /// None when we cannot derive iod's exact id and no override is set — we then
    /// leave MQTT OFF rather than risk publishing a retained topic under a WRONG
    /// id, which the openhc-control4 driver would lock onto and so drop iod's own
    /// topics (breaking the box's relay/contact IO). HTTP control stays up.
    mqtt_base: Option<String>,
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

/// iod's box id: `<hostname>-<MAC>`, the MAC colon-stripped and upper-cased
/// (e.g. `openea3-000FFF1F3565`). c4zapd must publish under the SAME id iod uses
/// or the openhc-control4 driver (which locks onto iod's id) drops our topics.
fn topic_id(hostname: &str, mac: Option<&str>) -> String {
    let host = hostname.trim();
    match mac.map(|m| m.trim().replace(':', "").to_uppercase()) {
        Some(m) if !m.is_empty() => format!("{host}-{m}"),
        _ => host.to_string(),
    }
}

/// `openhc/<id>` derived like iod: hostname + the OHC_ID_IFACE (default eth0) MAC.
/// None if the MAC can't be read — publishing under the bare hostname would be a
/// DIFFERENT id than iod's and could poison the driver's id lock, so we refuse.
fn default_base() -> Option<String> {
    let iface = env_or("OHC_ID_IFACE", "eth0");
    let mac = std::fs::read_to_string(format!("/sys/class/net/{iface}/address")).ok()?;
    if mac.trim().is_empty() {
        return None;
    }
    let hostname = std::fs::read_to_string("/etc/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "openhc".into());
    Some(format!("openhc/{}", topic_id(&hostname, Some(&mac))))
}

impl Config {
    fn from_env() -> Config {
        let base = std::env::var("OHC_MQTT_BASE").ok().or_else(default_base);
        Config {
            tty: std::env::var("OHC_ZIGBEE_TTY").ok().filter(|s| !s.is_empty()),
            baud: env_or("OHC_ZIGBEE_C4_BAUD", "115200").parse().unwrap_or(115200),
            ap_bind: env_or("OHC_C4ZIGBEE_AP_BIND", "0.0.0.0:7910"),
            http_addr: env_or("OHC_C4ZIGBEE_HTTP", "127.0.0.1:7920"),
            mqtt_host: env_or("OHC_MQTT_HOST", "127.0.0.1"),
            mqtt_port: env_or("OHC_MQTT_PORT", "1883").parse().unwrap_or(1883),
            mqtt_base: base,
        }
    }
}

pub fn run() -> Result<(), String> {
    let cfg = Config::from_env();
    let store = ModeStore::new(ModeStore::default_path());
    let mode = store.load();
    let sh = Arc::new(Shared {
        mode: Mutex::new(mode),
        stack: Mutex::new(None),
        ap_listening: AtomicBool::new(false),
        director_connected: AtomicBool::new(false),
        enabled: AtomicBool::new(false),
        coordinator: AtomicBool::new(false),
        owner: AtomicU32::new(0),
        store,
    });

    // Control surface (always on, so the box can be toggled even in standard mode).
    {
        let (sh_h, addr) = (sh.clone(), cfg.http_addr.clone());
        std::thread::spawn(move || control::http_thread(sh_h, addr));
        match cfg.mqtt_base.clone() {
            Some(base) => {
                let (sh_m, host) = (sh.clone(), cfg.mqtt_host.clone());
                let port = cfg.mqtt_port;
                eprintln!("c4zapd: MQTT base {base}");
                std::thread::spawn(move || control::mqtt_thread(sh_m, host, port, base));
            }
            None => eprintln!(
                "c4zapd: MQTT OFF — can't derive iod's box id (no MAC on OHC_ID_IFACE); \
                 set OHC_MQTT_BASE=openhc/<id> to enable. HTTP control still up."
            ),
        }
    }

    match (mode, cfg.tty.as_deref()) {
        (Mode::Control4, Some(tty)) => {
            // Make sure the radio is on C4's 4.7.2 before we take the port.
            if let Err(e) = apply_mode(&sh, Mode::Control4) {
                eprintln!("c4zapd: ensure 4.7.2: {e}");
            }
            serve_ap(&sh, tty, cfg.baud, &cfg.ap_bind)
        }
        (Mode::Control4, None) => Err("control4 mode but OHC_ZIGBEE_TTY is unset".into()),
        (Mode::Standard, _) => {
            // ohc-zigbee / zigbee2mqtt own the radio in standard mode; we only
            // host the control surface so the box can be switched to AP mode.
            eprintln!("c4zapd: standard mode — radio owned by ohc-zigbee; control surface up");
            park()
        }
    }
}

fn park() -> Result<(), String> {
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

/// Open the NCP and serve the Director on :7910. Reconnects the radio once; a
/// dropped Director connection just waits for the next.
fn serve_ap(sh: &Shared, tty: &str, baud: u32, bind: &str) -> Result<(), String> {
    let mut ncp = NcpSerial::open(tty, baud).map_err(|e| format!("open NCP {tty}: {e}"))?;
    eprintln!("c4zapd: EM357 up on {tty}; Control4 AP listening on {bind}");
    let listener = TcpListener::bind(bind).map_err(|e| format!("bind {bind}: {e}"))?;
    sh.ap_listening.store(true, Ordering::Relaxed);

    for conn in listener.incoming() {
        let stream = match conn {
            Ok(s) => s,
            Err(e) => {
                eprintln!("c4zapd: accept: {e}");
                continue;
            }
        };
        let peer = stream.peer_addr().map(|a| a.to_string()).unwrap_or_default();
        eprintln!("c4zapd: zserver connected from {peer}");
        sh.director_connected.store(true, Ordering::Relaxed);
        if let Err(e) = serve_director(&mut ncp, stream) {
            eprintln!("c4zapd: director session ended: {e}");
        }
        sh.director_connected.store(false, Ordering::Relaxed);
    }
    Ok(())
}

/// One Director session: bridge commands and forward unsolicited NCP callbacks.
fn serve_director(ncp: &mut NcpSerial, mut stream: TcpStream) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_millis(200)))?;
    let mut writer = stream.try_clone()?;
    loop {
        match wire::read_frame(&mut stream) {
            Ok(buf) => {
                let cmd = ZapCommand::decode(&buf);
                let rsp = bridge::handle(&cmd, ncp);
                wire::write_frame(&mut writer, &rsp.encode())?;
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => {
                // idle: forward any NCP callback as a signal (id=0)
                drain_callbacks(ncp, &mut writer)?;
            }
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e),
        }
    }
}

fn drain_callbacks(ncp: &mut NcpSerial, writer: &mut impl io::Write) -> io::Result<()> {
    while let Some((id, params)) = ncp.poll_callback()? {
        if let Some(sig) = bridge::callback_to_signal(id, &params) {
            wire::write_frame(writer, &sig.encode())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::topic_id;

    #[test]
    fn topic_id_matches_iod() {
        // Verified against the live EA3: hostname `openea3`, eth0 MAC
        // 00:0f:ff:1f:35:65, iod retained topics under openhc/openea3-000FFF1F3565.
        assert_eq!(topic_id("openea3\n", Some("00:0f:ff:1f:35:65\n")), "openea3-000FFF1F3565");
        assert_eq!(topic_id("openea3", None), "openea3");
        assert_eq!(topic_id("openea3", Some("")), "openea3");
    }
}
