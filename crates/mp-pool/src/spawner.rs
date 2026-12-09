// SPDX-License-Identifier: GPL-3.0-or-later
//! What the pool needs from a way of starting Maxima processes.
//!
//! A [`Spawner`] turns an endpoint's image into ready [`Worker`]s. *Ready*
//! means the process has finished starting, has run STACK's per-process setup
//! and is waiting for input, so that a request only pays for its own
//! evaluation. A [`Worker`] is single-use: [`Worker::execute`] consumes it,
//! and dropping a worker, used or not, must kill all of its processes and
//! release everything it held. The pool relies on that for its guarantee that
//! no request sees what an earlier one left behind.
//!
//! The request and its result are plain data: an [`ExecRequest`] holds the
//! Maxima input, the time limit and the optional plot URL base; an
//! [`ExecResult`] holds the outcome ([`ExecStatus`]), the output text and any
//! files the evaluation left in the worker's output directory.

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

/// How an evaluation ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecStatus {
    /// The output ended with the completion marker, or Maxima exited.
    Completed,
    /// The time limit passed; the output is partial (HTTP 416).
    TimedOut,
    /// The worker hit its memory limit (HTTP 500 "memory limit").
    MemoryLimit,
    /// Something else went wrong (HTTP 500).
    Failed(String),
}

/// The outcome of one evaluation.
#[derive(Debug, Clone)]
pub struct ExecResult {
    /// How it ended.
    pub status: ExecStatus,
    /// What Maxima printed, up to the completion marker (on a timeout, up
    /// to where it was stopped).
    pub output: String,
    /// Files the evaluation wrote to its output directory (plots), by path
    /// relative to that directory.
    pub files: Vec<(String, Vec<u8>)>,
}

/// A worker could not be started; the message says why.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct SpawnError(pub String);

/// Starts ready-to-use workers from an image.
pub trait Spawner: Send + Sync + 'static {
    /// What a worker is started from (for the exec spawner, a manifest).
    type Image: Send + Sync + 'static;
    /// What [`Spawner::spawn`] returns.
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

    /// CPU time an image's own process has used, apart from its workers:
    /// for the fork spawner, the mother's time on a CPU and waiting for one
    /// since it started.
    fn image_cpu(&self, image: &Self::Image) -> Option<(Duration, Duration)> {
        let _ = image;
        None
    }

    /// Called by the pool regularly (every controller tick) for each ready
    /// image, with the calibrated parallel startup limit (1 while not yet
    /// calibrated). The fork spawner adds or retires mothers here.
    fn tend(&self, image: &Self::Image, parallel_limit: u32) {
        let _ = (image, parallel_limit);
    }

    /// For the fork spawner: how many mothers the image has, and the share
    /// of the last few seconds they spent forking (0 to 1).
    fn image_mothers(&self, image: &Self::Image) -> Option<(u32, f64)> {
        let _ = image;
        None
    }

    /// Where startups spent their time, by step, if the spawner times them.
    fn startup_phases(&self) -> Vec<(&'static str, &crate::histogram::Histogram)> {
        Vec::new()
    }
}

/// A ready, single-use Maxima process. Dropping it kills it and cleans up.
pub trait Worker: Send + 'static {
    /// Runs one request; the worker is used up afterwards.
    fn execute(self, req: ExecRequest) -> impl Future<Output = ExecResult> + Send;

    /// Current memory footprint (PSS) in bytes, if it can be measured.
    fn memory_bytes(&self) -> Option<u64>;
}
