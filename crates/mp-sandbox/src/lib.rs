// SPDX-License-Identifier: GPL-3.0-or-later
//! Isolation of the Maxima processes MaximaPool starts.
//!
//! Maxima evaluates whatever it is given, and STACK gives it expressions
//! derived from student answers. Maxima can read and write files, run
//! programs (`system()`) and load Lisp code, so the code a worker runs must be
//! treated as untrusted. Every Maxima process the server starts (probes of
//! the Maxima binaries, image builds, smoke tests and pool workers) runs in a
//! sandbox built from independent layers, each of which can be turned off in
//! `[isolation]`.
//!
//! # Layers
//!
//! They are applied in the child between `fork` and `exec`, in this order:
//!
//! 1. **cgroup.** The process joins its own cgroup below the server's
//!    delegated cgroup, with `memory.max`, `memory.swap.max = 0`,
//!    `memory.oom.group` and `pids.max`. That gives a hard memory limit,
//!    reliable detection of an out-of-memory kill, and a way to kill every
//!    process of the worker at once (`cgroup.kill`). See [`cgroup`].
//! 2. **Namespaces** (`unshare`): a mount namespace, an IPC namespace, a UTS
//!    namespace with hostname `maxima`, an empty network namespace (only a
//!    loopback interface, which is down, so no network at all) and a pid
//!    namespace. For the pid namespace the child forks once more: the
//!    intermediate process drops to the worker's user id, closes every
//!    descriptor and passes on the exit status of its child, which is pid 1
//!    of the new namespace, so any process the worker leaves behind dies with
//!    it.
//! 3. **Mounts.** `/` becomes recursively private and then read-only and
//!    `nosuid` (`mount_setattr`, Linux 5.12 or newer). The worker's own
//!    directories are bind mounts that stay writable. With a pid namespace a
//!    fresh `/proc` is mounted, so the worker sees only its own processes.
//! 4. **User and group ids.** The process runs as a worker uid of its own
//!    (with the same gid and no supplementary groups), taken from a reserved
//!    range ([`uids`]). Its directories are handed to that uid and made
//!    private to it (mode 0700) for the lifetime of the lease, and get their
//!    owner and mode back afterwards. The process enters its working
//!    directory only after it has become the worker uid. Cleanup kills every process
//!    of the uid, so the range must belong to nothing else.
//! 5. **Resource limits**: open files, file size, CPU time, no core dumps, and
//!    the number of processes, which with separate uids counts only that
//!    worker's. There is no address-space limit, because SBCL reserves a
//!    large heap up front; memory is limited by the cgroup.
//! 6. **`no_new_privs`, then seccomp** ([`seccomp`]): a deny-list of system
//!    calls that a Maxima process has no use for and that would widen the
//!    attack surface: debugging other processes, mounting, creating
//!    namespaces, loading kernel modules or BPF programs, keyrings,
//!    `io_uring` and others.
//!
//! A layer that is enabled but cannot be applied (missing privileges or
//! kernel support) makes [`Sandbox::new`] fail with an error that names the
//! setting to turn off, so the server never runs with less isolation than
//! configured without saying so. The exception is cgroups: without a
//! delegated cgroup the sandbox works without hard memory limits and logs a
//! warning.
//!
//! # Using it
//!
//! [`Sandbox`] implements [`Isolation`]. [`Isolation::confine`] prepares a
//! `tokio::process::Command` (the layers run in its `pre_exec` hook) and
//! returns a [`Confinement`]: a lease on a worker uid, a cgroup and the
//! writable directories. Dropping the lease kills whatever is left of the
//! process tree, removes the cgroup, gives the directories back to the
//! server's uid and releases the worker uid. [`Isolation::confine_fork`]
//! prepares the same sandbox for a process that the SBCL fork spawner's
//! mother forks: instead of a `pre_exec` hook it returns the plan as text
//! that the mother's child executes ([`ForkPlan`]). Both paths are generated
//! from one ordered list of operations, so they cannot drift apart.
//!
//! When a step fails, the child writes the step's code (and, from the fork
//! path, the errno) to a report pipe before it exits, and
//! [`Confinement::spawn_error`] or [`Confinement::failed_step`] turn that into
//! a message such as "sandbox step failed: setting the hostname
//! (sethostname): Operation not permitted".
//!
//! # Privileges
//!
//! The server needs `CAP_SETUID`, `CAP_SETGID`, `CAP_CHOWN`, `CAP_KILL`,
//! `CAP_DAC_OVERRIDE` and `CAP_FOWNER` for separate uids, and `CAP_SYS_ADMIN`
//! for namespaces and mounts; in practice it starts as root.
//! [`Sandbox::drop_capabilities`] then keeps only those the active layers
//! need. Worker uids must be able to reach the state directory, the worker
//! directories and the endpoint directories, which [`untraversable_ancestors`]
//! checks.
//!
//! [`conformance`] proves each active layer from inside a sandbox;
//! `maximapool sandbox-check` runs it.

pub mod caps;
pub mod cgroup;
mod child;
pub mod conformance;
pub mod seccomp;
pub mod uids;

use cgroup::{CgroupLimits, CgroupManager, WorkerCgroup};
use child::{ChildPlan, MountPlan, Ops, ReportPipe};
use mp_config::GlobalConfig;
use mp_config::global::IsolationConfig;
use serde::Serialize;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::process::Command;
use uids::UidPool;

/// What a confined process is for; decides its resource limits.
#[derive(Debug, Clone)]
pub enum Profile {
    /// `maxima --list-avail` and version probes.
    Probe,
    /// Building an image (large files, more memory and time).
    Build,
    /// A pool worker or smoke test.
    Worker,
    Custom(Limits),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Limits {
    pub memory_max: Option<u64>,
    pub pids_max: Option<u32>,
    pub nofile: u64,
    pub fsize: u64,
    pub cpu_seconds: u64,
}

/// Applies isolation to commands. Implemented by [`Sandbox`] and
/// [`NoIsolation`].
pub trait Isolation: Send + Sync {
    /// Prepares `cmd` so that, when spawned, it runs confined. `writable`
    /// are the only directories it may write to; they are lent to the
    /// worker uid and taken back when the confinement is dropped. The first
    /// one becomes `HOME` and `TMPDIR`.
    fn confine(
        &self,
        cmd: &mut Command,
        profile: &Profile,
        writable: &[PathBuf],
    ) -> std::io::Result<Box<dyn Confinement>>;

    /// Namespaces (`CLONE_NEW*` flags) a fork spawner's mother must create
    /// for itself before its first fork, so that its children share them:
    /// [`Isolation::confine_fork`] leaves them out of each child's plan.
    ///
    /// The network namespace is one of them. Creating one takes the
    /// kernel's global pernet lock, which network namespace cleanup also
    /// holds: at hundreds of startups a second it took 5 ms on average and
    /// 16 ms at p90, nearly all of the child's namespace setup. An empty
    /// network namespace shared by one mother's workers isolates them from
    /// the host as well as one each. What workers in one network namespace
    /// could share is the abstract Unix socket namespace, so the seccomp
    /// filter denies `socket()` (measured: Maxima on SBCL, GCL and CLISP,
    /// and gnuplot, do not need it). A mother that cannot create the
    /// namespace does not start, and the endpoint uses the exec spawner.
    fn fork_mother_namespaces(&self) -> libc::c_int {
        0
    }

    /// The same confinement for a process that a fork spawner's mother
    /// starts: instead of preparing a command, it returns the plan for the
    /// mother's child to run, which must start in `cwd`. The namespaces of
    /// [`Isolation::fork_mother_namespaces`] are the mother's, not created
    /// again.
    fn confine_fork(
        &self,
        profile: &Profile,
        writable: &[PathBuf],
        cwd: &Path,
    ) -> std::io::Result<(Box<dyn Confinement>, ForkPlan)>;
}

/// What a fork spawner's mother is given for one child.
#[derive(Debug)]
pub struct ForkPlan {
    /// The operations as an s-expression; descriptors are named by their
    /// index in `fds`.
    pub ops: String,
    /// Descriptors to pass along with the plan. The first is the report
    /// pipe: on failure the child writes the failed step's code to it.
    pub fds: Vec<std::os::fd::OwnedFd>,
    /// Environment to set in the child.
    pub env: Vec<(String, String)>,
    /// Working directory to start in.
    pub cwd: PathBuf,
    /// Index in `fds` of the worker cgroup's directory, if there is one.
    /// The fork spawner's mother clones the child straight into it
    /// (`clone3` with `CLONE_INTO_CGROUP`) where it can; the child then
    /// skips joining the cgroup. Moving a running process into a cgroup
    /// waits for an RCU grace period, which takes tens of milliseconds on a
    /// busy machine and also holds back every fork meanwhile.
    pub cgroup_dir: Option<usize>,
}

/// A confined process tree. Dropping it kills whatever is left, removes its
/// cgroup, returns ownership of the writable directories and releases the uid.
pub trait Confinement: Send + Sync {
    /// Kills every process of the confinement now.
    fn kill(&self);
    /// Whether the memory limit was hit.
    fn oom_killed(&self) -> bool;
    fn uid(&self) -> Option<u32>;
    fn cgroup(&self) -> Option<&Path>;
    /// Explains a failed `spawn` of the confined command: if a sandbox step
    /// failed, the error names it ("setting the hostname (sethostname):
    /// Operation not permitted"). Call it with the error `spawn` returned.
    fn spawn_error(&self, e: std::io::Error) -> std::io::Error {
        e
    }
    /// The sandbox step a fork spawner's child reported as failed, as
    /// "what it does: why", if it reported one.
    fn failed_step(&self) -> Option<String> {
        None
    }
}

/// The failure a child wrote to its report pipe, as "what: why".
fn report_failure(read: &std::os::fd::OwnedFd) -> Option<String> {
    let (step, errno) = child::read_failure(read)?;
    Some(match errno {
        Some(e) => format!(
            "{}: {}",
            step.describe(),
            std::io::Error::from_raw_os_error(e)
        ),
        None => step.describe().to_string(),
    })
}

fn home_env(writable: &[PathBuf]) -> Vec<(String, String)> {
    writable
        .first()
        .map(|h| {
            let h = h.to_string_lossy().into_owned();
            vec![("HOME".to_string(), h.clone()), ("TMPDIR".to_string(), h)]
        })
        .unwrap_or_default()
}

/// No isolation at all, for tests and tools.
pub struct NoIsolation;

/// No confinement; for a fork spawner's child it keeps the report pipe, so
/// that a failure still names its step.
#[derive(Default)]
struct Unconfined {
    report: Option<std::os::fd::OwnedFd>,
}

impl Confinement for Unconfined {
    fn failed_step(&self) -> Option<String> {
        report_failure(self.report.as_ref()?)
    }
    fn kill(&self) {}
    fn oom_killed(&self) -> bool {
        false
    }
    fn uid(&self) -> Option<u32> {
        None
    }
    fn cgroup(&self) -> Option<&Path> {
        None
    }
}

impl Isolation for NoIsolation {
    fn confine(
        &self,
        cmd: &mut Command,
        _: &Profile,
        writable: &[PathBuf],
    ) -> std::io::Result<Box<dyn Confinement>> {
        if let Some(home) = writable.first() {
            cmd.env("HOME", home).env("TMPDIR", home);
        }
        Ok(Box::new(Unconfined::default()))
    }

    fn confine_fork(
        &self,
        _: &Profile,
        writable: &[PathBuf],
        cwd: &Path,
    ) -> std::io::Result<(Box<dyn Confinement>, ForkPlan)> {
        let pipe = ReportPipe::new()?;
        let cstr = CString::new(cwd.as_os_str().as_bytes()).map_err(std::io::Error::other)?;
        let plan = ChildPlan {
            cwd: Some(cstr),
            ..ChildPlan::default()
        };
        let ops = Ops {
            ops: plan.ops(),
            report: None,
        }
        .to_lisp(|_| None)?;
        Ok((
            Box::new(Unconfined {
                report: Some(pipe.read),
            }),
            ForkPlan {
                ops,
                fds: vec![pipe.write],
                env: home_env(writable),
                cwd: cwd.to_path_buf(),
                cgroup_dir: None,
            },
        ))
    }
}

/// Settings the sandbox needs from the global configuration.
#[derive(Debug, Clone)]
pub struct SandboxSettings {
    pub isolation: IsolationConfig,
    pub worker_memory_max: u64,
    pub worker_pids_max: u32,
    pub max_request_timeout: Duration,
    pub build_timeout: Duration,
}

impl SandboxSettings {
    pub fn from_config(cfg: &GlobalConfig) -> Self {
        SandboxSettings {
            isolation: cfg.isolation.clone(),
            worker_memory_max: cfg.limits.worker_memory_max.0,
            worker_pids_max: cfg.limits.worker_pids_max,
            max_request_timeout: cfg.limits.max_request_timeout,
            build_timeout: cfg.limits.build_timeout,
        }
    }

    pub fn limits(&self, profile: &Profile) -> Limits {
        const MIB: u64 = 1 << 20;
        const GIB: u64 = 1 << 30;
        match profile {
            Profile::Probe => Limits {
                memory_max: Some(self.worker_memory_max),
                pids_max: Some(self.worker_pids_max),
                nofile: 256,
                fsize: 64 * MIB,
                cpu_seconds: 120,
            },
            Profile::Build => Limits {
                memory_max: Some((self.worker_memory_max * 4).max(2 * GIB)),
                pids_max: Some(self.worker_pids_max.max(256)),
                nofile: 1024,
                fsize: 4 * GIB,
                cpu_seconds: self.build_timeout.as_secs() + 60,
            },
            Profile::Worker => Limits {
                memory_max: Some(self.worker_memory_max),
                pids_max: Some(self.worker_pids_max),
                nofile: 256,
                fsize: 256 * MIB,
                cpu_seconds: self.max_request_timeout.as_secs() + 60,
            },
            Profile::Custom(l) => l.clone(),
        }
    }
}

/// The layers actually in force.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ActiveLayers {
    pub separate_uids: bool,
    pub mount_namespace: bool,
    pub pid_namespace: bool,
    pub ipc_namespace: bool,
    pub uts_namespace: bool,
    pub net_namespace: bool,
    pub seccomp: bool,
    pub no_new_privs: bool,
    pub rlimits: bool,
    pub cgroups: bool,
}

impl ActiveLayers {
    pub fn list(&self) -> Vec<(&'static str, bool)> {
        vec![
            ("separate_uids", self.separate_uids),
            ("mount_namespace", self.mount_namespace),
            ("pid_namespace", self.pid_namespace),
            ("ipc_namespace", self.ipc_namespace),
            ("uts_namespace", self.uts_namespace),
            ("net_namespace", self.net_namespace),
            ("seccomp", self.seccomp),
            ("no_new_privs", self.no_new_privs),
            ("rlimits", self.rlimits),
            ("cgroups", self.cgroups),
        ]
    }
}

#[derive(Debug, thiserror::Error)]
#[error("enabled isolation layers cannot be applied:\n  {}", problems.join("\n  "))]
pub struct SandboxError {
    pub problems: Vec<String>,
}

#[derive(Clone)]
pub struct Sandbox {
    inner: Arc<Inner>,
}

struct Inner {
    settings: SandboxSettings,
    active: ActiveLayers,
    warnings: Vec<String>,
    uids: Option<UidPool>,
    cgroups: Option<Arc<CgroupManager>>,
    seccomp: Option<Vec<libc::sock_filter>>,
    server_ids: (u32, u32),
}

// sock_filter is plain data.
unsafe impl Send for Inner {}
unsafe impl Sync for Inner {}

/// cgroup setup moves the process, so it happens once per process.
fn cgroup_manager() -> &'static Result<Arc<CgroupManager>, String> {
    static MANAGER: OnceLock<Result<Arc<CgroupManager>, String>> = OnceLock::new();
    MANAGER.get_or_init(|| CgroupManager::setup().map(Arc::new))
}

impl Sandbox {
    pub fn new(settings: SandboxSettings) -> Result<Self, SandboxError> {
        let iso = &settings.isolation;
        let caps = caps::Capabilities::current();
        let mut problems = Vec::new();
        let mut warnings = Vec::new();
        let mut active = ActiveLayers::default();

        if iso.separate_uids {
            let missing = caps.missing(&[
                caps::CAP_SETUID,
                caps::CAP_SETGID,
                caps::CAP_CHOWN,
                caps::CAP_KILL,
                caps::CAP_DAC_OVERRIDE,
                caps::CAP_FOWNER,
            ]);
            if missing.is_empty() {
                active.separate_uids = true;
                let r = iso.uid_range;
                let range = format!("worker uid range {}-{}", r.first, r.first + r.count - 1);
                for (name, uid) in uids::passwd_overlap(r.first, r.count) {
                    warnings.push(format!("{range} includes uid {uid} of user '{name}'"));
                }
                let subuid = std::fs::read_to_string("/etc/subuid").unwrap_or_default();
                for c in uids::range_conflicts(r.first, r.count, &subuid) {
                    warnings.push(format!(
                        "{range} overlaps {c}; worker cleanup kills every process of a worker uid, so choose isolation.uid_range outside it"
                    ));
                }
            } else {
                problems.push(format!(
                    "isolation.separate_uids needs {} (run as root or grant them), or set isolation.separate_uids = false",
                    missing.join(", ")
                ));
            }
        }

        let ns = [
            ("mount_namespace", iso.mount_namespace),
            ("pid_namespace", iso.pid_namespace),
            ("ipc_namespace", iso.ipc_namespace),
            ("uts_namespace", iso.uts_namespace),
            ("net_namespace", iso.net_namespace),
        ];
        let wanted_ns: Vec<&str> = ns.iter().filter(|(_, on)| *on).map(|(n, _)| *n).collect();
        if !wanted_ns.is_empty() {
            if caps.has(caps::CAP_SYS_ADMIN) {
                active.mount_namespace = iso.mount_namespace;
                active.pid_namespace = iso.pid_namespace;
                active.ipc_namespace = iso.ipc_namespace;
                active.uts_namespace = iso.uts_namespace;
                active.net_namespace = iso.net_namespace;
            } else {
                problems.push(format!(
                    "isolation.{} need{} CAP_SYS_ADMIN (run as root or grant it), or set {} to false",
                    wanted_ns.join(", isolation."),
                    if wanted_ns.len() == 1 { "s" } else { "" },
                    if wanted_ns.len() == 1 { "it" } else { "them" }
                ));
            }
        }
        if active.mount_namespace && !kernel_at_least(5, 12) {
            problems
                .push("isolation.mount_namespace needs Linux 5.12 or newer (mount_setattr)".into());
            active.mount_namespace = false;
        }

        if iso.seccomp {
            if !iso.no_new_privs {
                problems.push("isolation.seccomp requires isolation.no_new_privs = true".into());
            } else if !seccomp::kernel_supports_seccomp() {
                problems.push("isolation.seccomp: the kernel does not support seccomp; set isolation.seccomp = false".into());
            } else {
                active.seccomp = true;
            }
        }
        active.no_new_privs = iso.no_new_privs;
        active.rlimits = iso.rlimits;

        let mut cgroups = None;
        if iso.cgroups {
            match cgroup_manager() {
                Ok(m) => {
                    active.cgroups = true;
                    cgroups = Some(m.clone());
                }
                Err(e) => warnings.push(format!(
                    "cgroups unavailable, so workers have no hard memory limit: {e}"
                )),
            }
        }

        if !problems.is_empty() {
            return Err(SandboxError { problems });
        }
        let r = iso.uid_range;
        let uids = active.separate_uids.then(|| {
            let busy = uids::busy_uids(r.first, r.count);
            if !busy.is_empty() {
                let list: Vec<String> = busy.iter().take(10).map(u32::to_string).collect();
                warnings.push(format!(
                    "processes already run as worker uid(s) {}{}; those uids are held back until they are gone",
                    list.join(", "),
                    if busy.len() > 10 { ", ..." } else { "" }
                ));
            }
            UidPool::new(r.first, r.count, &busy)
        });
        Ok(Sandbox {
            inner: Arc::new(Inner {
                uids,
                seccomp: active.seccomp.then(seccomp::filter),
                server_ids: unsafe { (libc::geteuid(), libc::getegid()) },
                settings,
                active,
                warnings,
                cgroups,
            }),
        })
    }

    pub fn active(&self) -> &ActiveLayers {
        &self.inner.active
    }

    pub fn warnings(&self) -> &[String] {
        &self.inner.warnings
    }

    pub fn settings(&self) -> &SandboxSettings {
        &self.inner.settings
    }

    /// The capabilities the active layers need at run time.
    pub fn needed_capabilities(&self) -> Vec<u32> {
        let a = &self.inner.active;
        let mut caps = Vec::new();
        if a.separate_uids {
            caps.extend([
                caps::CAP_SETUID,
                caps::CAP_SETGID,
                caps::CAP_CHOWN,
                caps::CAP_KILL,
                caps::CAP_DAC_OVERRIDE,
                caps::CAP_FOWNER,
            ]);
        }
        if a.mount_namespace
            || a.pid_namespace
            || a.ipc_namespace
            || a.uts_namespace
            || a.net_namespace
        {
            caps.push(caps::CAP_SYS_ADMIN);
        }
        caps
    }

    /// Drops every capability the active layers do not need (see
    /// [`caps::retain_only`]); must run before other threads exist. Returns
    /// the capabilities kept.
    pub fn drop_capabilities(&self) -> std::io::Result<Vec<&'static str>> {
        caps::retain_only(&self.needed_capabilities())
    }

    /// (free, in use, quarantined) worker uids, if uids are separated.
    pub fn uid_counts(&self) -> Option<(usize, usize, usize)> {
        self.inner.uids.as_ref().map(UidPool::counts)
    }

    /// Runs `true` through the sandbox to prove the layers can be applied.
    pub async fn self_test(&self, scratch: &Path) -> Result<(), String> {
        let dir = scratch.join("sandbox-self-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg("exit 0").current_dir(&dir);
        let guard = self
            .confine(&mut cmd, &Profile::Worker, std::slice::from_ref(&dir))
            .map_err(|e| e.to_string())?;
        let status = cmd
            .status()
            .await
            .map_err(|e| format!("cannot start a sandboxed process: {}", guard.spawn_error(e)))?;
        drop(guard);
        let _ = std::fs::remove_dir_all(&dir);
        if status.success() {
            Ok(())
        } else {
            Err(format!("a sandboxed 'sh -c \"exit 0\"' failed: {status}"))
        }
    }
}

impl Isolation for Sandbox {
    fn confine(
        &self,
        cmd: &mut Command,
        profile: &Profile,
        writable: &[PathBuf],
    ) -> std::io::Result<Box<dyn Confinement>> {
        let cwd = cmd
            .as_std()
            .get_current_dir()
            .map(std::path::absolute)
            .transpose()?;
        let (lease, plan, report) = self.prepare(profile, writable, cwd.as_deref())?;
        for (k, v) in home_env(&lease.writable) {
            cmd.env(k, v);
        }
        let ops = Arc::new(Ops {
            ops: plan.ops(),
            report: Some(report),
        });
        // SAFETY: Ops::apply only makes system calls on data prepared
        // here, which is what is allowed between fork and exec.
        unsafe {
            cmd.pre_exec(move || ops.apply());
        }
        Ok(Box::new(lease))
    }

    fn fork_mother_namespaces(&self) -> libc::c_int {
        if self.inner.active.net_namespace && self.inner.active.seccomp {
            libc::CLONE_NEWNET
        } else {
            0
        }
    }

    fn confine_fork(
        &self,
        profile: &Profile,
        writable: &[PathBuf],
        cwd: &Path,
    ) -> std::io::Result<(Box<dyn Confinement>, ForkPlan)> {
        let cwd = std::path::absolute(cwd)?;
        let (lease, mut plan, report) = self.prepare(profile, writable, Some(&cwd))?;
        plan.unshare_flags &= !self.fork_mother_namespaces();
        let ops = Ops {
            ops: plan.ops(),
            report: None,
        };
        // Index 0 is the report pipe, index 1 the cgroup's cgroup.procs.
        let cgroup_fd = plan.cgroup_procs_fd;
        let rendered = ops.to_lisp(|fd| (Some(fd) == cgroup_fd).then_some(1))?;
        let mut fds = vec![report];
        let mut cgroup_dir = None;
        if let Some(fd) = cgroup_fd {
            // SAFETY: the descriptor belongs to the lease's cgroup and is
            // open; the duplicate is owned by the plan.
            let dup = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()?;
            fds.push(dup);
            if let Some(cg) = &lease.cgroup {
                // Index 2: the directory, for CLONE_INTO_CGROUP.
                let dir = std::fs::File::open(cg.path())?;
                cgroup_dir = Some(fds.len());
                fds.push(dir.into());
            }
        }
        let env = home_env(&lease.writable);
        Ok((
            Box::new(lease),
            ForkPlan {
                ops: rendered,
                fds,
                env,
                cwd,
                cgroup_dir,
            },
        ))
    }
}

impl Sandbox {
    /// Leases what a confined process needs (uid, cgroup, report pipe) and
    /// plans its sandbox.
    fn prepare(
        &self,
        profile: &Profile,
        writable: &[PathBuf],
        cwd: Option<&Path>,
    ) -> std::io::Result<(Lease, ChildPlan, std::os::fd::OwnedFd)> {
        let inner = &self.inner;
        let a = &inner.active;
        let limits = inner.settings.limits(profile);

        let writable: Vec<PathBuf> = writable
            .iter()
            .map(|p| p.canonicalize())
            .collect::<std::io::Result<_>>()?;

        let mut lease = Lease {
            sandbox: inner.clone(),
            uid: None,
            cgroup: None,
            writable: writable.clone(),
            modes: Vec::new(),
            report: None,
        };
        if let Some(pool) = &inner.uids {
            let uid = pool.acquire().ok_or_else(|| {
                std::io::Error::other("no free worker uid (isolation.uid_range is exhausted)")
            })?;
            lease.uid = Some(uid);
            for w in &writable {
                chown_tree(w, uid, uid)?;
                // Private to the worker: other workers can reach tmp_dir and
                // could guess the name. The worker enters it only after
                // dropping to its uid, so the fork spawner's mother needs no
                // CAP_DAC_OVERRIDE for it.
                let mode = std::fs::metadata(w)?.permissions().mode() & 0o7777;
                lease.modes.push(mode);
                std::fs::set_permissions(w, std::fs::Permissions::from_mode(0o700))?;
            }
        }
        if let Some(m) = &inner.cgroups {
            lease.cgroup = Some(m.create(CgroupLimits {
                memory_max: limits.memory_max,
                pids_max: limits.pids_max,
            })?);
        }

        let cstr = |p: &Path| CString::new(p.as_os_str().as_bytes()).map_err(std::io::Error::other);
        let pipe = ReportPipe::new()?;
        lease.report = Some(pipe.read);
        let mut plan = ChildPlan {
            cgroup_procs_fd: lease.cgroup.as_ref().map(WorkerCgroup::procs_fd),
            ..ChildPlan::default()
        };
        if a.mount_namespace {
            plan.unshare_flags |= libc::CLONE_NEWNS;
        }
        if a.ipc_namespace {
            plan.unshare_flags |= libc::CLONE_NEWIPC;
        }
        if a.uts_namespace {
            plan.unshare_flags |= libc::CLONE_NEWUTS;
            plan.hostname = Some(CString::from(c"maxima"));
        }
        if a.net_namespace {
            plan.unshare_flags |= libc::CLONE_NEWNET;
        }
        plan.pid_namespace = a.pid_namespace;
        if a.mount_namespace {
            plan.mount = Some(MountPlan {
                writable: writable
                    .iter()
                    .map(|w| cstr(w))
                    .collect::<std::io::Result<_>>()?,
                mount_proc: a.pid_namespace,
            });
        }
        // Entered after the ids are dropped (see ChildPlan::ops), which also
        // makes the cwd refer to the new mounts.
        if let Some(cwd) = cwd {
            plan.cwd = Some(cstr(cwd)?);
        }
        plan.ids = lease.uid.map(|u| (u, u));
        if a.rlimits {
            plan.rlimits = vec![
                (libc::RLIMIT_NOFILE as i32, limits.nofile),
                (libc::RLIMIT_FSIZE as i32, limits.fsize),
                (libc::RLIMIT_CPU as i32, limits.cpu_seconds),
                (libc::RLIMIT_CORE as i32, 0),
            ];
            if let Some(p) = limits.pids_max.filter(|_| a.separate_uids) {
                plan.rlimits.push((libc::RLIMIT_NPROC as i32, u64::from(p)));
            }
        }
        plan.no_new_privs = a.no_new_privs;
        plan.seccomp = inner.seccomp.clone();
        Ok((lease, plan, pipe.write))
    }
}

struct Lease {
    sandbox: Arc<Inner>,
    uid: Option<u32>,
    cgroup: Option<WorkerCgroup>,
    writable: Vec<PathBuf>,
    /// The writable directories' modes before the lease made them private,
    /// restored when it ends.
    modes: Vec<u32>,
    /// Read end of the child's report pipe (one descriptor per confinement).
    report: Option<std::os::fd::OwnedFd>,
}

impl Confinement for Lease {
    fn failed_step(&self) -> Option<String> {
        report_failure(self.report.as_ref()?)
    }

    fn spawn_error(&self, e: std::io::Error) -> std::io::Error {
        match self.report.as_ref().and_then(child::read_failure) {
            Some((step, _)) => std::io::Error::new(
                e.kind(),
                format!("sandbox step failed: {}: {e}", step.describe()),
            ),
            None => e,
        }
    }

    fn kill(&self) {
        if let Some(cg) = &self.cgroup {
            cg.kill();
        } else if let Some(uid) = self.uid {
            kill_uid(uid);
        }
    }

    fn oom_killed(&self) -> bool {
        self.cgroup.as_ref().is_some_and(WorkerCgroup::oom_killed)
    }

    fn uid(&self) -> Option<u32> {
        self.uid
    }

    fn cgroup(&self) -> Option<&Path> {
        self.cgroup.as_ref().map(WorkerCgroup::path)
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut clean = true;
        // Every process of a confined worker runs in its cgroup: the plan
        // joins it first (or the process is created in it), before the
        // worker uid is taken, children inherit it, and a worker cannot move
        // itself out. So when the kernel confirms the cgroup empty, no
        // process of the uid is left, and neither the helper that kills the
        // uid's processes nor the scan of every process in /proc (which
        // took most of the server's CPU at a few hundred startups a second
        // on a machine with a thousand processes) can find anything.
        let mut emptied = false;
        if let Some(cg) = self.cgroup.take() {
            emptied = cg.destroy();
            clean &= emptied;
        }
        if let Some(uid) = self.uid {
            let mut tries = 0;
            if !emptied {
                kill_uid(uid);
            }
            while !emptied && uids::uid_has_processes(uid) {
                tries += 1;
                if tries > 50 {
                    tracing::warn!("processes of worker uid {uid} survived; quarantining the uid");
                    clean = false;
                    break;
                }
                kill_uid(uid);
                std::thread::sleep(Duration::from_millis(10));
            }
            let (su, sg) = self.sandbox.server_ids;
            for (i, w) in self.writable.iter().enumerate() {
                if let Err(e) = chown_tree(w, su, sg) {
                    tracing::warn!("cannot take back {}: {e}", w.display());
                }
                if let Some(&mode) = self.modes.get(i) {
                    let _ = std::fs::set_permissions(w, std::fs::Permissions::from_mode(mode));
                }
            }
            if let Some(pool) = &self.sandbox.uids {
                pool.release(uid, clean);
            }
        }
    }
}

/// Kills every process of `uid` by forking a helper that becomes `uid` and
/// sends `kill(-1, SIGKILL)`, which reaches exactly that uid's processes.
fn kill_uid(uid: u32) {
    // SAFETY: the child only makes system calls and exits.
    unsafe {
        let pid = libc::fork();
        if pid == 0 {
            if libc::setresgid(uid, uid, uid) == 0 && libc::setresuid(uid, uid, uid) == 0 {
                libc::kill(-1, libc::SIGKILL);
            }
            libc::_exit(0);
        }
        if pid > 0 {
            let mut st = 0;
            while libc::waitpid(pid, &mut st, 0) < 0 && *libc::__errno_location() == libc::EINTR {}
        }
    }
}

fn chown_tree(p: &Path, uid: u32, gid: u32) -> std::io::Result<()> {
    std::os::unix::fs::lchown(p, Some(uid), Some(gid))?;
    let meta = std::fs::symlink_metadata(p)?;
    if meta.is_dir() {
        for e in std::fs::read_dir(p)? {
            chown_tree(&e?.path(), uid, gid)?;
        }
    }
    Ok(())
}

/// Directories in `path`'s ancestry that other users cannot traverse, which
/// would stop worker uids from reaching their directories.
pub fn untraversable_ancestors(path: &Path) -> Vec<PathBuf> {
    let Ok(abs) = std::path::absolute(path) else {
        return Vec::new();
    };
    abs.ancestors()
        .filter(|a| {
            std::fs::metadata(a).is_ok_and(|m| m.is_dir() && m.permissions().mode() & 0o001 == 0)
        })
        .map(Path::to_path_buf)
        .collect()
}

fn kernel_at_least(major: u32, minor: u32) -> bool {
    let Ok(release) = std::fs::read_to_string("/proc/sys/kernel/osrelease") else {
        return false;
    };
    let mut it = release
        .trim()
        .split(['.', '-'])
        .map(|p| p.parse::<u32>().unwrap_or(0));
    let (ma, mi) = (it.next().unwrap_or(0), it.next().unwrap_or(0));
    (ma, mi) >= (major, minor)
}
