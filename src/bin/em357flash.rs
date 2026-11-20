//! em357flash — provision an EM357 that is stuck on Control4 manufacturing-test
//! firmware ("Control4 MFG UUT Radio", part 920-00017).
//!
//! Some EA-family units shipped with the Silicon Labs mfg-test image on the
//! EM357 and were never provisioned with a Zigbee NCP. openHC's `zigbee` tool
//! cannot reflash them: it reaches the serial bootloader only by issuing an EZSP
//! `launchStandaloneBootloader`, and there is no EZSP app on an mfgtest radio.
//!
//! The mfgtest shell DOES have a `bootloader` command that drops the part into
//! its EM357 serial bootloader (v45 bA8). This tool drives that: on ONE
//! continuously-open port (so the bootloader's inactivity timeout never fires)
//! it sends `bootloader`, then `1` (upload), XMODEM-CRC uploads the .ebl, then
//! `2` (run). Once a real NCP is on the radio, `zigbee --flash` / `--restore-stock`
//! work normally and this tool is no longer needed.
//!
//! Linux only. Usage: `em357flash <tty> <ebl> [baud]` (baud defaults to 115200).
//! The .ebl is NOT shipped here — use openHC's 6.7.8 image
//! (/usr/share/ohc/zigbee/em357-ncp.ebl) or Control4's own, extracted at runtime.

use std::ffi::CString;
use std::os::unix::io::RawFd;
use std::thread::sleep;
use std::time::{Duration, Instant};

struct Ser {
    fd: RawFd,
}

impl Ser {
    fn open(tty: &str, baud: i32) -> Ser {
        let p = CString::new(tty).unwrap();
        let fd = unsafe { libc::open(p.as_ptr(), libc::O_RDWR | libc::O_NOCTTY) };
        assert!(fd >= 0, "open {tty} failed");
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            libc::tcgetattr(fd, &mut t);
            libc::cfmakeraw(&mut t);
            let sp = if baud == 57600 { libc::B57600 } else { libc::B115200 };
            libc::cfsetispeed(&mut t, sp);
            libc::cfsetospeed(&mut t, sp);
            t.c_cflag |= libc::CLOCAL | libc::CREAD;
            t.c_cflag &= !libc::CRTSCTS; // bootloader XMODEM: no hardware flow
            t.c_cflag &= !(libc::PARENB | libc::CSTOPB);
            t.c_cc[libc::VMIN] = 0;
            t.c_cc[libc::VTIME] = 2; // 0.2s read timeout
            libc::tcsetattr(fd, libc::TCSANOW, &t);
            libc::tcflush(fd, libc::TCIOFLUSH);
        }
        Ser { fd }
    }
    fn w(&self, b: &[u8]) {
        let mut o = 0;
        while o < b.len() {
            let n = unsafe { libc::write(self.fd, b[o..].as_ptr() as *const _, b.len() - o) };
            assert!(n > 0, "write");
            o += n as usize;
        }
        unsafe { libc::tcdrain(self.fd) };
    }
    fn rb(&self) -> Option<u8> {
        let mut b = [0u8; 1];
        let n = unsafe { libc::read(self.fd, b.as_mut_ptr() as *mut _, 1) };
        if n == 1 { Some(b[0]) } else { None }
    }
    fn drain(&self, ms: u64) -> Vec<u8> {
        let mut v = Vec::new();
        let end = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < end {
            if let Some(b) = self.rb() {
                v.push(b);
            }
        }
        v
    }
    fn wait_byte(&self, target: u8, ms: u64) -> bool {
        let end = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < end {
            if self.rb() == Some(target) {
                return true;
            }
        }
        false
    }
    fn rb_wait(&self, ms: u64) -> Option<u8> {
        let end = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < end {
            if let Some(b) = self.rb() {
                return Some(b);
            }
        }
        None
    }
}

impl Drop for Ser {
    fn drop(&mut self) {
        unsafe { libc::close(self.fd) };
    }
}

/// CRC-16/XMODEM (init 0x0000, poly 0x1021), as the EM357 bootloader expects.
fn crc_xmodem(d: &[u8]) -> u16 {
    let mut c: u16 = 0;
    for &b in d {
        c ^= (b as u16) << 8;
        for _ in 0..8 {
            c = if c & 0x8000 != 0 { (c << 1) ^ 0x1021 } else { c << 1 };
        }
    }
    c
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    if a.len() < 3 {
        eprintln!("usage: em357flash <tty> <ebl> [baud]");
        std::process::exit(2);
    }
    let tty = &a[1];
    let ebl = std::fs::read(&a[2]).expect("read ebl");
    let baud: i32 = a.get(3).and_then(|s| s.parse().ok()).unwrap_or(115200);
    let s = Ser::open(tty, baud);

    // 1) Into the bootloader. Works from the mfgtest prompt (the `bootloader`
    //    command) or from an already-present bootloader (ignored). Don't gate on
    //    the banner text — the definitive signal is the 'C' after '1'.
    s.drain(300);
    s.w(b"\r\n");
    sleep(Duration::from_millis(200));
    s.drain(300);
    s.w(b"bootloader\r\n");
    let banner = s.drain(1800);
    eprintln!("after 'bootloader': {:?}", String::from_utf8_lossy(&banner));

    // 2) '1' = upload ebl; the bootloader then streams 'C' (XMODEM-CRC request).
    let mut got_c = false;
    for attempt in 0..3 {
        s.w(b"1\r\n");
        if s.wait_byte(b'C', 3000) {
            got_c = true;
            break;
        }
        eprintln!("attempt {attempt}: no 'C' yet; re-entering bootloader");
        s.w(b"\r\nbootloader\r\n");
        s.drain(1200);
    }
    if !got_c {
        eprintln!("no 'C' (XMODEM-CRC start) after retries; aborting");
        std::process::exit(1);
    }
    eprintln!("got 'C' — uploading {} bytes", ebl.len());

    // 3) XMODEM-CRC blocks. Robust against the EM357 dropping bytes while it
    //    writes flash: drain stale input before each (re)send, treat
    //    NAK/'C'/timeout as resend (duplicate blocks are idempotent), pace a bit.
    let mut blk: u8 = 1;
    for (i, chunk) in ebl.chunks(128).enumerate() {
        let mut data = [0x1au8; 128];
        data[..chunk.len()].copy_from_slice(chunk);
        let crc = crc_xmodem(&data);
        let mut f = Vec::with_capacity(133);
        f.push(0x01);
        f.push(blk);
        f.push(255 - blk);
        f.extend_from_slice(&data);
        f.push((crc >> 8) as u8);
        f.push((crc & 0xff) as u8);
        let mut ok = false;
        for attempt in 0..12 {
            while s.rb().is_some() {} // drain stale
            s.w(&f);
            match s.rb_wait(4000) {
                Some(0x06) => {
                    ok = true;
                    break;
                }
                Some(0x15) | Some(b'C') | None => {
                    if attempt >= 2 {
                        eprintln!("blk {blk} (#{i}) attempt {attempt}: resend");
                    }
                }
                Some(x) => eprintln!("blk {blk}: got 0x{x:02x}, resend"),
            }
            sleep(Duration::from_millis(5));
        }
        if !ok {
            eprintln!("block {blk} (#{i}) failed after retries");
            std::process::exit(1);
        }
        blk = blk.wrapping_add(1);
        sleep(Duration::from_millis(3));
    }

    // 4) EOT -> ACK.
    for _ in 0..5 {
        s.w(&[0x04]);
        if s.rb_wait(2000) == Some(0x06) {
            break;
        }
    }
    eprintln!("upload done");

    // 5) Run the freshly-flashed app.
    sleep(Duration::from_millis(300));
    s.w(b"2\r\n");
    sleep(Duration::from_millis(800));
    eprintln!("after 'run': {:?}", String::from_utf8_lossy(&s.drain(800)));
    eprintln!("OK");
}
