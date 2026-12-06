// SPDX-License-Identifier: GPL-3.0-or-later
//! Memory measurement for the pool controller.
//!
//! * **Available memory** is the smaller of what the server's cgroup still
//!   allows (`memory.max` − `memory.current`, on the nearest ancestor with a
//!   limit) and the system's `MemAvailable`. The server's cgroup contains its
//!   workers, so their memory is already counted in it.
//! * **A worker's footprint** is its proportional set size, PSS
//!   (`/proc/<pid>/smaps_rollup`), summed over its cgroup when it has one.
//!   PSS divides each shared page among the processes that map it, so pages
//!   of the image that many workers share are not counted once per worker,
//!   and the sum over all workers (and a fork spawner's mother) counts every
//!   page once.

use std::path::{Path, PathBuf};

/// Where the controller gets its memory figures from.
pub trait MemoryProbe: Send + Sync + 'static {
    /// Bytes still available for new processes.
    fn available(&self) -> u64;
}

/// The real system: `/proc/meminfo` and the server's cgroup.
pub struct SystemMemory {
    /// The cgroup whose limit applies to the server and its workers: the
    /// parent of `supervisor/` when cgroups are in use.
    cgroup: Option<PathBuf>,
}

impl SystemMemory {
    /// Measures the cgroup the server runs in and the whole system.
    pub fn new() -> Self {
        SystemMemory {
            cgroup: own_limiting_cgroup(),
        }
    }
}

impl Default for SystemMemory {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryProbe for SystemMemory {
    fn available(&self) -> u64 {
        let mut avail = mem_available().unwrap_or(u64::MAX);
        if let Some(cg) = &self.cgroup {
            let max = read_u64(&cg.join("memory.max"));
            let cur = read_u64(&cg.join("memory.current"));
            if let (Some(max), Some(cur)) = (max, cur) {
                avail = avail.min(max.saturating_sub(cur));
            }
        }
        avail
    }
}

fn mem_available() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let kb: u64 = text
        .lines()
        .find_map(|l| l.strip_prefix("MemAvailable:"))?
        .trim()
        .trim_end_matches("kB")
        .trim()
        .parse()
        .ok()?;
    Some(kb * 1024)
}

/// The nearest cgroup, from ours upwards, that has a memory limit.
fn own_limiting_cgroup() -> Option<PathBuf> {
    let text = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let rel = text.lines().find_map(|l| l.strip_prefix("0::"))?;
    let mut p = Path::new("/sys/fs/cgroup").join(rel.trim_start_matches('/'));
    loop {
        if read_u64(&p.join("memory.max")).is_some() {
            return Some(p);
        }
        if !p.pop() || p == Path::new("/sys/fs/cgroup") {
            return None;
        }
    }
}

/// Reads a number; "max" and errors give `None`.
fn read_u64(p: &Path) -> Option<u64> {
    std::fs::read_to_string(p).ok()?.trim().parse().ok()
}

/// PSS of one process in bytes.
pub fn pss(pid: u32) -> Option<u64> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")).ok()?;
    let kb: u64 = text
        .lines()
        .find_map(|l| l.strip_prefix("Pss:"))?
        .trim()
        .trim_end_matches("kB")
        .trim()
        .parse()
        .ok()?;
    Some(kb * 1024)
}

/// Summed PSS of all processes in a cgroup.
pub fn cgroup_pss(cgroup: &Path) -> Option<u64> {
    let procs = std::fs::read_to_string(cgroup.join("cgroup.procs")).ok()?;
    let total = procs
        .split_whitespace()
        .filter_map(|p| p.parse().ok())
        .filter_map(pss)
        .sum();
    Some(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measures_something() {
        assert!(SystemMemory::new().available() > 0);
        assert!(pss(std::process::id()).is_some_and(|b| b > 0));
    }
}
