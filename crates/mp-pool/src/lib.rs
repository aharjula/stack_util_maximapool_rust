// SPDX-License-Identifier: GPL-3.0-or-later
//! The process pool.
//!
//! * [`spawner`]: the [`Spawner`]/[`Worker`] traits and the request types.
//! * [`exec`]: the exec spawner, which starts a saved image per worker.
//! * [`memory`]: measuring available memory and worker footprints (PSS).
//! * [`pool`]: the controller: per-endpoint queues, memory-driven sizing,
//!   parallel-startup calibration and AIMD adaptation.

pub mod exec;
pub mod fork;
pub mod memory;
pub mod pool;
pub mod spawner;

pub use pool::{AcquireError, Pool, PoolSettings, PoolStatus, WorkerLease};
pub use spawner::{ExecRequest, ExecResult, ExecStatus, SpawnError, Spawner, Worker};

/// A random 128-bit hex string from the kernel.
pub(crate) fn nonce() -> String {
    let mut buf = [0u8; 16];
    // SAFETY: getrandom writes at most buf.len() bytes into buf.
    let n = unsafe { libc::getrandom(buf.as_mut_ptr().cast(), buf.len(), 0) };
    assert_eq!(n, buf.len() as isize, "getrandom failed");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}
