//! Ask the terminal how wide an ambiguous character actually is.
//!
//! Beats inferring from $LANG — this measures what actually happened.

use std::io::{IsTerminal, Read, Write};
use std::os::fd::AsRawFd;

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

const POLLIN: i16 = 0x0001;

unsafe extern "C" {
    unsafe fn poll(fds: *mut PollFd, nfds: u32, timeout: i32) -> i32;
}

pub fn ambiguous_width() -> Option<usize> {
    if !std::io::stdout().is_terminal() {
        return None;
    }
    let mut tty_out = std::fs::OpenOptions::new().write(true).open("/dev/tty").ok()?;
    let mut tty_in = std::fs::File::open("/dev/tty").ok()?;
    let saved = crate::tty::raw_mode()?;

    let result = (|| -> Option<usize> {
        tty_out.write_all(b"\r").ok()?;
        tty_out.write_all("·".as_bytes()).ok()?; // the character under test
        tty_out.write_all(b"\x1b[6n").ok()?; // cursor position report
        tty_out.flush().ok()?;

        let mut resp = Vec::new();
        let mut buf = [0u8; 32];
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(300);
        while !resp.contains(&b'R') {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                break;
            }
            let mut pfd = PollFd {
                fd: tty_in.as_raw_fd(),
                events: POLLIN,
                revents: 0,
            };
            let ready = unsafe { poll(&mut pfd, 1, left.as_millis().min(300) as i32) };
            if ready <= 0 || (pfd.revents & POLLIN) == 0 {
                break;
            }
            match tty_in.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => resp.extend_from_slice(&buf[..n]),
            }
        }
        let _ = tty_out.write_all(b"\r \r"); // wipe the probe character
        let _ = tty_out.flush();
        let s = String::from_utf8_lossy(&resp);
        let (_, after) = s.split_once(';')?;
        let col: usize = after.trim_end_matches(['R', '\u{1b}', '[']).trim().parse().ok()?;
        Some((col.saturating_sub(1)).clamp(1, 2))
    })();

    crate::tty::restore(Some(saved));
    result
}
