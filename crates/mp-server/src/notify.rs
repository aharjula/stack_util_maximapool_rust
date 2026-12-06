// SPDX-License-Identifier: GPL-3.0-or-later
//! systemd service notifications (`Type=notify`), without libsystemd.
//!
//! `READY=1` is sent once the port and the admin socket accept connections,
//! not when the images are built: requests queue meanwhile, and a first
//! build can take longer than a start timeout should. `STATUS=` tells
//! `systemctl status` how the endpoints are doing, and `STOPPING=1` marks a
//! graceful stop.

use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::sync::OnceLock;

struct Notifier {
    socket: UnixDatagram,
    addr: SocketAddr,
}

static NOTIFIER: OnceLock<Option<Notifier>> = OnceLock::new();

/// Takes `NOTIFY_SOCKET` from the environment, so that no child (probe,
/// build, worker) inherits it. Call during the single-threaded setup.
pub fn init() {
    let path = std::env::var_os("NOTIFY_SOCKET");
    // SAFETY: called before any other thread exists.
    unsafe { std::env::remove_var("NOTIFY_SOCKET") };
    let notifier = path.and_then(|p| {
        let bytes = std::os::unix::ffi::OsStrExt::as_bytes(p.as_os_str()).to_vec();
        let addr = match bytes.strip_prefix(b"@") {
            Some(name) => SocketAddr::from_abstract_name(name),
            None => SocketAddr::from_pathname(std::path::Path::new(&p)),
        };
        let r = addr.and_then(|addr| {
            Ok(Notifier {
                socket: UnixDatagram::unbound()?,
                addr,
            })
        });
        r.map_err(|e| eprintln!("warning: NOTIFY_SOCKET is unusable: {e}"))
            .ok()
    });
    let _ = NOTIFIER.set(notifier);
}

fn send(state: &str) {
    if let Some(Some(n)) = NOTIFIER.get() {
        if let Err(e) = n.socket.send_to_addr(state.as_bytes(), &n.addr) {
            tracing::debug!("systemd notification failed: {e}");
        }
    }
}

pub fn ready() {
    send("READY=1");
}

pub fn stopping() {
    send("STOPPING=1");
}

/// One line for `systemctl status`.
pub fn status(text: &str) {
    send(&format!("STATUS={}", text.replace('\n', " ")));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sends_to_a_path_socket() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("notify");
        let rx = UnixDatagram::bind(&p).unwrap();
        // SAFETY: the variable is read back by init() in this test only.
        unsafe { std::env::set_var("NOTIFY_SOCKET", &p) };
        init();
        assert!(std::env::var_os("NOTIFY_SOCKET").is_none());
        ready();
        status("2 endpoints\nready");
        let mut buf = [0u8; 256];
        let n = rx.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"READY=1");
        let n = rx.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"STATUS=2 endpoints ready");
    }
}
