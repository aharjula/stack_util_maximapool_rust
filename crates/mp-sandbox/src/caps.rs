// SPDX-License-Identifier: GPL-3.0-or-later
//! Reading the process's effective capabilities.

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
