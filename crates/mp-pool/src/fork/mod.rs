// SPDX-License-Identifier: GPL-3.0-or-later
//! The SBCL fork spawner's mother: a running copy of an endpoint's image that
//! forks workers on request.
//!
//! Starting a saved SBCL image costs about 30 ms and 13 MB of private memory
//! per worker, almost all of it spent mapping and touching the image. A child
//! forked from a process that has already done that is ready in about 5 ms
//! and shares those pages with it, needing well under 2 MB of its own. The
//! fork spawner is opt-in (`[pool] spawner = "fork"`, or per endpoint in
//! `endpoint.toml`) and only used for images that run on SBCL; other Lisps
//! always use the exec spawner.
//!
//! # Privileges
//!
//! The mother runs as root, because its children must be able to apply the
//! whole worker sandbox: switch to a worker user id, create namespaces, mount
//! and join a cgroup. Before it serves any request it gives up every
//! capability except `CAP_SETUID`, `CAP_SETGID` and `CAP_SYS_ADMIN`, and
//! asks the kernel to kill it when the server dies. It runs only
//! the administrator's STACK code from the image and the Lisp code of
//! `mother.lisp`; it never evaluates a request. Untrusted input reaches only
//! the children, after they have applied the same sandbox an exec'd worker
//! gets: worker uid, namespaces, read-only mounts, resource limits,
//! `no_new_privs`, seccomp and the worker's cgroup.
//!
//! # Starting the mother
//!
//! The first time an image is used, a throwaway run of the image compiles
//! `mother.lisp` (built into the server binary) into a fasl file in
//! `<tmp_dir>/<endpoint>-mother/`. The mother then starts as the image with a
//! `SOCK_SEQPACKET` socket as descriptor 3, loads the fasl and calls its
//! `run`, which answers `(:ready PID)` and then serves requests. Loading
//! compiled code matters: running the compiler inside the mother touched
//! about 60 MB of the image, and every page the mother touches is no longer
//! shared cheaply with its children. The mother also collects garbage every
//! 2 MB instead of SBCL's default 50 MB, so that its own small allocations do
//! not spread over fresh pages; each child restores the default.
//!
//! # One request
//!
//! For each worker the server prepares the sandbox exactly as for an exec'd
//! worker, but instead of applying it in Rust it renders the plan as an
//! s-expression ([`mp_sandbox::ForkPlan`]) and sends one message: the plan,
//! the environment, the working directory, and the descriptors as
//! `SCM_RIGHTS` ancillary data (the failure-report pipe, the worker cgroup's
//! `cgroup.procs`, and the read and write ends of the worker's standard
//! input and output). The mother forks and replies `(:forked PID)`. The child
//! becomes the worker: it makes the descriptors its standard streams, applies
//! the plan, closes everything else, and returns into the Maxima REPL waiting
//! for input, like a freshly started image. From there the readiness and
//! execution protocol is the exec spawner's.
//!
//! The mother reaps its children. The server kills a forked worker through a
//! pidfd opened right after the fork, its process group and its
//! confinement, as it does for an exec'd worker.
//!
//! # Lifetime and failures
//!
//! A mother belongs to one [`crate::exec::WorkerImage`] and stops when that
//! image is dropped, so a reload that replaces the image also replaces the
//! mother. If the mother cannot be started or stops answering,
//! [`Mother::fork`] reports [`ForkError::Down`]; the spawner then falls back
//! to executing the image, and a new start of the mother is tried after a
//! backoff that doubles up to a minute. A child that fails to apply its plan
//! reports the step and the errno over the report pipe, which turns into a
//! spawn error naming that step. The mother's own memory is counted in the
//! pool's memory budget ([`Mother::memory_bytes`]).

mod check;
pub use check::ForkLauncher;
mod mothers;
pub use mothers::Mothers;

use mp_maxima::image::Manifest;
use mp_maxima::process::maxima_string;
use mp_sandbox::ForkPlan;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};

/// The Lisp side, built into the binary.
pub const MOTHER_LISP: &str = include_str!("mother.lisp");

/// How long a started mother may take to load and report ready.
const START_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a fork request may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// The capabilities the mother keeps (bits 0–31): CAP_SETGID, CAP_SETUID and
/// CAP_SYS_ADMIN (namespaces, mounts, hostname). Worker directories are
/// mode 0755, so entering one before dropping to its uid needs no
/// CAP_DAC_OVERRIDE.
const MOTHER_CAPABILITIES: u32 = (1 << 6) | (1 << 7) | (1 << 21);

/// Why the mother could not fork a worker.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ForkError {
    /// The mother is not available; the exec spawner should be used.
    #[error("the fork spawner's mother is not available: {0}")]
    Down(String),
    /// The mother refused this request (it is still up).
    #[error("the mother could not fork: {0}")]
    Refused(String),
}

/// A request's stdio for the child: its stdin read end and stdout write end,
/// and a separate stderr write end if it should not share stdout.
pub struct ChildStdio {
    /// The read end of the worker's standard input.
    pub stdin: OwnedFd,
    /// The write end of the worker's standard output.
    pub stdout: OwnedFd,
    /// Its standard error; without one it shares standard output.
    pub stderr: Option<OwnedFd>,
}

/// The mother process of one endpoint image, started on first use and
/// stopped when dropped (see the module documentation).
pub struct Mother {
    endpoint: String,
    argv: Vec<String>,
    env: Vec<(String, String)>,
    /// Where `mother.lisp` is written and the mother runs.
    dir: PathBuf,
    state: tokio::sync::Mutex<State>,
    /// The running mother's pid, 0 when none: readable without the lock.
    pid: std::sync::atomic::AtomicU32,
    /// Namespaces the mother creates for itself and its children share
    /// (see [`mp_sandbox::Isolation::fork_mother_namespaces`]).
    namespaces: libc::c_int,
}

/// How a fork request spent its time, apart from the fork itself.
pub struct ForkTiming {
    /// Waiting for the mother, which forks one at a time.
    pub queued: Duration,
    /// The mother's time on a CPU and waiting for one while it forked, when
    /// it was already running.
    pub mother: Option<(Duration, Duration)>,
}

#[derive(Default)]
struct State {
    running: Option<Running>,
    failures: u32,
    retry_at: Option<Instant>,
}

struct Running {
    /// Kept so that dropping the mother kills it.
    _process: Child,
    socket: AsyncFd<OwnedFd>,
    pid: u32,
}

impl Mother {
    /// A mother for `endpoint`'s image described by `manifest`, which keeps
    /// its compiled code in `dir`, for children confined by `isolation`
    /// (the namespaces their plans leave to the mother come from it).
    /// Nothing starts until the first fork.
    pub fn new(
        endpoint: &str,
        manifest: &Manifest,
        dir: &Path,
        isolation: &dyn mp_sandbox::Isolation,
    ) -> Mother {
        Mother {
            endpoint: endpoint.to_string(),
            argv: manifest.run_argv.clone(),
            env: manifest.run_env.clone(),
            dir: dir.to_path_buf(),
            state: tokio::sync::Mutex::new(State::default()),
            pid: std::sync::atomic::AtomicU32::new(0),
            namespaces: isolation.fork_mother_namespaces(),
        }
    }

    /// The mother's pid, if it is running.
    pub fn pid(&self) -> Option<u32> {
        match self.pid.load(std::sync::atomic::Ordering::Relaxed) {
            0 => None,
            p => Some(p),
        }
    }

    /// The mother's memory (PSS, bytes), 0 when it is not running. Its
    /// workers' PSS already includes their share of the pages they have in
    /// common with it; this is the rest.
    pub fn memory_bytes(&self) -> u64 {
        self.pid().and_then(crate::memory::pss).unwrap_or(0)
    }

    /// Forks a child that runs `plan` with `stdio`; returns its pid. The
    /// child becomes a worker waiting for input, or, with `exec`, runs that
    /// program (the sandbox checks use this).
    pub async fn fork(
        &self,
        plan: ForkPlan,
        stdio: ChildStdio,
        exec: Option<&[String]>,
    ) -> Result<u32, ForkError> {
        self.fork_timed(plan, stdio, exec).await.0
    }

    /// [`Mother::fork`], also returning how long the request waited for
    /// the mother (one fork at a time; starting the mother counts too) and
    /// how the mother spent the fork.
    pub async fn fork_timed(
        &self,
        plan: ForkPlan,
        stdio: ChildStdio,
        exec: Option<&[String]>,
    ) -> (Result<u32, ForkError>, ForkTiming) {
        let asked = Instant::now();
        let mut state = self.state.lock().await;
        let queued = asked.elapsed();
        let mother = state.running.as_ref().map(|r| r.pid);
        let before = mother.and_then(schedstat);
        let result = self.fork_locked(&mut state, plan, stdio, exec).await;
        let after = mother.and_then(schedstat);
        let mother = before
            .zip(after)
            .map(|((c0, w0), (c1, w1))| (c1.saturating_sub(c0), w1.saturating_sub(w0)));
        (result, ForkTiming { queued, mother })
    }

    /// Starts the mother now, unless it runs already or a failed start
    /// is still waiting out its backoff.
    pub async fn start_now(&self) -> Result<(), String> {
        let mut state = self.state.lock().await;
        self.ensure_running(&mut state).await.map_err(|e| match e {
            ForkError::Down(m) | ForkError::Refused(m) => m,
        })
    }

    async fn ensure_running(&self, state: &mut State) -> Result<(), ForkError> {
        if state.running.is_some() {
            return Ok(());
        }
        if state.retry_at.is_some_and(|t| Instant::now() < t) {
            return Err(ForkError::Down("waiting before the next start".into()));
        }
        match self.start().await {
            Ok(r) => {
                tracing::info!(
                    "endpoint {}: fork spawner mother started (pid {})",
                    self.endpoint,
                    r.pid
                );
                self.pid.store(r.pid, std::sync::atomic::Ordering::Relaxed);
                state.running = Some(r);
                state.failures = 0;
                state.retry_at = None;
            }
            Err(e) => {
                state.failures += 1;
                let backoff = Duration::from_secs(1 << state.failures.min(6)).min(MAX_BACKOFF);
                state.retry_at = Some(Instant::now() + backoff);
                tracing::warn!(
                    "endpoint {}: cannot start the fork spawner's mother: {e}; using the exec spawner, next try in {backoff:?}",
                    self.endpoint
                );
                return Err(ForkError::Down(e));
            }
        }
        Ok(())
    }

    async fn fork_locked(
        &self,
        state: &mut State,
        plan: ForkPlan,
        stdio: ChildStdio,
        exec: Option<&[String]>,
    ) -> Result<u32, ForkError> {
        self.ensure_running(state).await?;
        let running = state.running.as_ref().expect("started above");
        let text = request_text(&plan, plan.fds.len(), stdio.stderr.is_some(), exec)?;
        let mut fds: Vec<RawFd> = plan.fds.iter().map(AsRawFd::as_raw_fd).collect();
        fds.push(stdio.stdin.as_raw_fd());
        fds.push(stdio.stdout.as_raw_fd());
        if let Some(e) = &stdio.stderr {
            fds.push(e.as_raw_fd());
        }
        let answer = tokio::time::timeout(REQUEST_TIMEOUT, async {
            send(&running.socket, text.as_bytes(), &fds).await?;
            recv(&running.socket).await
        })
        .await;
        // The mother has its own copies now; the child gets them from it.
        drop(plan);
        drop(stdio);
        let failure = match answer {
            Ok(Ok(reply)) => match parse_reply(&reply) {
                Reply::Forked(pid, note) => {
                    if let Some(note) = note {
                        tracing::warn!("endpoint {}: fork spawner: {note}", self.endpoint);
                    }
                    return Ok(pid);
                }
                Reply::Error(e) => return Err(ForkError::Refused(e)),
                Reply::Other(r) => format!("unexpected answer {r:?}"),
            },
            Ok(Err(e)) => e.to_string(),
            Err(_) => format!("no answer within {REQUEST_TIMEOUT:?}"),
        };
        tracing::warn!(
            "endpoint {}: the fork spawner's mother failed ({failure}); restarting it",
            self.endpoint
        );
        state.running = None;
        self.pid.store(0, std::sync::atomic::Ordering::Relaxed);
        Err(ForkError::Down(failure))
    }

    /// The image command with the mother's environment and directory.
    fn command(&self) -> Result<Command, String> {
        let (program, args) = self
            .argv
            .split_first()
            .ok_or("the image manifest has no command line")?;
        let mut cmd = Command::new(program);
        mp_maxima::process::maxima_env(&mut cmd)
            .args(args)
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .current_dir(&self.dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
        Ok(cmd)
    }

    /// `mother.lisp` compiled by this image, compiling it first if needed.
    ///
    /// The mother loads compiled code, but must not run the compiler
    /// itself: compiling touches so much of the image that the mother's
    /// resident memory more than doubles, and every page it touches is
    /// shared with, and charged to, the workers. Interpreting avoids that
    /// but allocates on every step, in the mother and in each child. So a
    /// throwaway run of the image compiles it, once per image and version of
    /// the file.
    async fn compiled(&self) -> Result<PathBuf, String> {
        use std::hash::{Hash, Hasher};
        let mut h = std::hash::DefaultHasher::new();
        (MOTHER_LISP, &self.argv).hash(&mut h);
        let fasl = self
            .dir
            .join(format!("maximapool-mother-{:016x}.fasl", h.finish()));
        if fasl.exists() {
            return Ok(fasl);
        }
        let source = self.dir.join("maximapool-mother.lisp");
        std::fs::write(&source, MOTHER_LISP).map_err(|e| format!("{}: {e}", source.display()))?;
        let partial = fasl.with_extension("fasl.partial");
        let lisp_path = |p: &Path| {
            p.to_str()
                .map(maxima_string)
                .ok_or("the mother's path is not valid UTF-8")
        };
        let script = format!(
            ":lisp (compile-file {} :output-file {})\nquit();\n",
            lisp_path(&source)?,
            lisp_path(&partial)?
        );
        let mut process = self
            .command()?
            .spawn()
            .map_err(|e| format!("cannot run the image: {e}"))?;
        let mut stdin = process.stdin.take().expect("piped stdin");
        stdin
            .write_all(script.as_bytes())
            .await
            .map_err(|e| format!("writing to the image: {e}"))?;
        drop(stdin);
        let out = tokio::time::timeout(START_TIMEOUT, process.wait_with_output())
            .await
            .map_err(|_| format!("compiling the mother took over {START_TIMEOUT:?}"))?
            .map_err(|e| format!("compiling the mother: {e}"))?;
        if !partial.exists() {
            let text = String::from_utf8_lossy(&out.stdout);
            let mut tail: Vec<&str> = text.lines().rev().take(15).collect();
            tail.reverse();
            return Err(format!("compiling the mother failed: {}", tail.join(" | ")));
        }
        std::fs::rename(&partial, &fasl).map_err(|e| format!("{}: {e}", fasl.display()))?;
        Ok(fasl)
    }

    async fn start(&self) -> Result<Running, String> {
        std::fs::create_dir_all(&self.dir).map_err(|e| format!("{}: {e}", self.dir.display()))?;
        let fasl = self.compiled().await?;
        let fasl = fasl
            .to_str()
            .ok_or("the mother's path is not valid UTF-8")?;

        let (ours, theirs) = seqpacket_pair().map_err(|e| format!("socketpair: {e}"))?;
        let mut cmd = self.command()?;
        let theirs_fd = theirs.as_raw_fd();
        // SAFETY: dup2 and fcntl only, between fork and exec.
        unsafe {
            cmd.pre_exec(move || {
                if theirs_fd == 3 {
                    let flags = libc::fcntl(3, libc::F_GETFD);
                    if flags < 0 || libc::fcntl(3, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                } else if libc::dup2(theirs_fd, 3) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut process = cmd
            .spawn()
            .map_err(|e| format!("cannot run the image: {e}"))?;
        drop(theirs);
        let pid = process.id().unwrap_or(0);

        for (stream, name) in [
            (
                process
                    .stdout
                    .take()
                    .map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Send + Unpin>),
                "stdout",
            ),
            (
                process
                    .stderr
                    .take()
                    .map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Send + Unpin>),
                "stderr",
            ),
        ] {
            let Some(stream) = stream else { continue };
            let endpoint = self.endpoint.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stream).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    tracing::debug!("endpoint {endpoint}: mother {name}: {line}");
                }
            });
        }

        let mut stdin = process.stdin.take().expect("piped stdin");
        let load = format!(
            ":lisp (load {})\n:lisp (maximapool-mother:run 3 :close-range {} :mount-setattr {} :clone3 {} :capabilities {} :unshare {})\n",
            maxima_string(fasl),
            libc::SYS_close_range,
            libc::SYS_mount_setattr,
            libc::SYS_clone3,
            MOTHER_CAPABILITIES,
            self.namespaces,
        );
        stdin
            .write_all(load.as_bytes())
            .await
            .map_err(|e| format!("writing to the mother: {e}"))?;
        drop(stdin);

        // SAFETY: the AsyncFd owns the descriptor, so it stays open and the
        // same for the AsyncFd's lifetime.
        let socket = unsafe { AsyncFd::register(ours) }.map_err(|e| e.to_string())?;
        let ready = tokio::time::timeout(START_TIMEOUT, recv(&socket))
            .await
            .map_err(|_| format!("not ready within {START_TIMEOUT:?}"))?
            .map_err(|e| format!("it exited while loading ({e}); see the debug log"))?;
        match parse_reply(&ready) {
            Reply::Other(r) if r.to_ascii_uppercase().starts_with("(:READY") => {
                // (:READY PID "how workers reach their cgroups")
                if let Some(at) = r.find('"') {
                    tracing::info!(
                        "endpoint {}: fork spawner: {}",
                        self.endpoint,
                        unquote(r[at..].trim_end_matches(')').trim())
                    );
                }
            }
            Reply::Error(e) => return Err(e),
            other => return Err(format!("unexpected first message {other:?}")),
        }
        Ok(Running {
            _process: process,
            socket,
            pid,
        })
    }
}

/// A pidfd for `pid`, opened right after the fork: from then on it refers
/// to that process even if the pid is reused. `None` if it is gone already.
/// A process's time on a CPU and waiting for one, from
/// `/proc/<pid>/schedstat`.
pub(crate) fn schedstat(pid: u32) -> Option<(Duration, Duration)> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/schedstat")).ok()?;
    let mut f = s.split_whitespace().map(|v| v.parse::<u64>().ok());
    Some((
        Duration::from_nanos(f.next()??),
        Duration::from_nanos(f.next()??),
    ))
}

pub(crate) fn pidfd_open(pid: u32) -> Option<OwnedFd> {
    // SAFETY: pidfd_open returns a new descriptor or -1.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
    // SAFETY: a fresh descriptor that we own.
    (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
}

/// The request for one child, as the mother reads it.
fn request_text(
    plan: &ForkPlan,
    first_stdio: usize,
    stderr: bool,
    exec: Option<&[String]>,
) -> Result<String, ForkError> {
    let lisp_str = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
    let cwd = plan
        .cwd
        .to_str()
        .ok_or_else(|| ForkError::Refused("the worker directory is not valid UTF-8".into()))?;
    let env: String = plan
        .env
        .iter()
        .map(|(k, v)| format!("({} . {})", lisp_str(k), lisp_str(v)))
        .collect::<Vec<_>>()
        .join(" ");
    let mut text = format!(
        "(:spawn :ops {} :env ({env}) :cwd {} :stdin {} :stdout {}",
        plan.ops,
        lisp_str(cwd),
        first_stdio,
        first_stdio + 1
    );
    if stderr {
        text.push_str(&format!(" :stderr {}", first_stdio + 2));
    }
    if let Some(i) = plan.cgroup_dir {
        text.push_str(&format!(" :cgroup {i}"));
    }
    if let Some(argv) = exec {
        let argv: Vec<String> = argv.iter().map(|a| lisp_str(a)).collect();
        text.push_str(&format!(" :exec ({})", argv.join(" ")));
    }
    text.push(')');
    Ok(text)
}

#[derive(Debug, PartialEq, Eq)]
enum Reply {
    /// The pid, and a note the mother adds when it changes how it forks.
    Forked(u32, Option<String>),
    Error(String),
    Other(String),
}

fn parse_reply(text: &str) -> Reply {
    let t = text.trim();
    let upper = t.to_ascii_uppercase();
    if upper.starts_with("(:FORKED ") {
        let rest = t["(:FORKED ".len()..].trim_end_matches(')').trim();
        let (pid, note) = match rest.split_once(char::is_whitespace) {
            Some((pid, note)) => (pid, Some(unquote(note.trim()))),
            None => (rest, None),
        };
        if let Ok(pid) = pid.parse() {
            return Reply::Forked(pid, note);
        }
    }
    if upper.starts_with("(:ERROR ") {
        let msg = t["(:ERROR ".len()..].trim_end_matches(')').trim();
        return Reply::Error(unquote(msg));
    }
    Reply::Other(t.to_string())
}

/// A Lisp string's text (or the text itself if it is not quoted).
fn unquote(s: &str) -> String {
    let s = s
        .strip_prefix('"')
        .and_then(|m| m.strip_suffix('"'))
        .unwrap_or(s);
    s.replace("\\\"", "\"").replace("\\\\", "\\")
}

fn seqpacket_pair() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: socketpair fills both descriptors, which we then own.
    unsafe {
        if libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
            0,
            fds.as_mut_ptr(),
        ) < 0
        {
            return Err(std::io::Error::last_os_error());
        }
        let ours = OwnedFd::from_raw_fd(fds[0]);
        let theirs = OwnedFd::from_raw_fd(fds[1]);
        let flags = libc::fcntl(fds[0], libc::F_GETFL);
        if flags < 0 || libc::fcntl(fds[0], libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok((ours, theirs))
    }
}

/// Sends one message with `fds` attached.
async fn send(socket: &AsyncFd<OwnedFd>, data: &[u8], fds: &[RawFd]) -> std::io::Result<()> {
    let fd_bytes = std::mem::size_of_val(fds) as u32;
    // SAFETY: CMSG_SPACE is a pure computation.
    let space = unsafe { libc::CMSG_SPACE(fd_bytes) } as usize;
    let mut control = vec![0u8; space];
    loop {
        let mut guard = socket.writable().await?;
        let result = guard.try_io(|inner| {
            let mut iov = libc::iovec {
                iov_base: data.as_ptr() as *mut libc::c_void,
                iov_len: data.len(),
            };
            // SAFETY: msghdr is plain data; all pointers below point into
            // buffers that live for the call.
            let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = control.as_mut_ptr().cast();
            msg.msg_controllen = space as _;
            unsafe {
                let cmsg = libc::CMSG_FIRSTHDR(&msg);
                (*cmsg).cmsg_level = libc::SOL_SOCKET;
                (*cmsg).cmsg_type = libc::SCM_RIGHTS;
                (*cmsg).cmsg_len = libc::CMSG_LEN(fd_bytes) as _;
                std::ptr::copy_nonoverlapping(
                    fds.as_ptr().cast::<u8>(),
                    libc::CMSG_DATA(cmsg),
                    fd_bytes as usize,
                );
                let n = libc::sendmsg(inner.as_raw_fd(), &msg, libc::MSG_NOSIGNAL);
                if n < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
        match result {
            Ok(r) => return r,
            Err(_would_block) => continue,
        }
    }
}

/// Receives one message as text; an error when the mother has gone.
async fn recv(socket: &AsyncFd<OwnedFd>) -> std::io::Result<String> {
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let mut guard = socket.readable().await?;
        let result = guard.try_io(|inner| {
            // SAFETY: a read into our buffer.
            let n = unsafe { libc::recv(inner.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
            if n < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(n as usize)
            }
        });
        match result {
            Ok(Ok(0)) => return Err(std::io::Error::other("the mother closed its socket")),
            Ok(Ok(n)) => return Ok(String::from_utf8_lossy(&buf[..n]).into_owned()),
            Ok(Err(e)) => return Err(e),
            Err(_would_block) => continue,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_are_parsed() {
        assert_eq!(parse_reply("(:FORKED 1234)"), Reply::Forked(1234, None));
        assert_eq!(parse_reply("(:forked 5)\n"), Reply::Forked(5, None));
        assert_eq!(
            parse_reply("(:FORKED 6 \"clone3: \\\"x\\\"\")"),
            Reply::Forked(6, Some("clone3: \"x\"".into()))
        );
        assert_eq!(
            parse_reply(r#"(:ERROR "no \"such\" thing")"#),
            Reply::Error(r#"no "such" thing"#.into())
        );
        assert_eq!(parse_reply("(:READY 7)"), Reply::Other("(:READY 7)".into()));
    }

    #[test]
    fn the_request_names_the_stdio_after_the_plan_descriptors() {
        let (a, b) = seqpacket_pair().unwrap();
        let plan = ForkPlan {
            ops: "((10 :sethostname \"maxima\"))".into(),
            fds: vec![a, b],
            env: vec![("HOME".into(), "/w \"x\"".into())],
            cwd: "/w".into(),
            cgroup_dir: None,
        };
        let text = request_text(&plan, plan.fds.len(), false, None).unwrap();
        assert_eq!(
            text,
            r#"(:spawn :ops ((10 :sethostname "maxima")) :env (("HOME" . "/w \"x\"")) :cwd "/w" :stdin 2 :stdout 3)"#
        );
        let argv = [
            "/bin/sh".to_string(),
            "-c".to_string(),
            "echo \"hi\"".to_string(),
        ];
        let text = request_text(&plan, plan.fds.len(), true, Some(&argv)).unwrap();
        assert!(
            text.ends_with(r#":stdin 2 :stdout 3 :stderr 4 :exec ("/bin/sh" "-c" "echo \"hi\""))"#),
            "{text}"
        );
    }
}
