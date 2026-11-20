//! The control surface the openHC dashboard / openhc-control4 drive. Matches
//! iod's split: HTTP for read/config, MQTT for state + commands.
//!   GET  http://127.0.0.1:<port>/api/zigbee        -> status JSON
//!   POST http://127.0.0.1:<port>/api/zigbee/mode   {"mode":"standard|control4"}
//!   MQTT <base>/state/zigbee   (retained JSON)   <base>/cmd/zigbee/mode  (payload: mode)

use super::{apply_mode, Shared};
use c4zap::mode::Mode;
use std::sync::Arc;
use std::time::Duration;

pub fn status_json(sh: &Shared) -> String {
    let mode = sh.mode().as_str();
    let stack = sh.stack.lock().unwrap().clone().unwrap_or_default();
    let listening = sh.ap_listening.load(std::sync::atomic::Ordering::Relaxed);
    let connected = sh.director_connected.load(std::sync::atomic::Ordering::Relaxed);
    format!(
        r#"{{"mode":"{mode}","ncp_stack":"{stack}","ap":{{"listening":{listening},"director_connected":{connected},"port":7910}}}}"#
    )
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
    let cmd_topic = format!("{base}/cmd/zigbee/mode");
    let state_topic = format!("{base}/state/zigbee");
    let _ = client.subscribe(&cmd_topic, QoS::AtMostOnce);
    let _ = client.publish(&state_topic, QoS::AtLeastOnce, true, status_json(&sh));

    for notif in conn.iter() {
        match notif {
            Ok(Event::Incoming(Packet::Publish(p))) if p.topic == cmd_topic => {
                let body = String::from_utf8_lossy(&p.payload);
                if let Some(m) = Mode::parse(&body) {
                    match apply_mode(&sh, m) {
                        Ok(m) => eprintln!("c4zapd: mqtt set mode -> {}", m.as_str()),
                        Err(e) => eprintln!("c4zapd: mqtt mode error: {e}"),
                    }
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
    #[test]
    fn parse_mode_body_forms() {
        assert_eq!(parse_mode_body(r#"{"mode":"control4"}"#).unwrap(), Mode::Control4);
        assert_eq!(parse_mode_body("standard").unwrap(), Mode::Standard);
        assert!(parse_mode_body("{}").is_err());
    }
}
