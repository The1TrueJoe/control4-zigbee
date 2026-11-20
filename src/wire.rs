//! The TCP-7910 layer: length-delimited `ZapCommandPBuf` / `ZapResponsePBuf`
//! framing, the `Any` envelope, and typed encode/decode for the messages on the
//! commissioning hot path. Everything else rides through as an opaque `Any`.
//!
//! FRAMING [open — confirm on capture]: each message is prefixed with its length.
//! Control4's C++ has no built-in delimited helper, so the overwhelmingly likely
//! layout is a fixed 4-byte big-endian length followed by the serialized message.
//! `read_frame`/`write_frame` implement exactly that, isolated so a capture can
//! correct it in one place (e.g. to a varint prefix) without touching the codec.

use crate::pb::{self, Reader, Val};
use std::io::{self, Read, Write};

/// A google.protobuf.Any: a type_url (field 1) + the serialized message (field 2).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Any {
    pub type_url: String,
    pub value: Vec<u8>,
}

impl Any {
    /// Control4's messages are package `c4.pb`; Any type_urls are
    /// `type.googleapis.com/c4.pb.<Message>`.
    pub fn pack(msg: &str, value: Vec<u8>) -> Any {
        Any {
            type_url: format!("type.googleapis.com/c4.pb.{msg}"),
            value,
        }
    }
    /// The bare message name, e.g. "ZapSigZapInfoPBuf".
    pub fn message(&self) -> &str {
        self.type_url.rsplit('/').next().unwrap_or("").rsplit('.').next().unwrap_or("")
    }
    pub fn encode(&self) -> Vec<u8> {
        let mut o = Vec::new();
        pb::put_str(&mut o, 1, &self.type_url);
        pb::put_bytes(&mut o, 2, &self.value);
        o
    }
    pub fn decode(buf: &[u8]) -> Any {
        let mut a = Any::default();
        for (f, v) in Reader::new(buf) {
            match (f, v) {
                (1, Val::Len(s)) => a.type_url = String::from_utf8_lossy(s).into_owned(),
                (2, Val::Len(b)) => a.value = b.to_vec(),
                _ => {}
            }
        }
        a
    }
}

/// ZapCommandPBuf — zserver → zap.
#[derive(Debug, Default, Clone)]
pub struct ZapCommand {
    pub cmd: String,
    pub priority: u32,
    pub params: Option<Any>,
    pub id: u32,
    pub order: u32,
}

impl ZapCommand {
    pub fn decode(buf: &[u8]) -> ZapCommand {
        let mut c = ZapCommand::default();
        for (f, v) in Reader::new(buf) {
            match (f, v) {
                (1, Val::Len(s)) => c.cmd = String::from_utf8_lossy(s).into_owned(),
                (2, Val::Varint(n)) => c.priority = n as u32,
                (3, Val::Len(b)) => c.params = Some(Any::decode(b)),
                (4, Val::Varint(n)) => c.id = n as u32,
                (5, Val::Varint(n)) => c.order = n as u32,
                _ => {}
            }
        }
        c
    }
    pub fn encode(&self) -> Vec<u8> {
        let mut o = Vec::new();
        pb::put_str(&mut o, 1, &self.cmd);
        pb::put_uint(&mut o, 2, self.priority as u64);
        if let Some(a) = &self.params {
            pb::put_bytes(&mut o, 3, &a.encode());
        }
        pb::put_uint(&mut o, 4, self.id as u64);
        pb::put_uint(&mut o, 5, self.order as u64);
        o
    }
}

/// ZapResponsePBuf — zap → zserver (reply OR unsolicited signal, id=0 for signals).
#[derive(Debug, Default, Clone)]
pub struct ZapResponse {
    pub rsp: String,
    pub ex: String,
    pub priority: u32,
    pub params: Option<Any>,
    pub id: u32,
    pub order: u32,
}

impl ZapResponse {
    pub fn reply(cmd: &ZapCommand, params: Option<Any>) -> ZapResponse {
        ZapResponse { rsp: cmd.cmd.clone(), id: cmd.id, order: cmd.order, params, ..Default::default() }
    }
    pub fn error(cmd: &ZapCommand, ex: impl Into<String>) -> ZapResponse {
        ZapResponse { rsp: cmd.cmd.clone(), ex: ex.into(), id: cmd.id, order: cmd.order, ..Default::default() }
    }
    /// An unsolicited signal (e.g. stackStatus, incomingMessage).
    pub fn signal(name: &str, params: Option<Any>) -> ZapResponse {
        ZapResponse { rsp: name.into(), params, ..Default::default() }
    }
    pub fn decode(buf: &[u8]) -> ZapResponse {
        let mut r = ZapResponse::default();
        for (f, v) in Reader::new(buf) {
            match (f, v) {
                (1, Val::Len(s)) => r.rsp = String::from_utf8_lossy(s).into_owned(),
                (2, Val::Len(s)) => r.ex = String::from_utf8_lossy(s).into_owned(),
                (3, Val::Varint(n)) => r.priority = n as u32,
                (4, Val::Len(b)) => r.params = Some(Any::decode(b)),
                (5, Val::Varint(n)) => r.id = n as u32,
                (6, Val::Varint(n)) => r.order = n as u32,
                _ => {}
            }
        }
        r
    }
    pub fn encode(&self) -> Vec<u8> {
        let mut o = Vec::new();
        pb::put_str(&mut o, 1, &self.rsp);
        pb::put_str(&mut o, 2, &self.ex);
        pb::put_uint(&mut o, 3, self.priority as u64);
        if let Some(a) = &self.params {
            pb::put_bytes(&mut o, 4, &a.encode());
        }
        pb::put_uint(&mut o, 5, self.id as u64);
        pb::put_uint(&mut o, 6, self.order as u64);
        o
    }
}

// ---- stream framing (4-byte BE length prefix; see module note) ----

pub const MAX_FRAME: usize = 64 * 1024;

pub fn read_frame(r: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let n = u32::from_be_bytes(len) as usize;
    if n > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
    }
    let mut buf = vec![0u8; n];
    r.read_exact(&mut buf)?;
    Ok(buf)
}

pub fn write_frame(w: &mut impl Write, msg: &[u8]) -> io::Result<()> {
    w.write_all(&(msg.len() as u32).to_be_bytes())?;
    w.write_all(msg)?;
    w.flush()
}

// ---- typed hot-path messages (c4.pb) ----

/// C4EmberNetworkParametersPBuf.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct NetworkParameters {
    pub extended_pan_id: Vec<u8>,
    pub pan_id: u32,
    pub radio_tx_power: i32,
    pub radio_channel: u32,
    pub join_method: u32,
    pub nwk_manager_id: u32,
    pub nwk_update_id: u32,
    pub channels: u32,
}

impl NetworkParameters {
    pub fn decode(buf: &[u8]) -> NetworkParameters {
        let mut p = NetworkParameters::default();
        for (f, v) in Reader::new(buf) {
            match (f, v) {
                (1, Val::Len(b)) => p.extended_pan_id = b.to_vec(),
                (2, Val::Varint(n)) => p.pan_id = n as u32,
                (3, Val::Varint(n)) => p.radio_tx_power = n as i32,
                (4, Val::Varint(n)) => p.radio_channel = n as u32,
                (5, Val::Varint(n)) => p.join_method = n as u32,
                (6, Val::Varint(n)) => p.nwk_manager_id = n as u32,
                (7, Val::Varint(n)) => p.nwk_update_id = n as u32,
                (8, Val::Varint(n)) => p.channels = n as u32,
                _ => {}
            }
        }
        p
    }
    pub fn encode(&self) -> Vec<u8> {
        let mut o = Vec::new();
        pb::put_bytes(&mut o, 1, &self.extended_pan_id);
        pb::put_uint(&mut o, 2, self.pan_id as u64);
        pb::put_uint(&mut o, 3, self.radio_tx_power as u32 as u64);
        pb::put_uint(&mut o, 4, self.radio_channel as u64);
        pb::put_uint(&mut o, 5, self.join_method as u64);
        pb::put_uint(&mut o, 6, self.nwk_manager_id as u64);
        pb::put_uint(&mut o, 7, self.nwk_update_id as u64);
        pb::put_uint(&mut o, 8, self.channels as u64);
        o
    }
}

/// ZapSigGetNetworkParametersPBuf { status, nodeType, netParams }.
pub fn encode_get_network_parameters(status: u32, node_type: u32, np: &NetworkParameters) -> Vec<u8> {
    let mut o = Vec::new();
    pb::put_uint(&mut o, 1, status as u64);
    pb::put_uint(&mut o, 2, node_type as u64);
    pb::put_bytes(&mut o, 3, &np.encode());
    o
}

/// ZapSigU8EmberNetworkParametersPBuf { value, netParams } (formNetwork/joinNetwork).
pub fn decode_u8_network_parameters(buf: &[u8]) -> (u32, NetworkParameters) {
    let mut val = 0u32;
    let mut np = NetworkParameters::default();
    for (f, v) in Reader::new(buf) {
        match (f, v) {
            (1, Val::Varint(n)) => val = n as u32,
            (2, Val::Len(b)) => np = NetworkParameters::decode(b),
            _ => {}
        }
    }
    (val, np)
}

/// ZapSigC4EmberInitialSecurityStatePBuf → the 16-byte network key, if present.
/// Nested: ZapSig{ state=1: InitialSecurityState{ networkKey=3: KeyData{ contents=1 } } }.
pub fn decode_initial_security_network_key(buf: &[u8]) -> Option<Vec<u8>> {
    let state = embedded(buf, 1)?;
    let key = embedded(&state, 3)?; // networkKey
    embedded(&key, 1) // KeyData.contents
}

/// ZapSigU8PBuf { value } — e.g. permitJoining duration.
pub fn decode_u8(buf: &[u8]) -> u32 {
    for (f, v) in Reader::new(buf) {
        if let (1, Val::Varint(n)) = (f, v) {
            return n as u32;
        }
    }
    0
}

/// ZapStatsPBuf for getZapInfo: stackVersion(4), protocolVersion(5), stackId(6).
pub fn encode_zap_stats(stack_version: u32, protocol_version: u32, stack_id: u32) -> Vec<u8> {
    let mut stats = Vec::new();
    pb::put_uint(&mut stats, 4, stack_version as u64);
    pb::put_uint(&mut stats, 5, protocol_version as u64);
    pb::put_uint(&mut stats, 6, stack_id as u64);
    // ZapSigZapInfoPBuf { stats = 1 }
    let mut o = Vec::new();
    pb::put_bytes(&mut o, 1, &stats);
    o
}

/// Read a length-delimited sub-field's bytes (first occurrence of `field`).
fn embedded(buf: &[u8], field: u32) -> Option<Vec<u8>> {
    for (f, v) in Reader::new(buf) {
        if let (ff, Val::Len(b)) = (f, v) {
            if ff == field {
                return Some(b.to_vec());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_roundtrip() {
        let c = ZapCommand {
            cmd: "formNetwork".into(),
            priority: 1,
            params: Some(Any::pack("ZapSigU8EmberNetworkParametersPBuf", vec![1, 2, 3])),
            id: 77,
            order: 5,
        };
        let d = ZapCommand::decode(&c.encode());
        assert_eq!(d.cmd, "formNetwork");
        assert_eq!(d.id, 77);
        assert_eq!(d.order, 5);
        assert_eq!(d.params.unwrap().value, vec![1, 2, 3]);
    }

    #[test]
    fn response_roundtrip_and_any_name() {
        let any = Any::pack("ZapSigZapInfoPBuf", vec![9]);
        assert_eq!(any.message(), "ZapSigZapInfoPBuf");
        let cmd = ZapCommand { cmd: "getZapInfo".into(), id: 3, ..Default::default() };
        let r = ZapResponse::reply(&cmd, Some(any));
        let d = ZapResponse::decode(&r.encode());
        assert_eq!(d.rsp, "getZapInfo");
        assert_eq!(d.id, 3);
        assert_eq!(d.params.unwrap().message(), "ZapSigZapInfoPBuf");
    }

    #[test]
    fn framing_roundtrip() {
        let msg = ZapCommand { cmd: "getZapInfo".into(), id: 1, ..Default::default() }.encode();
        let mut stream = Vec::new();
        write_frame(&mut stream, &msg).unwrap();
        // length prefix is 4 bytes BE
        assert_eq!(&stream[..4], &(msg.len() as u32).to_be_bytes());
        let mut cur = std::io::Cursor::new(stream);
        let back = read_frame(&mut cur).unwrap();
        assert_eq!(back, msg);
    }

    #[test]
    fn network_parameters_roundtrip() {
        let np = NetworkParameters {
            extended_pan_id: vec![1, 2, 3, 4, 5, 6, 7, 8],
            pan_id: 0x1a62,
            radio_tx_power: -4i32,
            radio_channel: 15,
            channels: 0x7fff800,
            ..Default::default()
        };
        let d = NetworkParameters::decode(&np.encode());
        assert_eq!(d, np);
        assert_eq!(d.radio_tx_power, -4);
    }

    #[test]
    fn extract_network_key_from_nested_security_state() {
        // Build ZapSig{ state{ networkKey{ contents = KEY } } } and extract it.
        let key = vec![0xAAu8; 16];
        let mut keydata = Vec::new();
        pb::put_bytes(&mut keydata, 1, &key); // KeyData.contents
        let mut state = Vec::new();
        pb::put_bytes(&mut state, 3, &keydata); // InitialSecurityState.networkKey
        let mut sig = Vec::new();
        pb::put_bytes(&mut sig, 1, &state); // ZapSig.state
        assert_eq!(decode_initial_security_network_key(&sig), Some(key));
    }
}
