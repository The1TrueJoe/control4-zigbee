//! EM357 NCP access: ASH framing + EZSP v4 frames + an `Ncp` trait.
//!
//! Control4's radio runs EmberZNet 4.7.2 / EZSP v4 at 115200 8N1 RTS/CTS. ASH is
//! the serial transport (same as EZSP v8, version-independent); EZSP v4 uses the
//! LEGACY frame header `[seq, frameControl, frameId]` (one-byte id), not the v8
//! extended header. ASH constants are the ones measured on real C4 radios (see
//! the openHC em357 README): CRC-16/CCITT-FALSE (init 0xFFFF), LFSR data
//! randomisation (seed 0x42, poly 0xB8), byte-stuffing of 7E/7D/11/13/18/1A.
//!
//! The real serial `Ncp` lives in the binary (ncp_serial, behind `daemon`); the
//! bridge is written against this trait so it unit-tests with `MockNcp`.

use std::collections::HashMap;
use std::io;

/// EZSP v4 frame IDs used on the AP hot path. [confirm exact ids/params against a
/// 4.7.2 capture — these are the classic pre-v8 EmberZNet values].
pub mod frame {
    pub const VERSION: u16 = 0x00;
    pub const GET_EUI64: u16 = 0x26;
    pub const GET_NODE_ID: u16 = 0x27;
    pub const NETWORK_INIT: u16 = 0x17;
    pub const GET_NETWORK_PARAMETERS: u16 = 0x28;
    pub const FORM_NETWORK: u16 = 0x1E;
    pub const LEAVE_NETWORK: u16 = 0x20;
    pub const PERMIT_JOINING: u16 = 0x22;
    pub const SET_INITIAL_SECURITY_STATE: u16 = 0x68;
    pub const SEND_UNICAST: u16 = 0x34;
    // callbacks (NCP → host)
    pub const STACK_STATUS_HANDLER: u16 = 0x19;
    pub const MESSAGE_SENT_HANDLER: u16 = 0x3F;
    pub const INCOMING_MESSAGE_HANDLER: u16 = 0x45;
}

/// Access to the EM357 as an EZSP NCP. One command → one response; callbacks are
/// polled. Keeps the bridge independent of the serial/ASH plumbing.
pub trait Ncp {
    /// Issue an EZSP command frame, return its response parameter bytes.
    fn ezsp(&mut self, frame_id: u16, params: &[u8]) -> io::Result<Vec<u8>>;
    /// Non-blocking: next unsolicited callback `(frame_id, params)`, if any.
    fn poll_callback(&mut self) -> io::Result<Option<(u16, Vec<u8>)>>;
}

// ---- ASH transport primitives ----

pub const ASH_RST: [u8; 5] = [0x1a, 0xc0, 0x38, 0xbc, 0x7e];
pub const ASH_FLAG: u8 = 0x7e;
const ASH_ESC: u8 = 0x7d;
const STUFF: [u8; 6] = [0x7e, 0x7d, 0x11, 0x13, 0x18, 0x1a];

/// CRC-16/CCITT-FALSE (init 0xFFFF, poly 0x1021), as ASH uses.
pub fn crc16(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xffff;
    for &b in data {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 { (crc << 1) ^ 0x1021 } else { crc << 1 };
        }
    }
    crc
}

/// ASH data-randomisation LFSR: seed 0x42, poly 0xB8. XOR the DATA field with it.
pub fn randomise(data: &[u8]) -> Vec<u8> {
    let mut rand: u8 = 0x42;
    let mut out = Vec::with_capacity(data.len());
    for &b in data {
        out.push(b ^ rand);
        rand = if rand & 1 != 0 { (rand >> 1) ^ 0xb8 } else { rand >> 1 };
    }
    out
}

/// Byte-stuff reserved bytes (escape with 7D, flip bit 5).
pub fn stuff(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 4);
    for &b in data {
        if STUFF.contains(&b) {
            out.push(ASH_ESC);
            out.push(b ^ 0x20);
        } else {
            out.push(b);
        }
    }
    out
}

/// Reverse `stuff`.
pub fn unstuff(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut esc = false;
    for &b in data {
        if esc {
            out.push(b ^ 0x20);
            esc = false;
        } else if b == ASH_ESC {
            esc = true;
        } else {
            out.push(b);
        }
    }
    out
}

/// Build a complete ASH DATA frame around an already-serialised EZSP frame.
/// control = (frmNum<<4) | ackNum (reTx=0). Appends CRC, stuffs, terminates 7E.
pub fn data_frame(frm_num: u8, ack_num: u8, ezsp: &[u8]) -> Vec<u8> {
    let control = ((frm_num & 7) << 4) | (ack_num & 7);
    let mut body = Vec::with_capacity(ezsp.len() + 1);
    body.push(control);
    body.extend_from_slice(&randomise(ezsp));
    let crc = crc16(&body);
    body.push((crc >> 8) as u8);
    body.push((crc & 0xff) as u8);
    let mut frame = stuff(&body);
    frame.push(ASH_FLAG);
    frame
}

/// Serialise an EZSP v4 command: legacy header `[seq, frameControl, frameId]` +
/// params. `frameControl` 0x00 for a command; sequence wraps 0..255.
pub fn ezsp_v4_command(seq: u8, frame_id: u16, params: &[u8]) -> Vec<u8> {
    let mut f = Vec::with_capacity(3 + params.len());
    f.push(seq);
    f.push(0x00); // command, no sleep/callback flags
    f.push(frame_id as u8); // v4: one-byte id
    f.extend_from_slice(params);
    f
}

// ---- a hardware-free mock for tests ----

/// Canned NCP: fixed responses per frame id + a callback queue.
#[derive(Default)]
pub struct MockNcp {
    pub responses: HashMap<u16, Vec<u8>>,
    pub callbacks: std::collections::VecDeque<(u16, Vec<u8>)>,
    pub sent: Vec<(u16, Vec<u8>)>,
}

impl MockNcp {
    pub fn with(frame_id: u16, resp: Vec<u8>) -> Self {
        let mut m = MockNcp::default();
        m.responses.insert(frame_id, resp);
        m
    }
    pub fn set(&mut self, frame_id: u16, resp: Vec<u8>) -> &mut Self {
        self.responses.insert(frame_id, resp);
        self
    }
}

impl Ncp for MockNcp {
    fn ezsp(&mut self, frame_id: u16, params: &[u8]) -> io::Result<Vec<u8>> {
        self.sent.push((frame_id, params.to_vec()));
        Ok(self.responses.get(&frame_id).cloned().unwrap_or_default())
    }
    fn poll_callback(&mut self) -> io::Result<Option<(u16, Vec<u8>)>> {
        Ok(self.callbacks.pop_front())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_ccitt_false_known_vector() {
        // CRC-16/CCITT-FALSE("123456789") == 0x29B1
        assert_eq!(crc16(b"123456789"), 0x29B1);
    }

    #[test]
    fn stuff_unstuff_roundtrip() {
        let raw = [0x00, 0x7e, 0x11, 0x42, 0x7d, 0x1a, 0x13, 0x18, 0xff];
        assert_eq!(unstuff(&stuff(&raw)), raw);
        // a flag byte really is escaped
        assert!(!stuff(&[0x7e])[..1].contains(&0x7e) || stuff(&[0x7e])[0] == ASH_ESC);
    }

    #[test]
    fn randomise_is_involutive_and_seeded() {
        let d = [0u8, 1, 2, 3, 0xaa, 0x55];
        assert_eq!(randomise(&randomise(&d)), d); // XOR stream, self-inverse
        assert_eq!(randomise(&[0x00])[0], 0x42); // first LFSR byte is the seed
    }

    #[test]
    fn data_frame_terminates_with_flag_and_carries_payload() {
        let ezsp = ezsp_v4_command(0, frame::VERSION, &[0x04]);
        assert_eq!(ezsp, vec![0x00, 0x00, 0x00, 0x04]); // seq, fc, id=version, param
        let f = data_frame(0, 0, &ezsp);
        assert_eq!(*f.last().unwrap(), ASH_FLAG);
        assert!(f.len() > ezsp.len()); // control + crc added
    }

    #[test]
    fn mock_ncp_records_and_replies() {
        let mut m = MockNcp::with(frame::VERSION, vec![0x04, 0x02, 0x00, 0x58]);
        let r = m.ezsp(frame::VERSION, &[0x04]).unwrap();
        assert_eq!(r, vec![0x04, 0x02, 0x00, 0x58]);
        assert_eq!(m.sent[0].0, frame::VERSION);
    }
}
