// SPDX-License-Identifier: GPL-3.0-or-later
//! Request counters and histograms, and their Prometheus text exposition at
//! `GET /metrics`.
//!
//! Per endpoint, every evaluation request is counted by its [`Outcome`]:
//! `ok`, `timeout` (`416`), `memory_limit`, `error`, `unavailable` (the image
//! failed to build), `queue_timeout` (`503`), `bad_request` and
//! `unauthorized`. Two histograms record how long requests waited for a
//! worker and how long the evaluation took. The pool's own state (ready,
//! starting and in-use workers, targets, memory, the parallel startup limit)
//! is read from [`mp_pool::Pool::status`] when the metrics are scraped, as
//! are build information and the active isolation layers. Health checks are
//! counted separately from requests.
//! Nothing here records inputs or outputs.

use mp_pool::PoolStatus;
use std::collections::BTreeMap;
use std::fmt::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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

const BUCKETS: [f64; 14] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0,
];

#[derive(Default)]
pub struct Histogram {
    counts: [AtomicU64; BUCKETS.len()],
    count: AtomicU64,
    /// Sum in microseconds.
    sum_us: AtomicU64,
}

impl Histogram {
    pub fn observe(&self, d: Duration) {
        let s = d.as_secs_f64();
        for (i, b) in BUCKETS.iter().enumerate() {
            if s <= *b {
                self.counts[i].fetch_add(1, Ordering::Relaxed);
            }
        }
        self.count.fetch_add(1, Ordering::Relaxed);
        self.sum_us
            .fetch_add(d.as_micros() as u64, Ordering::Relaxed);
    }

    fn render(&self, out: &mut String, name: &str, labels: &str) {
        for (i, b) in BUCKETS.iter().enumerate() {
            let _ = writeln!(
                out,
                "{name}_bucket{{{labels},le=\"{b}\"}} {}",
                self.counts[i].load(Ordering::Relaxed)
            );
        }
        let count = self.count.load(Ordering::Relaxed);
        let _ = writeln!(out, "{name}_bucket{{{labels},le=\"+Inf\"}} {count}");
        let _ = writeln!(
            out,
            "{name}_sum{{{labels}}} {}",
            self.sum_us.load(Ordering::Relaxed) as f64 / 1e6
        );
        let _ = writeln!(out, "{name}_count{{{labels}}} {count}");
    }
}

#[derive(Default)]
pub struct EndpointMetrics {
    outcomes: [AtomicU64; Outcome::ALL.len()],
    pub queue_wait: Histogram,
    pub execution: Histogram,
    pub health_ok: AtomicU64,
    pub health_failed: AtomicU64,
}

impl EndpointMetrics {
    pub fn count(&self, o: Outcome) {
        let i = Outcome::ALL.iter().position(|x| *x == o).expect("listed");
        self.outcomes[i].fetch_add(1, Ordering::Relaxed);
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
    pub fn render(&self, pool: &PoolStatus, layers: &[(&'static str, bool)]) -> String {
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

        type Field = fn(&mp_pool::pool::EndpointStatus) -> f64;
        let gauges: [(&str, &str, &str, Field); 11] = [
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
        let globals = [
            (
                "maximapool_parallel_startup_limit",
                "Parallel worker startups allowed.",
                f64::from(pool.parallel_limit),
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
