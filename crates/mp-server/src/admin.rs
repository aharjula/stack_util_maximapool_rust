// SPDX-License-Identifier: GPL-3.0-or-later
//! The admin socket: the server's control interface for `maximapool status`
//! and `maximapool reload`.
//!
//! The configuration is never changed over HTTP. Instead the server listens
//! on a Unix socket (`admin_socket`, by default
//! `/run/maximapool/admin.sock`) with mode 0660, owned by the server's user
//! and the configured `admin_group`; file permissions are the access control.
//! Members of that group can see the full status, including endpoints that
//! require authentication, and start reloads. The requesting user's uid is
//! logged with every reload event.
//!
//! At start, a socket file that still answers means another server is
//! running, which is an error; a stale file is replaced. The file is removed
//! when the server exits.
//!
//! # Protocol
//!
//! The client sends one JSON line, `{"cmd":"status"}` or
//! `{"cmd":"reload","endpoints":["name",...]}` (an empty list means every
//! endpoint). The server answers with newline-delimited JSON [`Event`]s:
//! progress, warnings and errors, the decision for each endpoint, its final
//! state, and finally `done` with `ok`, which is true only if every affected
//! endpoint ended up ready.

use crate::reload::{Event, Server, Sink};
use serde::Deserialize;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

const MAX_REQUEST: u64 = 64 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Deserialize, PartialEq)]
#[serde(tag = "cmd", rename_all = "lowercase", deny_unknown_fields)]
pub enum Request {
    Status,
    Reload {
        #[serde(default)]
        endpoints: Vec<String>,
    },
}

/// Creates the socket; part of the privileged setup (the group change needs
/// `CAP_CHOWN` unless the server is a member). A stale socket file is
/// replaced; one that answers belongs to a running server, which is an error.
pub fn bind(path: &Path, group: Option<&str>) -> Result<std::os::unix::net::UnixListener, String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    if path.exists() {
        if std::os::unix::net::UnixStream::connect(path).is_ok() {
            return Err(format!(
                "admin socket {} is in use: is another maximapool server running?",
                path.display()
            ));
        }
        std::fs::remove_file(path)
            .map_err(|e| format!("cannot remove the stale {}: {e}", path.display()))?;
    }
    let listener = std::os::unix::net::UnixListener::bind(path)
        .map_err(|e| format!("cannot create the admin socket {}: {e}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660))
        .map_err(|e| format!("cannot set the mode of {}: {e}", path.display()))?;
    if let Some(g) = group {
        let gid = group_id(g).ok_or_else(|| format!("admin_group '{g}' does not exist"))?;
        std::os::unix::fs::chown(path, None, Some(gid))
            .map_err(|e| format!("cannot give {} to group '{g}': {e}", path.display()))?;
    }
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("admin socket: {e}"))?;
    Ok(listener)
}

fn group_id(name: &str) -> Option<u32> {
    let c = std::ffi::CString::new(name).ok()?;
    let mut grp: libc::group = unsafe { std::mem::zeroed() };
    let mut buf = vec![0 as libc::c_char; 16384];
    let mut out: *mut libc::group = std::ptr::null_mut();
    // SAFETY: all pointers are valid for the call; the result points into buf.
    let rc =
        unsafe { libc::getgrnam_r(c.as_ptr(), &mut grp, buf.as_mut_ptr(), buf.len(), &mut out) };
    (rc == 0 && !out.is_null()).then_some(grp.gr_gid)
}

/// Accepts admin connections until the runtime stops.
pub async fn serve(listener: UnixListener, server: Arc<Server>) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                tokio::spawn(handle(stream, server.clone()));
            }
            Err(e) => {
                tracing::warn!("admin socket accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

async fn handle(stream: UnixStream, server: Arc<Server>) {
    let peer = stream
        .peer_cred()
        .map(|c| format!("uid {}", c.uid()))
        .unwrap_or_else(|_| "an unknown user".into());
    let (read, mut write) = stream.into_split();
    let mut line = String::new();
    let mut reader = BufReader::new(read.take(MAX_REQUEST));
    let request = match tokio::time::timeout(REQUEST_TIMEOUT, reader.read_line(&mut line)).await {
        Ok(Ok(n)) if n > 0 => {
            serde_json::from_str::<Request>(line.trim()).map_err(|e| format!("bad request: {e}"))
        }
        Ok(Ok(_)) => Err("empty request".into()),
        Ok(Err(e)) => Err(format!("cannot read the request: {e}")),
        Err(_) => Err("no request within 10 s".into()),
    };
    let request = match request {
        Ok(r) => r,
        Err(message) => {
            for e in [
                Event::Error {
                    endpoint: None,
                    message,
                },
                Event::Done {
                    ok: false,
                    ready: Vec::new(),
                    failed: Vec::new(),
                },
            ] {
                let _ = send(&mut write, &e).await;
            }
            return;
        }
    };
    match request {
        Request::Status => {
            let (status, _) = crate::http::overview_json(&server.app, true);
            let _ = send(&mut write, &Event::Status { status }).await;
            let _ = send(
                &mut write,
                &Event::Done {
                    ok: true,
                    ready: Vec::new(),
                    failed: Vec::new(),
                },
            )
            .await;
        }
        Request::Reload { endpoints } => {
            tracing::info!("reload requested by {peer}");
            let (sink, mut rx) = Sink::channel();
            // The reload finishes even if the client disconnects.
            tokio::spawn(async move { server.reload(&endpoints, &sink).await });
            let mut connected = true;
            while let Some(e) = rx.recv().await {
                if connected && send(&mut write, &e).await.is_err() {
                    connected = false;
                }
                if matches!(e, Event::Done { .. }) {
                    break;
                }
            }
        }
    }
}

async fn send<W: AsyncWriteExt + Unpin>(w: &mut W, e: &Event) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(e).expect("event serialises");
    line.push(b'\n');
    w.write_all(&line).await?;
    w.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests() {
        assert_eq!(
            serde_json::from_str::<Request>(r#"{"cmd":"status"}"#).unwrap(),
            Request::Status
        );
        assert_eq!(
            serde_json::from_str::<Request>(r#"{"cmd":"reload"}"#).unwrap(),
            Request::Reload { endpoints: vec![] }
        );
        assert_eq!(
            serde_json::from_str::<Request>(r#"{"cmd":"reload","endpoints":["a"]}"#).unwrap(),
            Request::Reload {
                endpoints: vec!["a".into()]
            }
        );
        assert!(serde_json::from_str::<Request>(r#"{"cmd":"shutdown"}"#).is_err());
    }

    #[test]
    fn refuses_a_socket_in_use() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sub/admin.sock");
        let l = bind(&p, None).unwrap();
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o660);
        assert!(bind(&p, None).unwrap_err().contains("in use"));
        drop(l);
        // The file is left behind but nobody answers: it is replaced.
        bind(&p, None).unwrap();
        assert!(bind(&p, Some("no-such-group-hopefully")).is_err());
    }
}
