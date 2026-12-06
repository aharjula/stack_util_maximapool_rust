// SPDX-License-Identifier: GPL-3.0-or-later
//! The pool of worker uids.
//!
//! Uids are handed out in rotation: a released uid goes to the back of the
//! queue, so the same uid does not reappear in logs too soon. A uid whose
//! processes could not be confirmed gone is quarantined instead of reused.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How often quarantined uids are checked again.
const RECHECK_EVERY: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub struct UidPool {
    inner: Mutex<Inner>,
}

#[derive(Debug)]
struct Inner {
    free: VecDeque<u32>,
    in_use: usize,
    quarantined: Vec<u32>,
    last_recheck: Option<Instant>,
}

impl UidPool {
    pub fn new(first: u32, count: u32) -> Self {
        UidPool {
            inner: Mutex::new(Inner {
                free: (first..first + count).collect(),
                in_use: 0,
                quarantined: Vec::new(),
                last_recheck: None,
            }),
        }
    }

    pub fn acquire(&self) -> Option<u32> {
        let mut i = self.inner.lock().expect("uid pool lock");
        // A quarantined uid whose processes are gone by now can be reused.
        if !i.quarantined.is_empty() && i.last_recheck.is_none_or(|t| t.elapsed() >= RECHECK_EVERY)
        {
            i.last_recheck = Some(Instant::now());
            let (gone, still): (Vec<u32>, Vec<u32>) =
                i.quarantined.iter().partition(|u| !uid_has_processes(**u));
            if !gone.is_empty() {
                tracing::info!("worker uids {gone:?} are free again after quarantine");
            }
            i.quarantined = still;
            i.free.extend(gone);
        }
        let uid = i.free.pop_front()?;
        i.in_use += 1;
        Some(uid)
    }

    /// Returns a uid. `clean` says whether all its processes are known gone.
    pub fn release(&self, uid: u32, clean: bool) {
        let mut i = self.inner.lock().expect("uid pool lock");
        i.in_use -= 1;
        if clean {
            i.free.push_back(uid);
        } else {
            i.quarantined.push(uid);
        }
    }

    /// (free, in use, quarantined)
    pub fn counts(&self) -> (usize, usize, usize) {
        let i = self.inner.lock().expect("uid pool lock");
        (i.free.len(), i.in_use, i.quarantined.len())
    }
}

/// Uids of `/etc/passwd` entries that fall inside `[first, first+count)`.
pub fn passwd_overlap(first: u32, count: u32) -> Vec<(String, u32)> {
    let Ok(text) = std::fs::read_to_string("/etc/passwd") else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|l| {
            let mut f = l.split(':');
            let name = f.next()?;
            let uid: u32 = f.nth(1)?.parse().ok()?;
            (uid >= first && uid - first < count).then(|| (name.to_string(), uid))
        })
        .collect()
}

/// Whether any process runs as `uid`, from `/proc/*/status`.
pub fn uid_has_processes(uid: u32) -> bool {
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return false;
    };
    rd.flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()))
        })
        .any(|e| {
            std::fs::read_to_string(e.path().join("status")).is_ok_and(|s| {
                // A zombie runs nothing; it only waits for its parent (which
                // may be the server) to collect its exit status.
                let zombie = s
                    .lines()
                    .find_map(|l| l.strip_prefix("State:"))
                    .is_some_and(|st| st.trim_start().starts_with('Z'));
                !zombie
                    && s.lines()
                        .find_map(|l| l.strip_prefix("Uid:"))
                        .is_some_and(|ids| ids.split_whitespace().any(|id| id == uid.to_string()))
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_and_quarantine() {
        let p = UidPool::new(100, 3);
        let a = p.acquire().unwrap();
        let b = p.acquire().unwrap();
        assert_eq!((a, b), (100, 101));
        p.release(a, true);
        assert_eq!(
            p.acquire(),
            Some(102),
            "next uid, not the one just released"
        );
        assert_eq!(p.acquire(), Some(100));
        assert_eq!(p.acquire(), None);
        p.release(b, false);
        assert_eq!(p.counts(), (0, 2, 1));
        assert_eq!(p.acquire(), None, "quarantined uid is not reused");
    }
}
