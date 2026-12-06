// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux capabilities: reading the server's own, and dropping the ones the
//! active isolation layers do not need.
//!
//! The server starts as root and keeps only what its layers use (see
//! [`retain_only`]): the bounding set is reduced first (which needs
//! `CAP_SETPCAP`), the ambient and inheritable sets are cleared, and the
//! effective and permitted sets are reduced to the list. Capabilities belong
//! to threads, so this must happen while the process has only one, before
//! the async runtime starts; the status page lists the capabilities kept.

pub const CAP_CHOWN: u32 = 0;
pub const CAP_DAC_OVERRIDE: u32 = 1;
pub const CAP_FOWNER: u32 = 3;
pub const CAP_KILL: u32 = 5;
pub const CAP_SETGID: u32 = 6;
pub const CAP_SETUID: u32 = 7;
pub const CAP_SYS_ADMIN: u32 = 21;

pub fn name(cap: u32) -> &'static str {
    match cap {
        CAP_CHOWN => "CAP_CHOWN",
        CAP_DAC_OVERRIDE => "CAP_DAC_OVERRIDE",
        CAP_FOWNER => "CAP_FOWNER",
        CAP_KILL => "CAP_KILL",
        CAP_SETGID => "CAP_SETGID",
        CAP_SETUID => "CAP_SETUID",
        CAP_SYS_ADMIN => "CAP_SYS_ADMIN",
        _ => "CAP_?",
    }
}

/// The effective capability set, from `/proc/self/status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities(pub u64);

impl Capabilities {
    pub fn current() -> Self {
        let bits = std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find_map(|l| l.strip_prefix("CapEff:"))
                    .and_then(|v| u64::from_str_radix(v.trim(), 16).ok())
            })
            .unwrap_or(0);
        Capabilities(bits)
    }

    pub fn has(self, cap: u32) -> bool {
        self.0 & (1 << cap) != 0
    }

    /// The capabilities in `wanted` that are missing.
    pub fn missing(self, wanted: &[u32]) -> Vec<&'static str> {
        wanted
            .iter()
            .filter(|c| !self.has(**c))
            .map(|c| name(*c))
            .collect()
    }
}

pub const CAP_SETPCAP: u32 = 8;

#[repr(C)]
struct CapHeader {
    version: u32,
    pid: i32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct CapData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;

fn last_cap() -> u32 {
    std::fs::read_to_string("/proc/sys/kernel/cap_last_cap")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(40)
}

fn thread_count() -> Option<u32> {
    std::fs::read_to_string("/proc/self/status")
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix("Threads:"))?
        .trim()
        .parse()
        .ok()
}

/// Reduces the process to the capabilities in `keep`: they stay in the
/// effective and permitted sets (if held), everything else leaves the
/// effective, permitted and inheritable sets, the ambient set is cleared and,
/// when `CAP_SETPCAP` allows it, the bounding set is reduced too.
///
/// Capabilities are per thread, so this must run while the process is
/// single-threaded (before the async runtime starts); threads created later
/// inherit the reduced sets. Returns the names of the capabilities kept.
pub fn retain_only(keep: &[u32]) -> std::io::Result<Vec<&'static str>> {
    if thread_count() != Some(1) {
        return Err(std::io::Error::other(
            "capabilities can only be dropped while the process is single-threaded",
        ));
    }
    let before = Capabilities::current();
    let last = last_cap();
    // SAFETY: plain syscalls on our own process with valid pointers.
    unsafe {
        if before.has(CAP_SETPCAP) {
            for cap in 0..=last {
                if !keep.contains(&cap) {
                    libc::prctl(libc::PR_CAPBSET_DROP, cap as libc::c_ulong, 0, 0, 0);
                }
            }
        }
        libc::prctl(
            libc::PR_CAP_AMBIENT,
            libc::PR_CAP_AMBIENT_CLEAR_ALL as libc::c_ulong,
            0,
            0,
            0,
        );

        let mut header = CapHeader {
            version: LINUX_CAPABILITY_VERSION_3,
            pid: 0,
        };
        let mut data = [CapData::default(); 2];
        if libc::syscall(libc::SYS_capget, &mut header, data.as_mut_ptr()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut mask = [0u32; 2];
        for &c in keep {
            mask[(c / 32) as usize] |= 1 << (c % 32);
        }
        for i in 0..2 {
            data[i].permitted &= mask[i];
            data[i].effective &= data[i].permitted;
            data[i].inheritable = 0;
        }
        if libc::syscall(libc::SYS_capset, &mut header, data.as_ptr()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    let after = Capabilities::current();
    Ok(keep
        .iter()
        .filter(|c| after.has(**c))
        .map(|c| name(*c))
        .collect())
}
