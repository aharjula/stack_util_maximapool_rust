// SPDX-License-Identifier: GPL-3.0-or-later
//! cgroup v2: one child cgroup per worker for memory/pids limits, OOM
//! detection and killing the whole process tree.
//!
//! The server must run in a delegated subtree (systemd `Delegate=yes`). Its
//! own processes are moved into `supervisor/` so that controllers can be
//! enabled for children (the "no internal processes" rule):
//!
//! ```text
//! <base>/                 delegated, +memory +pids for children
//!     supervisor/         the server
//!     workers/            +memory +pids for children
//!         w-<n>/          one per worker: memory.max, pids.max
//! ```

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
            return Err("the server runs in the root cgroup; it needs a delegated cgroup (systemd Delegate=yes)".into());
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
        let others: Vec<String> = fs::read_to_string(base.join("cgroup.procs"))
            .map_err(|e| e.to_string())?
            .split_whitespace()
            .filter(|p| *p != std::process::id().to_string())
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
        write_file(
            &supervisor.join("cgroup.procs"),
            &std::process::id().to_string(),
        )
        .map_err(|e| {
            format!(
                "cannot move into {}: {e} (is the cgroup delegated to this user?)",
                supervisor.display()
            )
        })?;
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
    /// cgroup was confirmed empty.
    pub fn destroy(self) -> bool {
        kill_and_remove(&self.path, Duration::from_secs(2))
    }
}

fn kill_and_remove(path: &Path, wait: Duration) -> bool {
    let _ = write_file(&path.join("cgroup.kill"), "1");
    let deadline = Instant::now() + wait;
    loop {
        if !read_key(&path.join("cgroup.events"), "populated").is_some_and(|n| n > 0) {
            break;
        }
        if Instant::now() > deadline {
            tracing::warn!("cgroup {} still populated after kill", path.display());
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    match fs::remove_dir(path) {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!("cannot remove cgroup {}: {e}", path.display());
            false
        }
    }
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
