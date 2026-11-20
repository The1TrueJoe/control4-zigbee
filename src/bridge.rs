//! The AP bridge: a `ZapCommand` from the Director becomes EZSP on the local
//! radio, and the EZSP result/callbacks become a `ZapResponse` back. This is the
//! reimplementation of Control4 `zap`'s EzspBridge, scoped to the commissioning
//! hot path; unknown commands return an `ex` rather than guessing.
//!
//! The EZSP↔protobuf field marshalling for the device-traffic commands
//! (`sendMessage`, the `incomingMessage` callback) is the part that most wants a
//! live capture to pin exactly; the handshake/form/security path below is
//! determined by the recovered schema + the classic EmberZNet struct layouts.

use crate::ezsp::{frame, Ncp};
use crate::pb::{self};
use crate::wire::{self, Any, NetworkParameters, ZapCommand, ZapResponse};

/// Handle one command against the NCP, producing the reply to send back.
pub fn handle(cmd: &ZapCommand, ncp: &mut dyn Ncp) -> ZapResponse {
    let params = cmd.params.as_ref().map(|a| a.value.as_slice()).unwrap_or(&[]);
    match cmd.cmd.as_str() {
        "getZapInfo" => match ncp.ezsp(frame::VERSION, &[0x04]) {
            // EZSP version reply: [protocolVersion, stackType, stackVersionLo, stackVersionHi]
            Ok(v) if v.len() >= 4 => {
                let protocol = v[0] as u32;
                let stack = u16::from_le_bytes([v[2], v[3]]) as u32;
                let any = Any::pack("ZapSigZapInfoPBuf", wire::encode_zap_stats(stack, protocol, v[1] as u32));
                ZapResponse::reply(cmd, Some(any))
            }
            Ok(_) => ZapResponse::error(cmd, "short EZSP version reply"),
            Err(e) => ZapResponse::error(cmd, e.to_string()),
        },

        "getNetworkParameters" => match ncp.ezsp(frame::GET_NETWORK_PARAMETERS, &[]) {
            Ok(v) if v.len() >= 2 => {
                let status = v[0] as u32;
                let node_type = v[1] as u32;
                let np = parse_ember_network_parameters(&v[2..]);
                let any = Any::pack(
                    "ZapSigGetNetworkParametersPBuf",
                    wire::encode_get_network_parameters(status, node_type, &np),
                );
                ZapResponse::reply(cmd, Some(any))
            }
            Ok(_) => ZapResponse::error(cmd, "short getNetworkParameters reply"),
            Err(e) => ZapResponse::error(cmd, e.to_string()),
        },

        "setInitialSecurityState" => match wire::decode_initial_security_network_key(params) {
            Some(key) if key.len() == 16 => {
                // EZSP setInitialSecurityState: bitmask(u16 LE) + preconfiguredKey[16]
                // + networkKey[16] + networkKeySequenceNumber(u8). We pass the key
                // the Director handed us through; it is not ours to generate.
                let mut p = Vec::with_capacity(35);
                p.extend_from_slice(&security_bitmask().to_le_bytes());
                p.extend_from_slice(&[0u8; 16]); // preconfigured (trust-center) link key: Director sets separately
                p.extend_from_slice(&key);
                p.push(0); // key sequence number
                ezsp_status_reply(cmd, ncp, frame::SET_INITIAL_SECURITY_STATE, &p)
            }
            _ => ZapResponse::error(cmd, "setInitialSecurityState: no 16-byte network key"),
        },

        "formNetwork" | "joinNetwork" | "scanAndFormNetwork" => {
            let (_val, np) = wire::decode_u8_network_parameters(params);
            let id = if cmd.cmd == "joinNetwork" { frame::NETWORK_INIT } else { frame::FORM_NETWORK };
            // stackStatus arrives later as an unsolicited signal; the reply is just status.
            ezsp_status_reply(cmd, ncp, id, &build_ember_network_parameters(&np))
        }

        "leaveNetwork" => ezsp_status_reply(cmd, ncp, frame::LEAVE_NETWORK, &[]),

        "permitJoining" => {
            let dur = wire::decode_u8(params) as u8;
            ezsp_status_reply(cmd, ncp, frame::PERMIT_JOINING, &[dur])
        }

        other => ZapResponse::error(cmd, format!("unsupported cmd: {other}")),
    }
}

/// Translate an unsolicited NCP callback into a signal ZapResponse (id=0).
/// Returns None for callbacks we don't surface yet.
pub fn callback_to_signal(frame_id: u16, params: &[u8]) -> Option<ZapResponse> {
    match frame_id {
        frame::STACK_STATUS_HANDLER => {
            let status = *params.first().unwrap_or(&0) as u32;
            let mut sig = Vec::new();
            pb::put_uint(&mut sig, 1, status as u64); // ZapSigStackStatusPBuf.status
            Some(ZapResponse::signal("stackStatus", Some(Any::pack("ZapSigStackStatusPBuf", sig))))
        }
        // incomingMessage / messageSent: surfaced opaquely until a capture pins
        // the EZSP→protobuf field mapping. [open]
        _ => None,
    }
}

/// EmberInitialSecurityState bitmask: have-network-key + trust-center-global-link-key.
/// [confirm exact bits for the 4.7.2 stack against zap.conf security_level=5].
fn security_bitmask() -> u16 {
    // EMBER_HAVE_NETWORK_KEY (0x0004) | EMBER_TRUST_CENTER_GLOBAL_LINK_KEY (0x0004)...
    0x0104
}

/// EmberNetworkParameters C-struct layout (classic EmberZNet):
/// extendedPanId[8], panId(u16 LE), radioTxPower(s8), radioChannel(u8),
/// joinMethod(u8), nwkManagerId(u16 LE), nwkUpdateId(u8), channels(u32 LE).
fn build_ember_network_parameters(np: &NetworkParameters) -> Vec<u8> {
    let mut p = Vec::with_capacity(19);
    let mut epid = np.extended_pan_id.clone();
    epid.resize(8, 0);
    p.extend_from_slice(&epid);
    p.extend_from_slice(&(np.pan_id as u16).to_le_bytes());
    p.push(np.radio_tx_power as i8 as u8);
    p.push(np.radio_channel as u8);
    p.push(np.join_method as u8);
    p.extend_from_slice(&(np.nwk_manager_id as u16).to_le_bytes());
    p.push(np.nwk_update_id as u8);
    p.extend_from_slice(&np.channels.to_le_bytes());
    p
}

fn parse_ember_network_parameters(b: &[u8]) -> NetworkParameters {
    let g = |i: usize| b.get(i).copied().unwrap_or(0);
    let u16le = |i: usize| u16::from_le_bytes([g(i), g(i + 1)]) as u32;
    NetworkParameters {
        extended_pan_id: b.get(0..8).unwrap_or(&[]).to_vec(),
        pan_id: u16le(8),
        radio_tx_power: g(10) as i8 as i32,
        radio_channel: g(11) as u32,
        join_method: g(12) as u32,
        nwk_manager_id: u16le(13),
        nwk_update_id: g(15) as u32,
        channels: u32::from_le_bytes([g(16), g(17), g(18), g(19)]),
    }
}

/// Send an EZSP command whose reply is a 1-byte EmberStatus; map it into `ex`.
fn ezsp_status_reply(cmd: &ZapCommand, ncp: &mut dyn Ncp, frame_id: u16, params: &[u8]) -> ZapResponse {
    match ncp.ezsp(frame_id, params) {
        Ok(v) => {
            let status = v.first().copied().unwrap_or(0);
            if status == 0 {
                ZapResponse::reply(cmd, None) // EMBER_SUCCESS
            } else {
                ZapResponse::error(cmd, format!("EmberStatus 0x{status:02x}"))
            }
        }
        Err(e) => ZapResponse::error(cmd, e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ezsp::MockNcp;

    #[test]
    fn get_zap_info_reports_versions() {
        let mut ncp = MockNcp::with(frame::VERSION, vec![0x04, 0x02, 0x00, 0x58]);
        let cmd = ZapCommand { cmd: "getZapInfo".into(), id: 1, ..Default::default() };
        let r = handle(&cmd, &mut ncp);
        assert_eq!(r.rsp, "getZapInfo");
        assert!(r.ex.is_empty());
        assert_eq!(r.params.unwrap().message(), "ZapSigZapInfoPBuf");
        assert_eq!(ncp.sent[0].0, frame::VERSION);
    }

    #[test]
    fn permit_joining_forwards_duration_and_maps_success() {
        let mut ncp = MockNcp::with(frame::PERMIT_JOINING, vec![0x00]);
        let mut params = Vec::new();
        pb::put_uint(&mut params, 1, 60); // ZapSigU8PBuf { value = 60 }
        let cmd = ZapCommand {
            cmd: "permitJoining".into(),
            params: Some(Any::pack("ZapSigU8PBuf", params)),
            id: 7,
            ..Default::default()
        };
        let r = handle(&cmd, &mut ncp);
        assert!(r.ex.is_empty(), "success maps to empty ex");
        assert_eq!(ncp.sent[0], (frame::PERMIT_JOINING, vec![60]));
    }

    #[test]
    fn set_initial_security_state_passes_director_key_through() {
        let mut ncp = MockNcp::with(frame::SET_INITIAL_SECURITY_STATE, vec![0x00]);
        let key = vec![0x11u8; 16];
        // ZapSig{ state{ networkKey{ contents=key } } }
        let mut kd = Vec::new();
        pb::put_bytes(&mut kd, 1, &key);
        let mut st = Vec::new();
        pb::put_bytes(&mut st, 3, &kd);
        let mut sig = Vec::new();
        pb::put_bytes(&mut sig, 1, &st);
        let cmd = ZapCommand {
            cmd: "setInitialSecurityState".into(),
            params: Some(Any::pack("ZapSigC4EmberInitialSecurityStatePBuf", sig)),
            id: 9,
            ..Default::default()
        };
        let r = handle(&cmd, &mut ncp);
        assert!(r.ex.is_empty(), "got ex: {}", r.ex);
        let sent = &ncp.sent[0].1;
        // params: bitmask(2) + preconfigured(16) + networkKey(16) + seq(1) = 35
        assert_eq!(sent.len(), 35);
        assert_eq!(&sent[18..34], &key[..], "Director's key must be forwarded verbatim");
    }

    #[test]
    fn unknown_cmd_returns_exception_not_panic() {
        let mut ncp = MockNcp::default();
        let cmd = ZapCommand { cmd: "frobnicate".into(), id: 2, ..Default::default() };
        let r = handle(&cmd, &mut ncp);
        assert!(r.ex.contains("unsupported"));
    }

    #[test]
    fn form_network_serialises_ember_struct() {
        let mut ncp = MockNcp::with(frame::FORM_NETWORK, vec![0x00]);
        let np = NetworkParameters {
            extended_pan_id: vec![1, 2, 3, 4, 5, 6, 7, 8],
            pan_id: 0x1a62,
            radio_channel: 15,
            channels: 0x7fff800,
            ..Default::default()
        };
        let mut params = Vec::new();
        pb::put_uint(&mut params, 1, 0);
        pb::put_bytes(&mut params, 2, &np.encode());
        let cmd = ZapCommand {
            cmd: "formNetwork".into(),
            params: Some(Any::pack("ZapSigU8EmberNetworkParametersPBuf", params)),
            id: 4,
            ..Default::default()
        };
        let r = handle(&cmd, &mut ncp);
        assert!(r.ex.is_empty());
        let sent = &ncp.sent[0].1;
        // EmberNetworkParameters: epid[8]+panId[2]+txPower[1]+channel[1]+join[1]+mgr[2]+upd[1]+channels[4]
        assert_eq!(sent.len(), 20);
        assert_eq!(&sent[0..8], &[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(sent[11], 15); // radioChannel
    }
}
