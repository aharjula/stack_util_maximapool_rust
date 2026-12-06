// SPDX-License-Identifier: GPL-3.0-or-later
//! What the pool needs from a way of starting Maxima processes.

use std::future::Future;
use std::time::Duration;

/// One evaluation.
#[derive(Debug, Clone)]
pub struct ExecRequest {
    /// Maxima code, as received from STACK.
    pub input: String,
    /// Execution time limit (the request's `timeout`, already capped).
    pub timeout: Duration,
    /// `URL_BASE` to set first, unless STACK sent the `!ploturl!` placeholder.
    pub url_base: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecStatus {
    Completed,
    /// The time limit passed; the output is partial (HTTP 416).
    TimedOut,
    /// The worker hit its memory limit (HTTP 500 "memory limit").
    MemoryLimit,
    /// Something else went wrong (HTTP 500).
    Failed(String),
}

#[derive(Debug, Clone)]
pub struct ExecResult {
    pub status: ExecStatus,
    pub output: String,
    /// Files the evaluation wrote to its output directory (plots), by path
    /// relative to that directory.
    pub files: Vec<(String, Vec<u8>)>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct SpawnError(pub String);

/// Starts ready-to-use workers from an image.
pub trait Spawner: Send + Sync + 'static {
    /// What a worker is started from (for the exec spawner, a manifest).
    type Image: Send + Sync + 'static;
    type Worker: Worker;

    /// Starts a worker and waits until it is ready for a request.
    fn spawn(
        &self,
        endpoint: &str,
        image: &Self::Image,
    ) -> impl Future<Output = Result<Self::Worker, SpawnError>> + Send;

    /// Memory (PSS, bytes) that an image holds by itself, apart from its
    /// workers: for the fork spawner, the mother process. The pool counts
    /// it as pooled memory, like a ready worker.
    fn image_memory(&self, image: &Self::Image) -> u64 {
        let _ = image;
        0
    }
}

/// A ready, single-use Maxima process. Dropping it kills it and cleans up.
pub trait Worker: Send + 'static {
    /// Runs one request; the worker is used up afterwards.
    fn execute(self, req: ExecRequest) -> impl Future<Output = ExecResult> + Send;

    /// Current memory footprint (PSS) in bytes, if it can be measured.
    fn memory_bytes(&self) -> Option<u64>;
}
