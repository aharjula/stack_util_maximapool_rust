// SPDX-License-Identifier: GPL-3.0-or-later
//! Request counters and histograms, and their Prometheus text exposition at
//! `GET /metrics`.
//!
//! Per endpoint, every evaluation request is counted by its [`Outcome`]:
//! `ok`, `timeout` (`416`), `memory_limit`, `error`, `unavailable` (the image
//! failed to build), `queue_timeout` (`503`), `bad_request` and
//! `unauthorized`. Four histograms record how long requests waited for a
//! worker, how long the evaluation took, how large the request bodies were
//! and how large the responses were (the output, or the zip with the output
//! and plots). Each endpoint's status page shows the same counts, with the
//! mean, the largest value and percentiles of each histogram
//! ([`EndpointMetrics::summary`]). The pool's own state (ready,
//! starting and in-use workers, targets, memory, the parallel startup limit)
//! is read from [`mp_pool::Pool::status`] when the metrics are scraped, as
//! are build information and the active isolation layers. Health checks are
//! counted separately from requests.
//!
//! Worker startups are kept by the pool ([`mp_pool::Pool::startup_histograms`])
//! and shown as `maximapool_worker_startup_seconds`, labelled with how many
//! startups were running when each began (`parallel`, itself included, 8
//! meaning 8 or more). Next to them: each endpoint's startup baseline, the
//! calibrated parallel startup limit, how often its adaptation cut or raised
//! the limit, the CPU count and the load average. Together they show whether
//! startups are slower because many start at once or because the machine is
//! busy with evaluations.
//! Nothing here records inputs or outputs.

use mp_pool::PoolStatus;
pub use mp_pool::histogram::{Histogram, Unit};
use std::collections::BTreeMap;
use std::fmt::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// How a request ended, as counted in `maximapool_requests_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Outcome {
    Ok,
    Timeout,
    MemoryLimit,
    Error,
    Unavailable,
    QueueTimeout,
    BadRequest,
    Unauthorized,
}

impl Outcome {
    pub const ALL: [Outcome; 8] = [
        Outcome::Ok,
        Outcome::Timeout,
        Outcome::MemoryLimit,
        Outcome::Error,
        Outcome::Unavailable,
        Outcome::QueueTimeout,
        Outcome::BadRequest,
        Outcome::Unauthorized,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::Timeout => "timeout",
            Outcome::MemoryLimit => "memory_limit",
            Outcome::Error => "error",
            Outcome::Unavailable => "unavailable",
            Outcome::QueueTimeout => "queue_timeout",
            Outcome::BadRequest => "bad_request",
            Outcome::Unauthorized => "unauthorized",
        }
    }
}

/// The counters and histograms of one endpoint.
pub struct EndpointMetrics {
    outcomes: [AtomicU64; Outcome::ALL.len()],
    /// Time from request to holding a worker.
    pub queue_wait: Histogram,
    /// Evaluation time in a worker.
    pub execution: Histogram,
    /// Size of evaluation request bodies that were read.
    pub request_size: Histogram,
    /// Size of the response bodies of evaluations (output, or the zip with
    /// output and plots).
    pub response_size: Histogram,
    pub health_ok: AtomicU64,
    pub health_failed: AtomicU64,
}

impl Default for EndpointMetrics {
    fn default() -> Self {
        EndpointMetrics {
            outcomes: Default::default(),
            queue_wait: Histogram::new(Unit::Seconds),
            execution: Histogram::new(Unit::Seconds),
            request_size: Histogram::new(Unit::Bytes),
            response_size: Histogram::new(Unit::Bytes),
            health_ok: AtomicU64::new(0),
            health_failed: AtomicU64::new(0),
        }
    }
}

impl EndpointMetrics {
    pub fn count(&self, o: Outcome) {
        let i = Outcome::ALL.iter().position(|x| *x == o).expect("listed");
        self.outcomes[i].fetch_add(1, Ordering::Relaxed);
    }

    /// For the endpoint's status page: requests by outcome, health checks,
    /// and a summary of each histogram.
    pub fn summary(&self) -> serde_json::Value {
        let outcomes: serde_json::Map<String, serde_json::Value> = Outcome::ALL
            .iter()
            .zip(&self.outcomes)
            .map(|(o, c)| (o.label().to_string(), c.load(Ordering::Relaxed).into()))
            .collect();
        serde_json::json!({
            "outcomes": outcomes,
            "health_checks": {
                "ok": self.health_ok.load(Ordering::Relaxed),
                "failed": self.health_failed.load(Ordering::Relaxed),
            },
            "queue_wait": self.queue_wait.summary(),
            "execution": self.execution.summary(),
            "request_size": self.request_size.summary(),
            "response_size": self.response_size.summary(),
        })
    }
}

#[derive(Default)]
pub struct Metrics {
    endpoints: Mutex<BTreeMap<String, Arc<EndpointMetrics>>>,
}

impl Metrics {
    pub fn endpoint(&self, name: &str) -> Arc<EndpointMetrics> {
        self.endpoints
            .lock()
            .expect("metrics lock")
            .entry(name.to_string())
            .or_default()
            .clone()
    }

    /// Prometheus text format.
    pub fn render(
        &self,
        pool: &PoolStatus,
        startups: &[(String, Arc<Vec<Histogram>>)],
        layers: &[(&'static str, bool)],
    ) -> String {
        let mut o = String::new();
        let eps: Vec<(String, Arc<EndpointMetrics>)> = self
            .endpoints
            .lock()
            .expect("metrics lock")
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        let _ = writeln!(
            o,
            "# HELP maximapool_info Server version.\n# TYPE maximapool_info gauge"
        );
        let _ = writeln!(
            o,
            "maximapool_info{{version=\"{}\"}} 1",
            env!("CARGO_PKG_VERSION")
        );

        header(
            &mut o,
            "maximapool_requests_total",
            "counter",
            "Evaluation requests by outcome.",
        );
        for (name, m) in &eps {
            for (i, out) in Outcome::ALL.iter().enumerate() {
                let _ = writeln!(
                    o,
                    "maximapool_requests_total{{endpoint=\"{}\",outcome=\"{}\"}} {}",
                    esc(name),
                    out.label(),
                    m.outcomes[i].load(Ordering::Relaxed)
                );
            }
        }
        header(
            &mut o,
            "maximapool_health_checks_total",
            "counter",
            "?health=1 checks by result.",
        );
        for (name, m) in &eps {
            for (r, v) in [("ok", &m.health_ok), ("failed", &m.health_failed)] {
                let _ = writeln!(
                    o,
                    "maximapool_health_checks_total{{endpoint=\"{}\",result=\"{r}\"}} {}",
                    esc(name),
                    v.load(Ordering::Relaxed)
                );
            }
        }
        header(
            &mut o,
            "maximapool_queue_wait_seconds",
            "histogram",
            "Time from request to holding a worker.",
        );
        for (name, m) in &eps {
            m.queue_wait.render(
                &mut o,
                "maximapool_queue_wait_seconds",
                &format!("endpoint=\"{}\"", esc(name)),
            );
        }
        header(
            &mut o,
            "maximapool_execution_seconds",
            "histogram",
            "Evaluation time in a worker.",
        );
        for (name, m) in &eps {
            m.execution.render(
                &mut o,
                "maximapool_execution_seconds",
                &format!("endpoint=\"{}\"", esc(name)),
            );
        }
        header(
            &mut o,
            "maximapool_request_size_bytes",
            "histogram",
            "Size of evaluation request bodies.",
        );
        for (name, m) in &eps {
            m.request_size.render(
                &mut o,
                "maximapool_request_size_bytes",
                &format!("endpoint=\"{}\"", esc(name)),
            );
        }
        header(
            &mut o,
            "maximapool_response_size_bytes",
            "histogram",
            "Size of evaluation response bodies (the output, or the zip with plots).",
        );
        for (name, m) in &eps {
            m.response_size.render(
                &mut o,
                "maximapool_response_size_bytes",
                &format!("endpoint=\"{}\"", esc(name)),
            );
        }

        type Field = fn(&mp_pool::pool::EndpointStatus) -> f64;
        let gauges: [(&str, &str, &str, Field); 12] = [
            (
                "maximapool_endpoint_ready",
                "gauge",
                "1 if the endpoint has a ready image.",
                |e| f64::from(u8::from(e.state == "ready")),
            ),
            ("maximapool_workers_ready", "gauge", "Ready workers.", |e| {
                f64::from(e.ready)
            }),
            (
                "maximapool_workers_starting",
                "gauge",
                "Workers starting.",
                |e| f64::from(e.starting),
            ),
            (
                "maximapool_workers_in_use",
                "gauge",
                "Workers evaluating a request.",
                |e| f64::from(e.in_use),
            ),
            (
                "maximapool_requests_waiting",
                "gauge",
                "Requests waiting for a worker.",
                |e| f64::from(e.waiting),
            ),
            (
                "maximapool_pool_target",
                "gauge",
                "Wanted ready workers.",
                |e| f64::from(e.target),
            ),
            (
                "maximapool_pool_allowed",
                "gauge",
                "Ready workers the memory budget allows.",
                |e| f64::from(e.allowed),
            ),
            (
                "maximapool_request_rate",
                "gauge",
                "Requests per second (30 s average).",
                |e| e.requests_per_second,
            ),
            (
                "maximapool_startup_seconds",
                "gauge",
                "Worker startup time (moving average).",
                |e| e.startup_seconds.unwrap_or(f64::NAN),
            ),
            (
                "maximapool_startup_baseline_seconds",
                "gauge",
                "The startup time slowdowns are measured against (median of the first startups).",
                |e| e.startup_baseline_seconds.unwrap_or(f64::NAN),
            ),
            (
                "maximapool_worker_memory_bytes",
                "gauge",
                "Estimated memory (PSS) per worker.",
                |e| e.worker_memory.map(|m| m as f64).unwrap_or(f64::NAN),
            ),
            (
                "maximapool_workers_spawned_total",
                "counter",
                "Workers started.",
                |e| e.spawned as f64,
            ),
        ];
        for (name, kind, help, f) in gauges {
            header(&mut o, name, kind, help);
            for e in &pool.endpoints {
                let _ = writeln!(o, "{name}{{endpoint=\"{}\"}} {}", esc(&e.name), num(f(e)));
            }
        }
        header(
            &mut o,
            "maximapool_worker_startup_seconds",
            "histogram",
            "Worker startup times, by how many startups were running when it began \
             (itself included; 8 means 8 or more). Calibration startups are left out.",
        );
        for (name, hs) in startups {
            for (i, h) in hs.iter().enumerate() {
                if h.count() == 0 {
                    continue;
                }
                h.render(
                    &mut o,
                    "maximapool_worker_startup_seconds",
                    &format!("endpoint=\"{}\",parallel=\"{}\"", esc(name), i + 1),
                );
            }
        }
        header(
            &mut o,
            "maximapool_parallel_startup_limit_changes_total",
            "counter",
            "Changes of the parallel startup limit by its adaptation.",
        );
        let _ = writeln!(
            o,
            "maximapool_parallel_startup_limit_changes_total{{direction=\"down\"}} {}",
            pool.limit_cuts
        );
        let _ = writeln!(
            o,
            "maximapool_parallel_startup_limit_changes_total{{direction=\"up\"}} {}",
            pool.limit_raises
        );
        let load = load_average();
        let globals = [
            (
                "maximapool_parallel_startup_limit",
                "Parallel worker startups allowed.",
                f64::from(pool.parallel_limit),
            ),
            (
                "maximapool_parallel_startup_limit_calibrated",
                "The parallel startup limit calibration found; the limit adapts from it.",
                pool.calibrated_limit.map(f64::from).unwrap_or(f64::NAN),
            ),
            (
                "maximapool_load_average_1m",
                "The system's load average over one minute.",
                load.0,
            ),
            (
                "maximapool_load_average_5m",
                "The system's load average over five minutes.",
                load.1,
            ),
            (
                "maximapool_cpus",
                "CPUs available to the server.",
                std::thread::available_parallelism()
                    .map(|n| n.get() as f64)
                    .unwrap_or(f64::NAN),
            ),
            (
                "maximapool_calibrating",
                "1 while the startup limit is being calibrated.",
                f64::from(u8::from(pool.calibrating)),
            ),
            (
                "maximapool_available_memory_bytes",
                "Memory available for workers.",
                pool.available_memory as f64,
            ),
            (
                "maximapool_pooled_memory_bytes",
                "Memory held by ready and starting workers.",
                pool.pooled_memory as f64,
            ),
            (
                "maximapool_pooled_memory_budget_bytes",
                "Memory ready and starting workers may hold.",
                pool.pooled_budget as f64,
            ),
            (
                "maximapool_floors_unmet",
                "1 if the memory budget cannot hold every floor.",
                f64::from(u8::from(pool.floors_unmet)),
            ),
        ];
        for (name, help, v) in globals {
            header(&mut o, name, "gauge", help);
            let _ = writeln!(o, "{name} {}", num(v));
        }
        header(
            &mut o,
            "maximapool_isolation_layer",
            "gauge",
            "1 for each active isolation layer.",
        );
        for (layer, on) in layers {
            let _ = writeln!(
                o,
                "maximapool_isolation_layer{{layer=\"{layer}\"}} {}",
                u8::from(*on)
            );
        }
        o
    }
}

/// The 1 and 5 minute load averages, NaN where `/proc/loadavg` cannot be read.
fn load_average() -> (f64, f64) {
    let text = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
    let mut f = text
        .split_whitespace()
        .map(|v| v.parse::<f64>().unwrap_or(f64::NAN));
    (f.next().unwrap_or(f64::NAN), f.next().unwrap_or(f64::NAN))
}

fn header(o: &mut String, name: &str, kind: &str, help: &str) {
    let _ = writeln!(o, "# HELP {name} {help}\n# TYPE {name} {kind}");
}

fn num(v: f64) -> String {
    if v.is_nan() {
        "NaN".into()
    } else {
        format!("{v}")
    }
}

fn esc(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}
