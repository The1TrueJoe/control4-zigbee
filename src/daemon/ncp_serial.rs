//! Real EM357 access over the serial port using ASH. [works in principle from
//! the ASH primitives in `ezsp`; exercise/harden on the rig — retransmit and
//! error-recovery are intentionally minimal for a request/response bring-up.]

use c4zap::ezsp::{self, Ncp};
use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

pub struct NcpSerial {
    port: Box<dyn serialport::SerialPort>,
    tx_frm: u8, // our outgoing ASH frame number (0..7)
    rx_ack: u8, // next frame number we expect from the NCP
    ezsp_seq: u8,
    rx: Vec<u8>, // buffered bytes between flag delimiters
    pending: std::collections::VecDeque<(u16, Vec<u8>)>, // callbacks seen while awaiting a reply
}

impl NcpSerial {
    /// Open at `baud` (115200 for C4's 4.7.2), RTS/CTS, and ASH-connect (RST→RSTACK).
    pub fn open(tty: &str, baud: u32) -> io::Result<NcpSerial> {
        let port = serialport::new(tty, baud)
            .data_bits(serialport::DataBits::Eight)
            .parity(serialport::Parity::None)
            .stop_bits(serialport::StopBits::One)
            .flow_control(serialport::FlowControl::Hardware)
            .timeout(Duration::from_millis(250))
            .open()
            .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?;
        let mut ncp = NcpSerial {
            port,
            tx_frm: 0,
            rx_ack: 0,
            ezsp_seq: 0,
            rx: Vec::new(),
            pending: Default::default(),
        };
        ncp.connect()?;
        Ok(ncp)
    }

    fn connect(&mut self) -> io::Result<()> {
        self.port.write_all(&ezsp::ASH_RST)?;
        self.port.flush()?;
        // Expect an RSTACK frame (control 0xc1) within a short window.
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Some(frame) = self.read_ash_frame()? {
                if frame.first() == Some(&0xc1) {
                    self.tx_frm = 0;
                    self.rx_ack = 0;
                    return Ok(());
                }
            }
        }
        Err(io::Error::new(io::ErrorKind::TimedOut, "no RSTACK from NCP"))
    }

    /// Read one ASH frame (bytes between 0x7E flags), unstuffed. None on timeout.
    fn read_ash_frame(&mut self) -> io::Result<Option<Vec<u8>>> {
        let mut byte = [0u8; 1];
        loop {
            match self.port.read(&mut byte) {
                Ok(0) => return Ok(None),
                Ok(_) => {
                    if byte[0] == ezsp::ASH_FLAG {
                        if self.rx.is_empty() {
                            continue;
                        }
                        let frame = ezsp::unstuff(&self.rx);
                        self.rx.clear();
                        return Ok(Some(frame));
                    } else if byte[0] == 0x1a {
                        self.rx.clear(); // CANCEL
                    } else {
                        self.rx.push(byte[0]);
                    }
                }
                Err(ref e) if e.kind() == io::ErrorKind::TimedOut => return Ok(None),
                Err(e) => return Err(e),
            }
        }
    }

    /// Strip ASH control+CRC and de-randomise → the EZSP frame. None if not a DATA frame.
    fn ash_data_payload(frame: &[u8]) -> Option<Vec<u8>> {
        if frame.len() < 3 {
            return None;
        }
        let control = frame[0];
        if control & 0x80 != 0 {
            return None; // not a DATA frame (ACK/NAK/RSTACK)
        }
        let body = &frame[1..frame.len() - 2]; // drop 2-byte CRC
        Some(ezsp::randomise(body))
    }

    fn send_ack(&mut self) -> io::Result<()> {
        // ASH ACK: control 0b1000_0aaa (ackNum = rx_ack), + CRC, + flag.
        let control = 0x80 | (self.rx_ack & 7);
        let mut body = vec![control];
        let crc = ezsp::crc16(&body);
        body.push((crc >> 8) as u8);
        body.push((crc & 0xff) as u8);
        let mut f = ezsp::stuff(&body);
        f.push(ezsp::ASH_FLAG);
        self.port.write_all(&f)?;
        self.port.flush()
    }
}

impl Ncp for NcpSerial {
    fn ezsp(&mut self, frame_id: u16, params: &[u8]) -> io::Result<Vec<u8>> {
        let seq = self.ezsp_seq;
        self.ezsp_seq = self.ezsp_seq.wrapping_add(1);
        let frame = ezsp::ezsp_v4_command(seq, frame_id, params);
        let ash = ezsp::data_frame(self.tx_frm, self.rx_ack, &frame);
        self.port.write_all(&ash)?;
        self.port.flush()?;
        self.tx_frm = (self.tx_frm + 1) & 7;

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let Some(f) = self.read_ash_frame()? else { continue };
            let Some(payload) = Self::ash_data_payload(&f) else { continue };
            self.rx_ack = (self.rx_ack + 1) & 7;
            let _ = self.send_ack();
            // EZSP v4 response: [seq, frameControl, frameId, ...params]
            if payload.len() >= 3 {
                let id = payload[2] as u16;
                let body = payload[3..].to_vec();
                if id == frame_id {
                    return Ok(body);
                }
                self.pending.push_back((id, body)); // a callback arrived first
            }
        }
        Err(io::Error::new(io::ErrorKind::TimedOut, format!("no EZSP reply to 0x{frame_id:02x}")))
    }

    fn poll_callback(&mut self) -> io::Result<Option<(u16, Vec<u8>)>> {
        if let Some(cb) = self.pending.pop_front() {
            return Ok(Some(cb));
        }
        let Some(f) = self.read_ash_frame()? else { return Ok(None) };
        let Some(payload) = Self::ash_data_payload(&f) else { return Ok(None) };
        self.rx_ack = (self.rx_ack + 1) & 7;
        let _ = self.send_ack();
        if payload.len() >= 3 {
            return Ok(Some((payload[2] as u16, payload[3..].to_vec())));
        }
        Ok(None)
    }
}
