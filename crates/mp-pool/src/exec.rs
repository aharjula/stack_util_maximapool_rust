// SPDX-License-Identifier: GPL-3.0-or-later
//! The spawner the server uses: every worker is a confined Maxima process
//! started from the endpoint's saved image.
//!
//! # Starting a worker
//!
//! * **Directory.** Each worker gets a fresh
//!   `<tmp_dir>/<endpoint>-<server pid>-<n>/` with `work/` (the
//!   `maxima_tempdir` STACK writes temporary files to) and `output/` (where
//!   STACK's plot functions put their files). The sandbox hands the directory
//!   to the worker's user id, private to it (mode 0700), for the lifetime of
//!   the worker; it is the only place the worker can write, and no other
//!   worker can look into it.
//! * **Process.** By default the image is executed with its manifest's
//!   command line, a clean environment (`PATH`, `LANG` and the image's own
//!   variables) and the directory as working directory, confined through
//!   [`mp_sandbox::Isolation::confine`]. For an SBCL image whose endpoint
//!   enables the fork spawner, the worker is instead forked from the
//!   endpoint's mother process ([`crate::fork::Mothers`]), and the forked child
//!   applies the same sandbox itself
//!   ([`mp_sandbox::Isolation::confine_fork`]). If the mother is down, the
//!   spawner falls back to executing the image, so the endpoint keeps
//!   serving.
//! * **Readiness.** The worker is sent STACK's per-process setup: the
//!   definitions of the functions that return its `work/` and `output/`
//!   directories, followed by `STACK_SETUP(true)$`, and then a command that
//!   prints a random startup marker. It is ready once the marker appears on
//!   its output. A worker that exits before that, or does not get there
//!   within 60 seconds, is a failed start; if the sandbox setup failed, the
//!   error names the step that failed.
//!
//! # Executing a request
//!
//! The worker is sent `URL_BASE: "<url>"$` if the request carries a plot URL
//! base, then the input, then a command that prints a fresh random completion
//! marker, and its standard input is closed. Both markers are printed with
//! `print(sconcat(a, b))` from two halves, so the marker itself never
//! appears in the echo of the input, only in what Maxima prints. The output is
//! everything printed before the completion marker. The evaluation ends when
//! the marker appears or the process exits; whichever happens, the worker's
//! processes are then killed. On a timeout they are killed at once and the
//! output read so far, plus whatever is still in the pipe, is returned as the
//! partial output. If the worker's cgroup reports an out-of-memory kill, the
//! result is [`ExecStatus::MemoryLimit`]. Plot files are whatever is left in
//! `output/`. Output and files are each capped at 64 MiB.
//!
//! # Destroying a worker
//!
//! Dropping an [`ExecWorker`] kills its process group and everything in its
//! confinement, waits (at most two seconds) until its main process has exited
//! and been reaped, then releases the confinement, which removes the cgroup,
//! gives the directory back and frees the user id, and removes the directory.
//! The reaping comes first on purpose: an unreaped child is a zombie that
//! still carries the worker's user id, and the sandbox would consider that
//! uid busy. After a request this runs on a blocking thread, so the response
//! is not delayed by it.

use crate::fork::{ChildStdio, ForkError, Mothers, pidfd_open, schedstat};
use crate::histogram::{Histogram, Unit};
use crate::spawner::{ExecRequest, ExecResult, ExecStatus, SpawnError, Spawner, Worker};
use mp_maxima::image::Manifest;
use mp_maxima::process::maxima_string;
use mp_sandbox::{Confinement, Isolation, Profile};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::process::{Child, Command};

/// Upper bound on collected output and plot files, against runaway output.
const MAX_OUTPUT_BYTES: usize = 64 << 20;
const MAX_FILES_BYTES: u64 = 64 << 20;

/// The spawner the server uses (see the module documentation): executes
/// the endpoint's image for each worker, or forks it from the image's mother.
pub struct ExecSpawner {
    /// Where worker directories are created; should be a tmpfs.
    pub tmp_dir: PathBuf,
    /// The sandbox every worker is confined by.
    pub isolation: Arc<dyn Isolation>,
    /// How long a worker may take to become ready before it counts as failed.
    pub startup_timeout: Duration,
    counter: AtomicU64,
    phases: StartupPhases,
}

/// Where successful worker startups spent their time, step by step (see
/// [`STARTUP_PHASES`]).
pub struct StartupPhases(Vec<Histogram>);

/// The steps of a worker startup, as timed in [`StartupPhases`]. Only
/// [`BASE_PHASES`] are kept unless the `startup-detail` feature is on:
///
/// - `directory`: creating the worker directory;
/// - `confine`: preparing the sandbox (cgroup, uid, namespaces);
/// - `mother_queue`: waiting for the mother, which forks one at a time;
/// - `fork`: the mother forking the worker and answering;
/// - `fork_mother_on_cpu`, `fork_mother_waiting_for_cpu`: the mother's time
///   during `fork` running, and runnable but waiting for a CPU;
/// - `exec`: starting the image's program (exec spawner);
/// - `ready`: from the setup sent to the worker's answer;
/// - `on_cpu`, `waiting_for_cpu`, `blocked`: the worker's own life until it
///   answered (forked workers only, from `/proc/<pid>/schedstat`): running,
///   runnable but waiting for a CPU, and neither (waiting for its input,
///   for the disk, or in a page fault).
/// - `child_threads`, `child_join_cgroup`, `child_unshare`,
///   `child_pid_namespace`, `child_mounts`, `child_other`: a forked child's
///   own sandbox steps, as it timed them (`child_threads` is stopping the
///   finalizer thread and waiting to be single-threaded; `child_mounts`
///   includes the mount attributes and the directory change);
/// - `child_unshare_mnt`, `_uts`, `_ipc`, `_net`, `_pid`, `_cgroup`,
///   `_other`: `child_unshare` by namespace, created one at a time;
/// - `child_to_ready`: from the child's last step to its ready answer:
///   Maxima reading and running the setup.
pub const STARTUP_PHASES: &[&str] = if cfg!(feature = "startup-detail") {
    &ALL_PHASES
} else {
    &BASE_PHASES
};

/// The phases kept in every build: where a startup's time goes, coarsely.
pub const BASE_PHASES: [&str; 6] = [
    "directory",
    "confine",
    "mother_queue",
    "fork",
    "exec",
    "ready",
];

const ALL_PHASES: [&str; 25] = [
    "directory",
    "confine",
    "mother_queue",
    "fork",
    "exec",
    "ready",
    "fork_mother_on_cpu",
    "fork_mother_waiting_for_cpu",
    "on_cpu",
    "waiting_for_cpu",
    "blocked",
    "child_threads",
    "child_join_cgroup",
    "child_unshare",
    "child_pid_namespace",
    "child_mounts",
    "child_other",
    "child_to_ready",
    "child_unshare_mnt",
    "child_unshare_uts",
    "child_unshare_ipc",
    "child_unshare_net",
    "child_unshare_pid",
    "child_unshare_cgroup",
    "child_unshare_other",
];

impl StartupPhases {
    fn new() -> Self {
        StartupPhases(
            STARTUP_PHASES
                .iter()
                .map(|_| Histogram::new(Unit::StartupSeconds))
                .collect(),
        )
    }

    /// Records `d` for `phase`, if this build keeps that phase.
    fn observe(&self, phase: &str, d: Duration) {
        debug_assert!(ALL_PHASES.contains(&phase), "unknown phase {phase}");
        if let Some(i) = STARTUP_PHASES.iter().position(|p| *p == phase) {
            self.0[i].observe(d);
        }
    }

    /// Each phase with its histogram, in [`STARTUP_PHASES`] order.
    pub fn iter(&self) -> impl Iterator<Item = (&'static str, &Histogram)> {
        STARTUP_PHASES.iter().copied().zip(self.0.iter())
    }
}

impl ExecSpawner {
    /// A spawner creating worker directories below `tmp_dir`.
    pub fn new(tmp_dir: PathBuf, isolation: Arc<dyn Isolation>, startup_timeout: Duration) -> Self {
        ExecSpawner {
            tmp_dir,
            isolation,
            startup_timeout,
            counter: AtomicU64::new(0),
            phases: StartupPhases::new(),
        }
    }

    /// Where startups spent their time.
    pub fn startup_phases(&self) -> &StartupPhases {
        &self.phases
    }

    /// The image workers of `endpoint` start from. With `fork`, and if the
    /// image runs on SBCL, workers are forked from a mother process (see
    /// [`crate::fork`]); otherwise each is a fresh execution of the image.
    pub fn image(&self, endpoint: &str, manifest: Manifest, fork: bool) -> WorkerImage {
        let fork = fork
            && {
                let sbcl = manifest.lisp == mp_config::Lisp::Sbcl;
                if !sbcl {
                    tracing::info!(
                        "endpoint {endpoint}: the fork spawner needs SBCL, this image runs on {}; using the exec spawner",
                        manifest.lisp
                    );
                }
                sbcl
            };
        let mother = fork.then(|| {
            Arc::new(Mothers::new(
                endpoint,
                &manifest,
                &self.tmp_dir.join(format!("{endpoint}-mother")),
                self.isolation.clone(),
            ))
        });
        WorkerImage { manifest, mother }
    }

    /// A fresh `<tmp_dir>/<endpoint>-<pid>-<n>/{work,output}`, removed
    /// again unless the guard is disarmed.
    fn worker_dir(&self, endpoint: &str) -> Result<DirGuard, SpawnError> {
        let n = self.counter.fetch_add(1, Ordering::Relaxed);
        let dir = self
            .tmp_dir
            .join(format!("{endpoint}-{}-{n}", std::process::id()));
        let guard = DirGuard(Some(dir.clone()));
        for d in [dir.join("work"), dir.join("output")] {
            std::fs::create_dir_all(&d)
                .map_err(|e| SpawnError(format!("cannot create {}: {e}", d.display())))?;
        }
        Ok(guard)
    }

    async fn spawn_exec(&self, endpoint: &str, image: &Manifest) -> Result<ExecWorker, SpawnError> {
        let mut t = std::time::Instant::now();
        let mut lap = |phases: &mut Vec<(&'static str, Duration)>, name| {
            let now = std::time::Instant::now();
            phases.push((name, now - t));
            t = now;
        };
        let mut phases = Vec::new();
        let cleanup_dir = self.worker_dir(endpoint)?;
        lap(&mut phases, "directory");
        let dir = cleanup_dir.path().to_path_buf();
        let err = |what: &str, e: &dyn std::fmt::Display| SpawnError(format!("{what}: {e}"));

        let (program, args) = image
            .run_argv
            .split_first()
            .ok_or_else(|| SpawnError("the image manifest has no command line".into()))?;
        let mut cmd = Command::new(program);
        mp_maxima::process::maxima_env(&mut cmd)
            .args(args)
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
        lap(&mut phases, "confine");
        let mut child = cmd.spawn().map_err(|e| {
            err(
                &format!("cannot start {program}"),
                &confinement.spawn_error(e),
            )
        })?;
        lap(&mut phases, "exec");
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let worker = ExecWorker {
            process: Process::Exec(child),
            stdin: Some(Box::new(stdin)),
            stdout: Box::new(stdout),
            pending: Vec::new(),
            dir: cleanup_dir.disarm(),
            confinement: Some(confinement),
        };
        let worker = self.make_ready(worker).await?;
        lap(&mut phases, "ready");
        for (p, d) in phases {
            self.phases.observe(p, d);
        }
        Ok(worker)
    }

    async fn spawn_forked(
        &self,
        endpoint: &str,
        mother: &Arc<Mothers>,
    ) -> Result<ExecWorker, ForkFailure> {
        let started = std::time::Instant::now();
        let cleanup_dir = self.worker_dir(endpoint)?;
        let made_dir = std::time::Instant::now();
        let dir = cleanup_dir.path().to_path_buf();
        let (confinement, plan) = self
            .isolation
            .confine_fork(&Profile::Worker, std::slice::from_ref(&dir), &dir)
            .map_err(|e| SpawnError(format!("cannot confine the worker: {e}")))?;
        let io_err = |what: &str, e: std::io::Error| SpawnError(format!("{what}: {e}"));
        let (stdin_r, stdin_w) = pipe().map_err(|e| io_err("pipe", e))?;
        let (stdout_r, stdout_w) = pipe().map_err(|e| io_err("pipe", e))?;
        let confined = std::time::Instant::now();
        let (forked, timing) = mother
            .fork_timed(
                plan,
                ChildStdio {
                    stdin: stdin_r,
                    stdout: stdout_w,
                    stderr: None,
                },
                None,
            )
            .await;
        let answered = std::time::Instant::now();
        let pid = forked.map_err(|e| match e {
            ForkError::Down(_) => ForkFailure::Down,
            refused @ ForkError::Refused(_) => ForkFailure::Failed(SpawnError(refused.to_string())),
        })?;
        // Opened right away: from now on signals reach this process, even
        // after its pid is reused.
        let pidfd = pidfd_open(pid);
        let stdin = tokio::net::unix::pipe::Sender::from_owned_fd(stdin_w)
            .map_err(|e| io_err("stdin pipe", e))?;
        let stdout = tokio::net::unix::pipe::Receiver::from_owned_fd(stdout_r)
            .map_err(|e| io_err("stdout pipe", e))?;
        let worker = ExecWorker {
            process: Process::Forked { pid, pidfd },
            stdin: Some(Box::new(stdin)),
            stdout: Box::new(stdout),
            pending: Vec::new(),
            dir: cleanup_dir.disarm(),
            confinement: Some(confinement),
        };
        let worker = self.make_ready(worker).await?;
        let ready = std::time::Instant::now();
        let p = &self.phases;
        p.observe("directory", made_dir - started);
        p.observe("confine", confined - made_dir);
        p.observe("mother_queue", timing.queued);
        let fork = (answered - confined).saturating_sub(timing.queued);
        p.observe("fork", fork);
        if let Some((cpu, wait)) = timing.mother {
            p.observe("fork_mother_on_cpu", cpu);
            p.observe("fork_mother_waiting_for_cpu", wait);
        }
        p.observe("ready", ready - answered);
        let detail = cfg!(feature = "startup-detail");
        if let Some((cpu, wait)) = detail.then(|| schedstat(pid)).flatten() {
            // Its life began a little before the mother answered.
            let life = ready - answered;
            p.observe("on_cpu", cpu);
            p.observe("waiting_for_cpu", wait);
            p.observe("blocked", life.saturating_sub(cpu + wait));
        }
        Ok(worker)
    }

    /// Records the step times a forked child reported (see
    /// [`child_steps`]).
    fn record_child_steps(&self, steps: &[(String, u64)]) {
        let mut sums = std::collections::BTreeMap::<&'static str, u64>::new();
        let mut end = None;
        for (name, ns) in steps {
            let phase = match name.as_str() {
                "start" => continue,
                "end" => {
                    end = Some(*ns);
                    continue;
                }
                "threads" => "child_threads",
                "join-cgroup" => "child_join_cgroup",
                "unshare" => "child_unshare",
                "unshare-mnt" => "child_unshare_mnt",
                "unshare-uts" => "child_unshare_uts",
                "unshare-ipc" => "child_unshare_ipc",
                "unshare-net" => "child_unshare_net",
                "unshare-pid" => "child_unshare_pid",
                "unshare-cgroup" => "child_unshare_cgroup",
                "unshare-other" => "child_unshare_other",
                "fork-pid-namespace" => "child_pid_namespace",
                "mount" | "setattr" | "chdir" => "child_mounts",
                _ => "child_other",
            };
            *sums.entry(phase).or_default() += ns;
        }
        for (phase, ns) in sums {
            self.phases.observe(phase, Duration::from_nanos(ns));
        }
        if let (Some(end), Some(now)) = (end, monotonic_ns()) {
            self.phases.observe(
                "child_to_ready",
                Duration::from_nanos(now.saturating_sub(end)),
            );
        }
    }

    /// Sends the per-process setup and waits for the startup nonce.
    async fn make_ready(&self, mut worker: ExecWorker) -> Result<ExecWorker, SpawnError> {
        let work = worker.dir.join("work");
        let output = worker.dir.join("output");
        let nonce = crate::nonce();
        let setup = format!(
            "{}{}",
            Manifest::process_setup(&work, &output),
            print_nonce(&nonce)
        );
        let mut out = Vec::new();
        let stdin = worker.stdin.as_mut().expect("unused worker");
        let stdout = &mut worker.stdout;
        let ready = async {
            stdin.write_all(setup.as_bytes()).await?;
            stdin.flush().await?;
            read_until(stdout, &mut out, nonce.as_bytes(), MAX_OUTPUT_BYTES).await
        };
        let confinement = worker.confinement.as_ref().expect("confined");
        match tokio::time::timeout(self.startup_timeout, ready).await {
            Ok(Ok(Found::Marker(after))) => {
                if let Some(steps) = child_steps(&out).filter(|_| cfg!(feature = "startup-detail"))
                {
                    self.record_child_steps(&steps);
                }
                worker.pending = after;
                Ok(worker)
            }
            Ok(Ok(Found::Eof)) => Err(SpawnError(match confinement.failed_step() {
                Some(step) => format!("sandbox step failed: {step}"),
                None => format!("the worker exited during startup: {}", tail(&out)),
            })),
            Ok(Err(e)) => Err(SpawnError(match confinement.failed_step() {
                Some(step) => format!("sandbox step failed: {step}"),
                None => format!("worker startup failed: {e}"),
            })),
            Err(_) => {
                confinement.kill();
                Err(SpawnError(format!(
                    "the worker was not ready within {:?}",
                    self.startup_timeout
                )))
            }
        }
    }
}

/// The `maximapool-steps start=NS end=NS name=NS ...` line a forked child
/// prints before its ready answer: CLOCK_MONOTONIC at its start and end,
/// and the nanoseconds it spent per kind of step.
fn child_steps(out: &[u8]) -> Option<Vec<(String, u64)>> {
    const TAG: &[u8] = b"maximapool-steps ";
    let at = out.windows(TAG.len()).position(|w| w == TAG)?;
    let line = &out[at + TAG.len()..];
    let line = &line[..line.iter().position(|&b| b == b'\n')?];
    std::str::from_utf8(line)
        .ok()?
        .split_whitespace()
        .map(|kv| {
            let (k, v) = kv.split_once('=')?;
            Some((k.to_string(), v.parse().ok()?))
        })
        .collect()
}

/// CLOCK_MONOTONIC in nanoseconds, the clock a forked child reports in.
fn monotonic_ns() -> Option<u64> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes into the timespec it is given.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } != 0 {
        return None;
    }
    Some(u64::try_from(ts.tv_sec).ok()? * 1_000_000_000 + u64::try_from(ts.tv_nsec).ok()?)
}

/// What workers of one endpoint start from.
pub struct WorkerImage {
    /// The built image: how to run it, and its versions.
    pub manifest: Manifest,
    /// Set when the fork spawner is used; dropped (and so stopped) with the
    /// image.
    mother: Option<Arc<Mothers>>,
}

impl WorkerImage {
    /// "fork" or "exec".
    pub fn spawner(&self) -> &'static str {
        if self.mother.is_some() {
            "fork"
        } else {
            "exec"
        }
    }
}

enum ForkFailure {
    /// The mother is not available: use the exec spawner.
    Down,
    Failed(SpawnError),
}

impl From<SpawnError> for ForkFailure {
    fn from(e: SpawnError) -> Self {
        ForkFailure::Failed(e)
    }
}

enum Process {
    /// Our own child.
    Exec(Child),
    /// A child of the mother; the pidfd is absent if it was gone already.
    Forked { pid: u32, pidfd: Option<OwnedFd> },
}

/// A ready Maxima process, exec'd or forked, with its directory and its
/// confinement. Dropping it destroys it (see the module documentation).
pub struct ExecWorker {
    process: Process,
    stdin: Option<Box<dyn AsyncWrite + Send + Unpin>>,
    stdout: Box<dyn AsyncRead + Send + Unpin>,
    /// Bytes read past the startup nonce, which belong to the request.
    pending: Vec<u8>,
    dir: PathBuf,
    confinement: Option<Box<dyn Confinement>>,
}

impl ExecWorker {
    /// The process's pid (for a forked worker in a pid namespace, the
    /// process waiting for it).
    pub fn pid(&self) -> Option<u32> {
        match &self.process {
            Process::Exec(c) => c.id(),
            Process::Forked { pid, .. } => Some(*pid),
        }
    }
}

impl Spawner for ExecSpawner {
    type Image = WorkerImage;
    type Worker = ExecWorker;

    async fn spawn(&self, endpoint: &str, image: &WorkerImage) -> Result<ExecWorker, SpawnError> {
        if let Some(mother) = &image.mother {
            match self.spawn_forked(endpoint, mother).await {
                Ok(w) => return Ok(w),
                Err(ForkFailure::Failed(e)) => return Err(e),
                // The mother has said why; fall back to exec.
                Err(ForkFailure::Down) => {}
            }
        }
        self.spawn_exec(endpoint, &image.manifest).await
    }

    fn image_memory(&self, image: &WorkerImage) -> u64 {
        image.mother.as_ref().map_or(0, |m| m.memory_bytes())
    }

    fn image_cpu(&self, image: &WorkerImage) -> Option<(Duration, Duration)> {
        image.mother.as_ref()?.cpu()
    }

    fn tend(&self, image: &WorkerImage, parallel_limit: u32) {
        if let Some(m) = &image.mother {
            m.tend(parallel_limit);
        }
    }

    fn image_mothers(&self, image: &WorkerImage) -> Option<(u32, f64)> {
        let m = image.mother.as_ref()?;
        Some((m.count(), m.busy_share()))
    }

    fn startup_phases(&self) -> Vec<(&'static str, &Histogram)> {
        self.phases.iter().collect()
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
        // Written while the output is read: an input larger than the pipe
        // buffer, with output that starts before all of it is read, would
        // otherwise leave Maxima waiting on a full stdout and the server on
        // a full stdin until the timeout.
        let write = async move {
            // Maxima may stop reading (quit()), so a failed write is not an
            // error by itself; the output decides.
            let _ = stdin.write_all(script.as_bytes()).await;
            let _ = stdin.shutdown().await;
            drop(stdin);
        };
        let read = read_until(stdout, &mut output, nonce.as_bytes(), MAX_OUTPUT_BYTES);
        let run = async { tokio::join!(write, read).1 };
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
            None => self.pid().and_then(crate::memory::pss),
        }
    }
}

impl Drop for ExecWorker {
    fn drop(&mut self) {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        match &mut self.process {
            Process::Exec(child) => {
                let _ = child.start_kill();
                if let Some(pgid) = child.id().and_then(|p| i32::try_from(p).ok()) {
                    // SAFETY: killpg has no memory-safety preconditions.
                    unsafe {
                        libc::killpg(pgid, libc::SIGKILL);
                    }
                }
                if let Some(c) = &self.confinement {
                    c.kill();
                }
                // Reap our child before the confinement is released: until
                // then it is a zombie that still carries the worker uid, and
                // the sandbox would see the uid as busy.
                while matches!(child.try_wait(), Ok(None)) && std::time::Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
            Process::Forked { pid, pidfd } => {
                if let Some(fd) = pidfd {
                    // While it runs, its pid (and so its process group, of
                    // which it is the leader) cannot have been reused.
                    if !exited(fd) {
                        if let Ok(pgid) = i32::try_from(*pid) {
                            // SAFETY: killpg has no memory-safety preconditions.
                            unsafe {
                                libc::killpg(pgid, libc::SIGKILL);
                            }
                        }
                    }
                    pidfd_kill(fd);
                }
                if let Some(c) = &self.confinement {
                    c.kill();
                }
                // The mother reaps it; wait until it has exited.
                if let Some(fd) = pidfd {
                    while !exited(fd) && std::time::Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                }
            }
        }
        // Dropping the confinement kills the rest and hands the directory
        // back; then it can be removed.
        drop(self.confinement.take());
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: pipe2 fills both descriptors, which we then own.
    unsafe {
        if libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])))
    }
}

fn pidfd_kill(fd: &OwnedFd) {
    // SAFETY: a signal through a descriptor we own.
    unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            libc::SIGKILL,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        );
    }
}

/// Whether the process has exited (a pidfd becomes readable then).
fn exited(fd: &OwnedFd) -> bool {
    let mut p = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: poll on one pollfd that we own.
    unsafe { libc::poll(&mut p, 1, 0) > 0 }
}

/// Removes a directory unless disarmed.
struct DirGuard(Option<PathBuf>);

impl DirGuard {
    fn path(&self) -> &Path {
        self.0.as_deref().expect("armed")
    }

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
