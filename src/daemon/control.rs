//! The control surface the openHC dashboard / openhc-control4 drive. Matches
//! iod's split: HTTP for read/config, MQTT for state + commands.
//!   GET  http://127.0.0.1:<port>/api/zigbee        -> status JSON
//!   POST http://127.0.0.1:<port>/api/zigbee/mode   {"mode":"standard|control4"}
//!   MQTT <base>/state/zigbee        (retained JSON, superset below)
//!        <base>/cmd/zigbee/mode     (payload: mode — firmware swap)
//!        <base>/cmd/zigbee          (JSON op — the zap bridge from the C4 driver)
//!
//! Bridge contract with openhc-control4's driver/zigbee.lua (ratified 2026-11-20):
//!   driver -> box  <base>/cmd/zigbee  (QoS0):
//!     ENABLE_ZAP                {"op":"enable","coordinator":0,"owner":15}
//!     ENABLE_ZAP_AS_COORDINATOR {"op":"enable","coordinator":1}
//!     DISABLE_ZAP               {"op":"disable"}
//!     SET_ZSERVER_STATE         {"op":"zserver","enable":0|1}
//!     SET_ZSERVER_CHANNEL       {"op":"channel","channel":N}
//!   box -> driver  <base>/state/zigbee  (retained): the driver reads
//!     {"enabled","coordinator","owner","identified"} for GET_ZAP_INFO /
//!     GET_IS_IDENTIFIED. `identified` is true iff the EM357 NCP is up.

use super::{apply_mode, Shared};
use c4zap::mode::Mode;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

pub fn status_json(sh: &Shared) -> String {
    let mode = sh.mode().as_str();
    let stack = sh.stack.lock().unwrap().clone().unwrap_or_default();
    let listening = sh.ap_listening.load(Ordering::Relaxed);
    let connected = sh.director_connected.load(Ordering::Relaxed);
    let enabled = sh.enabled.load(Ordering::Relaxed);
    let coordinator = sh.coordinator.load(Ordering::Relaxed) as u8;
    let owner = sh.owner.load(Ordering::Relaxed);
    // `identified` = the radio answered and we are a live AP. ap_listening is set
    // only after NcpSerial::open() succeeds, so it is exactly "NCP up".
    let identified = listening;
    format!(
        r#"{{"mode":"{mode}","ncp_stack":"{stack}","enabled":{enabled},"coordinator":{coordinator},"owner":{owner},"identified":{identified},"ap":{{"listening":{listening},"director_connected":{connected},"port":7910}}}}"#
    )
}

/// Apply a `<base>/cmd/zigbee` op payload from the C4 driver. Returns true if the
/// state changed (caller republishes). Unknown/garbage payloads are ignored.
pub fn apply_zap_op(sh: &Shared, payload: &[u8]) -> bool {
    let v: serde_json::Value = match serde_json::from_slice(payload) {
        Ok(v) => v,
        Err(_) => return false,
    };
    match v.get("op").and_then(|o| o.as_str()) {
        Some("enable") => {
            sh.enabled.store(true, Ordering::Relaxed);
            if let Some(c) = v.get("coordinator").and_then(|c| c.as_u64()) {
                sh.coordinator.store(c != 0, Ordering::Relaxed);
            }
            if let Some(o) = v.get("owner").and_then(|o| o.as_u64()) {
                sh.owner.store(o as u32, Ordering::Relaxed);
            }
            true
        }
        Some("disable") => {
            sh.enabled.store(false, Ordering::Relaxed);
            sh.coordinator.store(false, Ordering::Relaxed);
            true
        }
        // zserver/channel are carried by the live 7910 session (the Director drives
        // form/join); we ack them by republishing state so the driver sees us alive.
        Some("zserver") | Some("channel") => true,
        _ => false,
    }
}

pub fn http_thread(sh: Arc<Shared>, addr: String) {
    let server = match tiny_http::Server::http(&addr) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("c4zapd: HTTP bind {addr}: {e}");
            return;
        }
    };
    eprintln!("c4zapd: control HTTP on {addr}");
    for mut req in server.incoming_requests() {
        use tiny_http::Method::{Get, Post};
        let resp = match (req.method(), req.url()) {
            (Get, "/api/zigbee") | (Get, "/api/zigbee/") => json(200, &status_json(&sh)),
            (Post, "/api/zigbee/mode") => {
                let mut body = String::new();
                let _ = std::io::Read::read_to_string(&mut req.as_reader(), &mut body);
                match parse_mode_body(&body).and_then(|m| apply_mode(&sh, m).map_err(|e| e)) {
                    Ok(m) => json(200, &format!(r#"{{"ok":true,"mode":"{}"}}"#, m.as_str())),
                    Err(e) => json(400, &format!(r#"{{"ok":false,"error":{:?}}}"#, e)),
                }
            }
            _ => json(404, r#"{"error":"not found"}"#),
        };
        let _ = req.respond(resp);
    }
}

fn json(code: u16, body: &str) -> tiny_http::Response<std::io::Cursor<Vec<u8>>> {
    let header = tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap();
    tiny_http::Response::from_string(body).with_status_code(code).with_header(header)
}

/// Accepts {"mode":"control4"} or a bare `control4`.
fn parse_mode_body(body: &str) -> Result<Mode, String> {
    let token = body
        .split(|c: char| !c.is_ascii_alphanumeric())
        .find(|t| Mode::parse(t).is_some())
        .ok_or_else(|| "body has no valid mode".to_string())?;
    Mode::parse(token).ok_or_else(|| "invalid mode".into())
}

pub fn mqtt_thread(sh: Arc<Shared>, host: String, port: u16, base: String) {
    use rumqttc::{Client, Event, MqttOptions, Packet, QoS};
    let mut opts = MqttOptions::new("c4zapd", host, port);
    opts.set_keep_alive(Duration::from_secs(30));
    let (client, mut conn) = Client::new(opts, 10);
    let mode_topic = format!("{base}/cmd/zigbee/mode");
    let zap_topic = format!("{base}/cmd/zigbee");
    let state_topic = format!("{base}/state/zigbee");
    let _ = client.subscribe(&mode_topic, QoS::AtMostOnce);
    let _ = client.subscribe(&zap_topic, QoS::AtMostOnce);
    let _ = client.publish(&state_topic, QoS::AtLeastOnce, true, status_json(&sh));

    for notif in conn.iter() {
        match notif {
            Ok(Event::Incoming(Packet::Publish(p))) if p.topic == mode_topic => {
                let body = String::from_utf8_lossy(&p.payload);
                if let Some(m) = Mode::parse(&body) {
                    match apply_mode(&sh, m) {
                        Ok(m) => eprintln!("c4zapd: mqtt set mode -> {}", m.as_str()),
                        Err(e) => eprintln!("c4zapd: mqtt mode error: {e}"),
                    }
                    let _ = client.publish(&state_topic, QoS::AtLeastOnce, true, status_json(&sh));
                }
            }
            Ok(Event::Incoming(Packet::Publish(p))) if p.topic == zap_topic => {
                if apply_zap_op(&sh, &p.payload) {
                    eprintln!("c4zapd: mqtt zap op -> {}", String::from_utf8_lossy(&p.payload));
                    let _ = client.publish(&state_topic, QoS::AtLeastOnce, true, status_json(&sh));
                }
            }
            Ok(Event::Incoming(Packet::ConnAck(_))) => {
                let _ = client.publish(&state_topic, QoS::AtLeastOnce, true, status_json(&sh));
            }
            Err(e) => {
                eprintln!("c4zapd: mqtt {e}; retrying");
                std::thread::sleep(Duration::from_secs(5));
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use c4zap::mode::ModeStore;
    use std::sync::atomic::{AtomicBool, AtomicU32};
    use std::sync::Mutex;

    #[test]
    fn parse_mode_body_forms() {
        assert_eq!(parse_mode_body(r#"{"mode":"control4"}"#).unwrap(), Mode::Control4);
        assert_eq!(parse_mode_body("standard").unwrap(), Mode::Standard);
        assert!(parse_mode_body("{}").is_err());
    }

    fn shared() -> Shared {
        Shared {
            mode: Mutex::new(Mode::Control4),
            stack: Mutex::new(None),
            ap_listening: AtomicBool::new(false),
            director_connected: AtomicBool::new(false),
            enabled: AtomicBool::new(false),
            coordinator: AtomicBool::new(false),
            owner: AtomicU32::new(0),
            store: ModeStore::new("/tmp/c4zap-test.mode"),
        }
    }

    #[test]
    fn zap_ops_drive_state() {
        let sh = shared();
        assert!(apply_zap_op(&sh, br#"{"op":"enable","coordinator":0,"owner":15}"#));
        assert!(sh.enabled.load(Ordering::Relaxed));
        assert!(!sh.coordinator.load(Ordering::Relaxed));
        assert_eq!(sh.owner.load(Ordering::Relaxed), 15);
        assert!(status_json(&sh).contains(r#""owner":15"#));

        assert!(apply_zap_op(&sh, br#"{"op":"enable","coordinator":1}"#));
        assert!(sh.coordinator.load(Ordering::Relaxed));

        assert!(apply_zap_op(&sh, br#"{"op":"disable"}"#));
        assert!(!sh.enabled.load(Ordering::Relaxed));

        assert!(!apply_zap_op(&sh, b"not json"));
        assert!(!apply_zap_op(&sh, br#"{"op":"bogus"}"#));
    }
}
