// SPDX-License-Identifier: GPL-3.0-or-later
//! The exec spawner: every worker is a fresh, confined process started from
//! the endpoint's saved image (DESIGN §8).
//!
//! * Spawn: a private `<tmp_dir>/<endpoint>-<n>/{work,output}`, a clean
//!   environment, the image's command line, all under the sandbox.
//! * Ready: the per-process setup (directory functions and
//!   `STACK_SETUP(true)`) followed by printing a random startup nonce; the
//!   worker is ready once the nonce appears.
//! * Execute: optional `URL_BASE`, the input, printing a fresh completion
//!   nonce, then stdin is closed. The output is everything before the nonce;
//!   the run ends when the nonce appears or the process exits.
//! * Afterwards the process tree is killed and the directory removed.

use crate::spawner::{ExecRequest, ExecResult, ExecStatus, SpawnError, Spawner, Worker};
use mp_maxima::image::Manifest;
use mp_maxima::process::maxima_string;
use mp_sandbox::{Confinement, Isolation, Profile};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

/// Upper bound on collected output and plot files, against runaway output.
const MAX_OUTPUT_BYTES: usize = 64 << 20;
const MAX_FILES_BYTES: u64 = 64 << 20;

pub struct ExecSpawner {
    pub tmp_dir: PathBuf,
    pub isolation: Arc<dyn Isolation>,
    pub startup_timeout: Duration,
    counter: AtomicU64,
}

impl ExecSpawner {
    pub fn new(tmp_dir: PathBuf, isolation: Arc<dyn Isolation>, startup_timeout: Duration) -> Self {
        ExecSpawner {
            tmp_dir,
            isolation,
            startup_timeout,
            counter: AtomicU64::new(0),
        }
    }
}

pub struct ExecWorker {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: ChildStdout,
    /// Bytes read past the startup nonce, which belong to the request.
    pending: Vec<u8>,
    dir: PathBuf,
    confinement: Option<Box<dyn Confinement>>,
}

impl Spawner for ExecSpawner {
    type Image = Manifest;
    type Worker = ExecWorker;

    async fn spawn(&self, endpoint: &str, image: &Manifest) -> Result<ExecWorker, SpawnError> {
        let n = self.counter.fetch_add(1, Ordering::Relaxed);
        let dir = self
            .tmp_dir
            .join(format!("{endpoint}-{}-{n}", std::process::id()));
        let work = dir.join("work");
        let output = dir.join("output");
        let err = |what: &str, e: &dyn std::fmt::Display| SpawnError(format!("{what}: {e}"));
        for d in [&work, &output] {
            std::fs::create_dir_all(d)
                .map_err(|e| err(&format!("cannot create {}", d.display()), &e))?;
        }
        let cleanup_dir = DirGuard(Some(dir.clone()));

        let (program, args) = image
            .run_argv
            .split_first()
            .ok_or_else(|| SpawnError("the image manifest has no command line".into()))?;
        let mut cmd = Command::new(program);
        cmd.args(args)
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("LANG", "C.UTF-8")
            .envs(image.run_env.iter().map(|(k, v)| (k, v)))
            .current_dir(&dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .kill_on_drop(true);
        let confinement = self
            .isolation
            .confine(&mut cmd, &Profile::Worker, std::slice::from_ref(&dir))
            .map_err(|e| err("cannot confine the worker", &e))?;
        let mut child = cmd.spawn().map_err(|e| {
            err(
                &format!("cannot start {program}"),
                &confinement.spawn_error(e),
            )
        })?;
        let mut stdin = child.stdin.take().expect("piped stdin");
        let mut stdout = child.stdout.take().expect("piped stdout");

        let nonce = crate::nonce();
        let setup = format!(
            "{}{}",
            Manifest::process_setup(&work, &output),
            print_nonce(&nonce)
        );
        let mut out = Vec::new();
        let ready = async {
            stdin.write_all(setup.as_bytes()).await?;
            stdin.flush().await?;
            read_until(&mut stdout, &mut out, nonce.as_bytes(), MAX_OUTPUT_BYTES).await
        };
        let pending = match tokio::time::timeout(self.startup_timeout, ready).await {
            Ok(Ok(Found::Marker(after))) => after,
            Ok(Ok(Found::Eof)) => {
                return Err(SpawnError(format!(
                    "the worker exited during startup: {}",
                    tail(&out)
                )));
            }
            Ok(Err(e)) => return Err(err("worker startup failed", &e)),
            Err(_) => {
                confinement.kill();
                return Err(SpawnError(format!(
                    "the worker was not ready within {:?}",
                    self.startup_timeout
                )));
            }
        };
        let dir = cleanup_dir.disarm();
        Ok(ExecWorker {
            child,
            stdin: Some(stdin),
            stdout,
            pending,
            dir,
            confinement: Some(confinement),
        })
    }
}

impl Worker for ExecWorker {
    async fn execute(mut self, req: ExecRequest) -> ExecResult {
        let nonce = crate::nonce();
        let mut script = String::new();
        if let Some(url) = &req.url_base {
            script.push_str(&format!("URL_BASE:{}$\n", maxima_string(url)));
        }
        script.push_str(&req.input);
        script.push('\n');
        script.push_str(&print_nonce(&nonce));

        let mut stdin = self.stdin.take().expect("unused worker");
        // Output already read past the startup nonce belongs to this run.
        let mut output = std::mem::take(&mut self.pending);
        let stdout = &mut self.stdout;
        let run = async {
            // Maxima may stop reading (quit()), so a failed write is not an
            // error by itself; the output decides.
            let _ = stdin.write_all(script.as_bytes()).await;
            let _ = stdin.shutdown().await;
            drop(stdin);
            read_until(stdout, &mut output, nonce.as_bytes(), MAX_OUTPUT_BYTES).await
        };
        let outcome = tokio::time::timeout(req.timeout, run).await;

        let confinement = self.confinement.as_ref().expect("confined");
        let status = match outcome {
            Ok(Ok(_)) => ExecStatus::Completed,
            Ok(Err(e)) => ExecStatus::Failed(format!("reading the output failed: {e}")),
            Err(_) => {
                confinement.kill();
                // Whatever was still in the pipe belongs to the partial
                // output, which is still useful to STACK.
                let mut rest = Vec::new();
                let _ = tokio::time::timeout(
                    Duration::from_millis(200),
                    self.stdout.read_to_end(&mut rest),
                )
                .await;
                let room = MAX_OUTPUT_BYTES.saturating_sub(output.len());
                output.extend_from_slice(&rest[..rest.len().min(room)]);
                ExecStatus::TimedOut
            }
        };
        confinement.kill();
        let status = if confinement.oom_killed() {
            ExecStatus::MemoryLimit
        } else {
            status
        };
        let files = match status {
            ExecStatus::Completed | ExecStatus::TimedOut => collect_files(&self.dir.join("output")),
            _ => Vec::new(),
        };
        let result = ExecResult {
            status,
            output: String::from_utf8_lossy(&output).into_owned(),
            files,
        };
        // Killing, reaping and handing the uid and directory back take a
        // moment; the response should not wait for them.
        tokio::task::spawn_blocking(move || drop(self));
        result
    }

    fn memory_bytes(&self) -> Option<u64> {
        match self.confinement.as_ref().and_then(|c| c.cgroup()) {
            Some(cg) => crate::memory::cgroup_pss(cg),
            None => self.child.id().and_then(crate::memory::pss),
        }
    }
}

impl Drop for ExecWorker {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
        if let Some(pgid) = self.child.id().and_then(|p| i32::try_from(p).ok()) {
            // SAFETY: killpg has no memory-safety preconditions.
            unsafe {
                libc::killpg(pgid, libc::SIGKILL);
            }
        }
        if let Some(c) = &self.confinement {
            c.kill();
        }
        // Reap our child before the confinement is released: until then it
        // is a zombie that still carries the worker uid, and the sandbox
        // would see the uid as busy.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while matches!(self.child.try_wait(), Ok(None)) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        // Dropping the confinement kills the rest and hands the directory
        // back; then it can be removed.
        drop(self.confinement.take());
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Removes a directory unless disarmed.
struct DirGuard(Option<PathBuf>);

impl DirGuard {
    fn disarm(mut self) -> PathBuf {
        self.0.take().expect("armed")
    }
}

impl Drop for DirGuard {
    fn drop(&mut self) {
        if let Some(d) = &self.0 {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

/// `print(...)` of the nonce, split so that the literal never appears in
/// what we send, only in what Maxima prints.
fn print_nonce(nonce: &str) -> String {
    let (a, b) = nonce.split_at(nonce.len() / 2);
    format!("print(sconcat(\"{a}\", \"{b}\"))$\n")
}

#[derive(Debug, PartialEq, Eq)]
enum Found {
    /// The marker was seen: `buf` now holds the output before it, and the
    /// bytes after the marker's line are returned.
    Marker(Vec<u8>),
    /// End of output without the marker; `buf` holds all of it.
    Eof,
}

/// Reads into `buf` (which may already hold data) until `marker` appears.
/// The caller owns `buf`, so what was read survives a cancelled read (a
/// timeout): that is the partial output.
async fn read_until<R: AsyncRead + Unpin>(
    r: &mut R,
    buf: &mut Vec<u8>,
    marker: &[u8],
    limit: usize,
) -> std::io::Result<Found> {
    let mut chunk = [0u8; 8192];
    loop {
        if let Some(pos) = find(buf, marker) {
            // Drop the rest of the marker's line (Maxima adds a space and a
            // newline) and keep anything after it.
            let line_end = buf[pos..]
                .iter()
                .position(|&b| b == b'\n')
                .map(|p| pos + p + 1);
            let after = line_end.map(|e| buf[e..].to_vec()).unwrap_or_default();
            buf.truncate(pos);
            return Ok(Found::Marker(after));
        }
        let n = r.read(&mut chunk).await?;
        if n == 0 {
            return Ok(Found::Eof);
        }
        if buf.len() + n > limit {
            return Err(std::io::Error::other("output too large"));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn tail(out: &[u8]) -> String {
    let s = String::from_utf8_lossy(out);
    let lines: Vec<&str> = s.lines().collect();
    lines[lines.len().saturating_sub(5)..].join(" | ")
}

/// The files below `dir`, by relative path, up to a total size.
fn collect_files(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let Ok(ft) = e.file_type() else { continue };
            let p = e.path();
            if ft.is_dir() {
                stack.push(p);
            } else if ft.is_file() {
                let Ok(meta) = e.metadata() else { continue };
                total += meta.len();
                if total > MAX_FILES_BYTES {
                    tracing::warn!("plot files exceed {MAX_FILES_BYTES} bytes; dropping the rest");
                    return out;
                }
                if let (Ok(rel), Ok(bytes)) = (p.strip_prefix(dir), std::fs::read(&p)) {
                    out.push((rel.to_string_lossy().into_owned(), bytes));
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn read_until_splits_at_marker() {
        let mut r: &[u8] = b"(%i4) MARK \nafter";
        let mut buf = b"(%i3) 42\n".to_vec();
        let found = read_until(&mut r, &mut buf, b"MARK", 1000).await.unwrap();
        assert_eq!(found, Found::Marker(b"after".to_vec()));
        assert_eq!(buf, b"(%i3) 42\n(%i4) ");

        let mut r: &[u8] = b"no marker";
        let mut buf = Vec::new();
        assert_eq!(
            read_until(&mut r, &mut buf, b"MARK", 1000).await.unwrap(),
            Found::Eof
        );
        assert_eq!(buf, b"no marker");

        let mut r: &[u8] = b"0123456789";
        assert!(
            read_until(&mut r, &mut Vec::new(), b"MARK", 4)
                .await
                .is_err()
        );
    }

    #[test]
    fn nonce_print_hides_literal() {
        let n = crate::nonce();
        assert_eq!(n.len(), 32);
        assert!(!print_nonce(&n).contains(&n));
    }
}
