// SPDX-License-Identifier: GPL-3.0-or-later
//! The pool of worker user ids.
//!
//! Every confined process runs as a user id of its own from a reserved range
//! (by default 1900000000–1900000999, 1000 ids). A separate uid is what keeps
//! workers from signalling, tracing or reading each other, and it makes
//! cleanup simple: when a worker is done, a helper process that becomes the
//! uid calls `kill(-1, SIGKILL)`, which reaches every process of that uid.
//!
//! Because cleanup kills everything a worker uid owns, the range must not
//! belong to anyone else. The default lies in a part of the uid space that
//! systemd's table of uid ranges leaves unused: above the subordinate uids
//! that `useradd` hands out for rootless containers and above the
//! `systemd-nspawn` range, below 2³¹. At startup [`range_conflicts`] and
//! [`passwd_overlap`] warn if the range overlaps `/etc/passwd`,
//! `/etc/subuid` or one of systemd's ranges.
//!
//! Uids are handed out in rotation: a released uid goes to the back of the
//! queue, so the same uid does not reappear in the logs soon after. A uid
//! whose processes could not be confirmed gone is quarantined instead of
//! reused, and checked again at most every 30 seconds; zombies do not count,
//! since they run nothing. Uids that already have processes when the server
//! starts begin in quarantine.

use std::collections::{BTreeSet, VecDeque};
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
    /// `busy` uids already have processes: they start in quarantine.
    pub fn new(first: u32, count: u32, busy: &BTreeSet<u32>) -> Self {
        UidPool {
            inner: Mutex::new(Inner {
                free: (first..first + count)
                    .filter(|u| !busy.contains(u))
                    .collect(),
                in_use: 0,
                quarantined: busy.iter().copied().collect(),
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
    let mut found = false;
    for_each_process_uid(|ids| {
        found = ids.contains(&uid);
        !found
    });
    found
}

/// Uids in `[first, first+count)` that some process runs as.
pub fn busy_uids(first: u32, count: u32) -> BTreeSet<u32> {
    let mut busy = BTreeSet::new();
    for_each_process_uid(|ids| {
        busy.extend(ids.iter().filter(|u| **u >= first && **u - first < count));
        true
    });
    busy
}

/// Calls `f` with the (real, effective, saved, fs) uids of every live
/// process until it returns false. A zombie runs nothing; it only waits for
/// its parent (which may be the server) to collect its exit status.
fn for_each_process_uid(mut f: impl FnMut(&[u32]) -> bool) {
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return;
    };
    for e in rd.flatten() {
        if !e
            .file_name()
            .to_str()
            .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()))
        {
            continue;
        }
        let Ok(s) = std::fs::read_to_string(e.path().join("status")) else {
            continue;
        };
        let zombie = s
            .lines()
            .find_map(|l| l.strip_prefix("State:"))
            .is_some_and(|st| st.trim_start().starts_with('Z'));
        if zombie {
            continue;
        }
        let ids: Vec<u32> = s
            .lines()
            .find_map(|l| l.strip_prefix("Uid:"))
            .map(|ids| {
                ids.split_whitespace()
                    .filter_map(|i| i.parse().ok())
                    .collect()
            })
            .unwrap_or_default();
        if !f(&ids) {
            return;
        }
    }
}

/// Uid ranges that systemd allocates from (docs: UIDS-GIDS.md).
const SYSTEMD_RANGES: [(u32, u32, &str); 5] = [
    (60001, 60513, "systemd-homed users"),
    (60514, 60705, "systemd container and greeter users"),
    (61184, 65519, "systemd DynamicUser= services"),
    (524288, 1879048191, "systemd-nspawn container uids"),
    (2147352576, 2147418111, "systemd foreign OS image uids"),
];

/// Why `[first, first+count)` might be shared with something else: known
/// systemd ranges, subordinate uid ranges (rootless containers) and the
/// 16-bit overflow uids.
pub fn range_conflicts(first: u32, count: u32, subuid: &str) -> Vec<String> {
    let last = first.saturating_add(count - 1);
    let overlaps = |a: u32, b: u32| first <= b && a <= last;
    let mut v: Vec<String> = SYSTEMD_RANGES
        .iter()
        .filter(|(a, b, _)| overlaps(*a, *b))
        .map(|(a, b, what)| format!("{a}-{b} ({what})"))
        .collect();
    for l in subuid.lines() {
        let mut f = l.trim().split(':');
        let (Some(owner), Some(Ok(a)), Some(Ok(n))) = (
            f.next(),
            f.next().map(str::parse::<u32>),
            f.next().map(str::parse::<u32>),
        ) else {
            continue;
        };
        if n > 0 && overlaps(a, a.saturating_add(n - 1)) {
            v.push(format!(
                "{a}-{} (subordinate uids of '{owner}' in /etc/subuid)",
                a.saturating_add(n - 1)
            ));
        }
    }
    for special in [65534, 65535, 0x7fff_ffff] {
        if overlaps(special, special) {
            v.push(format!("{special} (a special uid)"));
        }
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_and_quarantine() {
        let p = UidPool::new(100, 3, &BTreeSet::new());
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

    #[test]
    fn busy_uids_start_quarantined() {
        let p = UidPool::new(100, 3, &BTreeSet::from([101]));
        assert_eq!(p.counts(), (2, 0, 1));
        assert_eq!(p.acquire(), Some(100));
        assert_eq!(p.acquire(), Some(102));
        let me = unsafe { libc::getuid() };
        assert!(busy_uids(me, 1).contains(&me));
        assert!(uid_has_processes(me));
    }

    #[test]
    fn conflicting_ranges() {
        assert!(range_conflicts(1_900_000_000, 1000, "").is_empty());
        let old_default = range_conflicts(61000, 1000, "");
        assert_eq!(old_default.len(), 1, "{old_default:?}");
        assert!(old_default[0].contains("DynamicUser"));
        let sub = range_conflicts(100500, 10, "alice:100000:65536\nbob:165536:65536\n");
        assert_eq!(sub.len(), 1, "{sub:?}");
        assert!(sub[0].contains("'alice'"));
        assert!(range_conflicts(65530, 10, "")[0].contains("65534"));
    }
}
