// SPDX-License-Identifier: GPL-3.0-or-later
//! The process pool: starting sandboxed Maxima workers and deciding how many
//! each endpoint keeps ready.
//!
//! Starting Maxima and loading STACK's library takes seconds; starting a
//! saved image in which that is already done takes tens of milliseconds, and
//! forking one that is already running takes a few. Even that is too slow and
//! too variable to do while STACK waits, so workers are started ahead of
//! demand and wait, blocked on their standard input, until a request takes
//! one. Each worker serves exactly one request and is then destroyed.
//!
//! # Pieces
//!
//! * [`spawner`]: the [`Spawner`] and [`Worker`] traits that separate *how* a
//!   worker is started from *how many* are kept, plus the request and result
//!   types. The controller is generic over them, which lets its tests run
//!   with a fake spawner under simulated time.
//! * [`exec`]: the spawner the server uses. Every worker is either a fresh
//!   execution of the endpoint's saved image under the sandbox, or, for SBCL
//!   images with the fork spawner enabled, a child forked from a running copy
//!   of the image (a "mother").
//! * [`fork`]: the mother: starting it, the protocol with it, and the Lisp code
//!   it runs.
//! * [`pool`]: the controller: per-endpoint queues of ready workers and
//!   waiting requests, sizing by request rate and memory, eviction under
//!   memory pressure, and the limit on how many workers may start at once.
//! * [`memory`]: measuring available memory and what workers really use.
//!
//! # A worker's life
//!
//! 1. The controller decides that an endpoint needs another worker and calls
//!    [`Spawner::spawn`] with the endpoint's current image.
//! 2. The spawner creates a private directory with `work/` and `output/`
//!    below `tmp_dir`, starts the process confined to it, sends it STACK's
//!    per-process setup and waits until the process prints a random startup
//!    marker. The worker is now *ready* and joins the endpoint's queue.
//! 3. A request takes it ([`Pool::acquire`]) and calls [`Worker::execute`]:
//!    input in, output and plot files out, within the request's timeout.
//! 4. The worker is destroyed: every process of it is killed, its directory
//!    removed, its cgroup deleted and its user id released. Ready workers are
//!    also destroyed when they reach `ready_max_age`, when the endpoint's
//!    image changes, and under memory pressure.

pub mod exec;
pub mod fork;
pub mod histogram;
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
