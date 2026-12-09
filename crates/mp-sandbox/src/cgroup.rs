// SPDX-License-Identifier: GPL-3.0-or-later
//! cgroup v2: one cgroup per worker, for a hard memory limit, detecting
//! out-of-memory kills, and killing a worker's whole process tree.
//!
//! The server must run in a cgroup subtree delegated to it (systemd's
//! `Delegate=yes`). The kernel only lets a cgroup enable controllers for its
//! children if it has no processes of its own, so at startup the server moves
//! itself into `supervisor/` and creates `workers/`:
//!
//! ```text
//! <base>/                 delegated; +memory +pids for children
//!     supervisor/         the server
//!     workers/            +memory +pids for children
//!         w-<n>/          one per worker: memory.max, memory.swap.max = 0,
//!                         memory.oom.group = 1, pids.max
//! ```
//!
//! A worker is placed in its cgroup by writing to its `cgroup.procs` from the
//! child before anything else happens. Killing writes `cgroup.kill`, which
//! reaches every process in the cgroup, including ones that changed their
//! process group. An out-of-memory kill is read from `memory.events`.
//!
//! If anything else shares the server's cgroup (for example a login session
//! when the server is started with plain `sudo`), the setup is refused with
//! an explanation; `systemd-run --scope -p Delegate=yes` gives a manual run a
//! delegated cgroup of its own.
//!
//! In a container with its own cgroup namespace, `<base>` is the namespace
//! root, `/sys/fs/cgroup`, which is then the container's cgroup rather than
//! the host's root (recognised by its `cgroup.type` file). Container runtimes
//! mount it read-only; with `CAP_SYS_ADMIN` (and no AppArmor profile
//! forbidding mounts) the server makes that one mount writable. Its own init
//! (PID 1, see the server's `init` module) moves into `supervisor/` too.

use std::fs;
use std::io::Write;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const CGROUP_ROOT: &str = "/sys/fs/cgroup";

#[derive(Debug)]
pub struct CgroupManager {
    workers: PathBuf,
    next: AtomicU64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CgroupLimits {
    pub memory_max: Option<u64>,
    pub pids_max: Option<u32>,
}

/// The cgroup of one worker.
#[derive(Debug)]
pub struct WorkerCgroup {
    path: PathBuf,
    /// `cgroup.procs`, opened before the fork so the child only has to write.
    procs: OwnedFd,
}

impl CgroupManager {
    /// Sets up the layout below the process's current cgroup.
    pub fn setup() -> Result<Self, String> {
        let base = current_cgroup()?;
        if base == Path::new(CGROUP_ROOT) {
            // Only non-root cgroups have cgroup.type: this is the root of a
            // cgroup namespace (a container), not the host's root.
            if !base.join("cgroup.type").exists() {
                return Err("the server runs in the root cgroup; it needs a delegated cgroup (systemd Delegate=yes)".into());
            }
            make_writable(&base)?;
        }
        Self::setup_at(&base)
    }

    fn setup_at(base: &Path) -> Result<Self, String> {
        let controllers = fs::read_to_string(base.join("cgroup.controllers"))
            .map_err(|e| format!("{}: {e}", base.display()))?;
        for c in ["memory", "pids"] {
            if !controllers.split_whitespace().any(|x| x == c) {
                return Err(format!(
                    "the '{c}' controller is not available in {} (is the cgroup delegated with Delegate=yes?)",
                    base.display()
                ));
            }
        }
        let supervisor = base.join("supervisor");
        let workers = base.join("workers");
        // Only this process moves. Anything else sharing the cgroup (a login
        // session under plain sudo, say) must not be touched, so that case
        // is refused below when the controllers cannot be enabled.
        let init = own_init();
        let others: Vec<String> = fs::read_to_string(base.join("cgroup.procs"))
            .map_err(|e| e.to_string())?
            .split_whitespace()
            .filter(|p| *p != std::process::id().to_string() && !(init && *p == "1"))
            .map(str::to_string)
            .collect();
        if !others.is_empty() {
            return Err(format!(
                "{} also contains other processes ({}); run the server in a cgroup of its own \
                 (a systemd service with Delegate=yes, or systemd-run --scope -p Delegate=yes)",
                base.display(),
                others.join(" ")
            ));
        }
        mkdir(&supervisor)?;
        let mut movers = vec![std::process::id().to_string()];
        if init {
            movers.push("1".into());
        }
        for pid in movers {
            write_file(&supervisor.join("cgroup.procs"), &pid).map_err(|e| {
                format!(
                    "cannot move {pid} into {}: {e} (is the cgroup delegated to this user?)",
                    supervisor.display()
                )
            })?;
        }
        write_file(&base.join("cgroup.subtree_control"), "+memory +pids")
            .map_err(|e| format!("cannot enable controllers in {}: {e}", base.display()))?;
        mkdir(&workers)?;
        write_file(&workers.join("cgroup.subtree_control"), "+memory +pids")
            .map_err(|e| format!("cannot enable controllers in {}: {e}", workers.display()))?;
        // Leftovers from a previous run of the server.
        if let Ok(rd) = fs::read_dir(&workers) {
            for e in rd.flatten().filter(|e| e.path().is_dir()) {
                let _ = kill_and_remove(&e.path(), Duration::from_secs(2));
            }
        }
        Ok(CgroupManager {
            workers,
            next: AtomicU64::new(0),
        })
    }

    pub fn create(&self, limits: CgroupLimits) -> std::io::Result<WorkerCgroup> {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        let path = self.workers.join(format!("w-{n}"));
        fs::create_dir(&path)?;
        let set = || -> std::io::Result<()> {
            if let Some(m) = limits.memory_max {
                write_file(&path.join("memory.max"), &m.to_string())?;
                // No swapping around the limit, where supported.
                let swap = path.join("memory.swap.max");
                if swap.exists() {
                    write_file(&swap, "0")?;
                }
                write_file(&path.join("memory.oom.group"), "1")?;
            }
            if let Some(p) = limits.pids_max {
                write_file(&path.join("pids.max"), &p.to_string())?;
            }
            Ok(())
        };
        if let Err(e) = set() {
            let _ = fs::remove_dir(&path);
            return Err(e);
        }
        let procs = fs::OpenOptions::new()
            .write(true)
            .open(path.join("cgroup.procs"))
            .map(OwnedFd::from)?;
        Ok(WorkerCgroup { path, procs })
    }

    pub fn workers_dir(&self) -> &Path {
        &self.workers
    }
}

impl WorkerCgroup {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn procs_fd(&self) -> i32 {
        self.procs.as_raw_fd()
    }

    pub fn kill(&self) {
        let _ = write_file(&self.path.join("cgroup.kill"), "1");
    }

    pub fn oom_killed(&self) -> bool {
        read_key(&self.path.join("memory.events"), "oom_kill").is_some_and(|n| n > 0)
    }

    pub fn populated(&self) -> bool {
        read_key(&self.path.join("cgroup.events"), "populated").is_some_and(|n| n > 0)
    }

    /// Kills everything inside and removes the cgroup. Returns whether the
    /// cgroup was confirmed empty: then no process that was in it is left.
    pub fn destroy(self) -> bool {
        kill_and_remove(&self.path, Duration::from_secs(2))
    }
}

/// Kills everything in the cgroup at `path` and removes it. Returns whether
/// the kernel confirmed it empty (`populated 0`), which means every process
/// that was ever in it is gone. A cgroup that cannot be removed although
/// empty is only logged.
fn kill_and_remove(path: &Path, wait: Duration) -> bool {
    let _ = write_file(&path.join("cgroup.kill"), "1");
    let deadline = Instant::now() + wait;
    let emptied = loop {
        match read_key(&path.join("cgroup.events"), "populated") {
            Some(0) => break true,
            // Unreadable: try to remove it, but nothing is confirmed.
            None => break false,
            Some(_) if Instant::now() > deadline => {
                tracing::warn!("cgroup {} still populated after kill", path.display());
                return false;
            }
            Some(_) => std::thread::sleep(Duration::from_millis(5)),
        }
    };
    if let Err(e) = fs::remove_dir(path) {
        tracing::warn!("cannot remove cgroup {}: {e}", path.display());
    }
    emptied
}

/// Whether PID 1 is this program acting as our init (we are its child).
fn own_init() -> bool {
    // SAFETY: getppid has no preconditions.
    let parent = unsafe { libc::getppid() };
    parent == 1
        && std::process::id() != 1
        && fs::read_link("/proc/1/exe")
            .ok()
            .is_some_and(|a| fs::read_link("/proc/self/exe").ok() == Some(a))
}

/// Clears the read-only flag of the cgroup mount at `dir` (this mount only,
/// in this mount namespace) if it is set.
fn make_writable(dir: &Path) -> Result<(), String> {
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    let c =
        std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()).map_err(|e| e.to_string())?;
    // SAFETY: valid path and out-pointer.
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 || st.f_flag & libc::ST_RDONLY == 0 {
        return Ok(());
    }
    #[repr(C)]
    struct MountAttr {
        attr_set: u64,
        attr_clr: u64,
        propagation: u64,
        userns_fd: u64,
    }
    const MOUNT_ATTR_RDONLY: u64 = 0x1;
    let rw = MountAttr {
        attr_set: 0,
        attr_clr: MOUNT_ATTR_RDONLY,
        propagation: 0,
        userns_fd: 0,
    };
    // SAFETY: valid path and attribute struct of the size passed.
    let r = unsafe {
        libc::syscall(
            libc::SYS_mount_setattr,
            libc::AT_FDCWD,
            c.as_ptr(),
            0,
            &rw as *const MountAttr,
            std::mem::size_of::<MountAttr>(),
        )
    };
    if r != 0 {
        return Err(format!(
            "{} is mounted read-only and cannot be made writable: {} (in a container: add CAP_SYS_ADMIN and \
             allow mounts, e.g. docker run --cap-add SYS_ADMIN --security-opt apparmor=unconfined)",
            dir.display(),
            std::io::Error::last_os_error()
        ));
    }
    tracing::info!(
        "made the container's cgroup mount {} writable",
        dir.display()
    );
    Ok(())
}

fn current_cgroup() -> Result<PathBuf, String> {
    let text = fs::read_to_string("/proc/self/cgroup").map_err(|e| e.to_string())?;
    let rel = text
        .lines()
        .find_map(|l| l.strip_prefix("0::"))
        .ok_or("no cgroup v2 hierarchy (unified mode is required)")?;
    Ok(Path::new(CGROUP_ROOT).join(rel.trim_start_matches('/')))
}

fn mkdir(p: &Path) -> Result<(), String> {
    match fs::create_dir(p) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(format!("cannot create {}: {e}", p.display())),
    }
}

fn write_file(p: &Path, value: &str) -> std::io::Result<()> {
    fs::OpenOptions::new()
        .write(true)
        .open(p)?
        .write_all(value.as_bytes())
}

fn read_key(p: &Path, key: &str) -> Option<u64> {
    fs::read_to_string(p).ok()?.lines().find_map(|l| {
        let (k, v) = l.split_once(' ')?;
        (k == key).then(|| v.trim().parse().ok())?
    })
}
