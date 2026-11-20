//! Real EM357 access over the serial port using ASH. The port is opened with
//! raw libc termios (not the serialport crate) so c4zapd stays pure-Rust and
//! builds static-musl like openHC's other daemons (iod, ohc-zigbee) — the
//! serialport crate's libudev dependency does not static-link cleanly. The
//! hardware path is Linux-only; on other hosts `open` errors so the daemon still
//! compiles for the maintainer's `cargo build`.
//!
//! [ASH session works from the primitives in `ezsp`; exercise/harden on the rig —
//! retransmit and error-recovery are intentionally minimal for a bring-up.]

use c4zap::ezsp::{self, Ncp};
use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

/// Byte stream to the NCP (a serial fd on Linux).
trait Port: Read + Write + Send {}
impl<T: Read + Write + Send> Port for T {}

pub struct NcpSerial {
    port: Box<dyn Port>,
    tx_frm: u8,
    rx_ack: u8,
    ezsp_seq: u8,
    rx: Vec<u8>,
    pending: std::collections::VecDeque<(u16, Vec<u8>)>,
}

impl NcpSerial {
    /// Open at `baud` (115200 for C4's 4.7.2), 8N1 + RTS/CTS, and ASH-connect.
    pub fn open(tty: &str, baud: u32) -> io::Result<NcpSerial> {
        let port = open_serial(tty, baud)?;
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
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                Err(e) => return Err(e),
            }
        }
    }

    /// Strip ASH control+CRC and de-randomise → the EZSP frame. None if not DATA.
    fn ash_data_payload(frame: &[u8]) -> Option<Vec<u8>> {
        if frame.len() < 3 {
            return None;
        }
        if frame[0] & 0x80 != 0 {
            return None; // ACK/NAK/RSTACK, not DATA
        }
        let body = &frame[1..frame.len() - 2]; // drop 2-byte CRC
        Some(ezsp::randomise(body))
    }

    fn send_ack(&mut self) -> io::Result<()> {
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

// ---- the port, per platform ----

#[cfg(target_os = "linux")]
fn open_serial(tty: &str, baud: u32) -> io::Result<Box<dyn Port>> {
    Ok(Box::new(linux::LinuxSerial::open(tty, baud)?))
}

#[cfg(not(target_os = "linux"))]
fn open_serial(_tty: &str, _baud: u32) -> io::Result<Box<dyn Port>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "c4zapd serial NCP is Linux-only (build/run on the openHC box)",
    ))
}

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::CString;
    use std::io::{self, Read, Write};
    use std::os::unix::io::RawFd;

    pub struct LinuxSerial {
        fd: RawFd,
    }

    impl LinuxSerial {
        /// 8N1 + hardware (RTS/CTS) flow, raw mode, read timeout VTIME=2 (0.2s).
        pub fn open(tty: &str, baud: u32) -> io::Result<LinuxSerial> {
            let path = CString::new(tty).map_err(|_| io::Error::other("bad tty path"))?;
            let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDWR | libc::O_NOCTTY) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let s = LinuxSerial { fd };
            s.configure(baud)?;
            Ok(s)
        }

        fn configure(&self, baud: u32) -> io::Result<()> {
            let speed = match baud {
                57600 => libc::B57600,
                115200 => libc::B115200,
                230400 => libc::B230400,
                _ => libc::B115200,
            };
            unsafe {
                let mut t: libc::termios = std::mem::zeroed();
                if libc::tcgetattr(self.fd, &mut t) != 0 {
                    return Err(io::Error::last_os_error());
                }
                libc::cfmakeraw(&mut t);
                libc::cfsetispeed(&mut t, speed);
                libc::cfsetospeed(&mut t, speed);
                t.c_cflag |= libc::CLOCAL | libc::CREAD | libc::CRTSCTS;
                t.c_cflag &= !libc::PARENB; // 8N1
                t.c_cflag &= !libc::CSTOPB;
                t.c_cc[libc::VMIN] = 0;
                t.c_cc[libc::VTIME] = 2; // 0.2s inter-byte read timeout
                if libc::tcsetattr(self.fd, libc::TCSANOW, &t) != 0 {
                    return Err(io::Error::last_os_error());
                }
                libc::tcflush(self.fd, libc::TCIOFLUSH);
            }
            Ok(())
        }
    }

    impl Read for LinuxSerial {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = unsafe { libc::read(self.fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(n as usize)
            }
        }
    }

    impl Write for LinuxSerial {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let n = unsafe { libc::write(self.fd, buf.as_ptr() as *const libc::c_void, buf.len()) };
            if n < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(n as usize)
            }
        }
        fn flush(&mut self) -> io::Result<()> {
            unsafe { libc::tcdrain(self.fd) };
            Ok(())
        }
    }

    impl Drop for LinuxSerial {
        fn drop(&mut self) {
            unsafe { libc::close(self.fd) };
        }
    }
}
