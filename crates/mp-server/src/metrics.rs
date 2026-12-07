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

/// Upper bounds of the time buckets, in microseconds (5 ms to 2 min).
const TIME_BOUNDS_US: [u64; 14] = [
    5_000,
    10_000,
    25_000,
    50_000,
    100_000,
    250_000,
    500_000,
    1_000_000,
    2_500_000,
    5_000_000,
    10_000_000,
    30_000_000,
    60_000_000,
    120_000_000,
];

/// Upper bounds of the size buckets, in bytes (256 B to 32 MiB).
const SIZE_BOUNDS: [u64; 17] = [
    256,
    1 << 10,
    2 << 10,
    4 << 10,
    8 << 10,
    16 << 10,
    32 << 10,
    64 << 10,
    128 << 10,
    256 << 10,
    512 << 10,
    1 << 20,
    2 << 20,
    4 << 20,
    8 << 20,
    16 << 20,
    32 << 20,
];

/// What a [`Histogram`] measures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    /// Durations, kept in microseconds and shown in seconds.
    Seconds,
    /// Sizes in bytes.
    Bytes,
}

impl Unit {
    fn bounds(self) -> &'static [u64] {
        match self {
            Unit::Seconds => &TIME_BOUNDS_US,
            Unit::Bytes => &SIZE_BOUNDS,
        }
    }

    /// From the kept value to the shown one.
    fn show(self, v: u64) -> f64 {
        match self {
            Unit::Seconds => v as f64 / 1e6,
            Unit::Bytes => v as f64,
        }
    }

    /// A value for JSON: whole bytes, seconds to the microsecond.
    fn json(self, v: f64) -> serde_json::Value {
        match self {
            Unit::Seconds => serde_json::json!((v * 1e6).round() / 1e6),
            Unit::Bytes => serde_json::json!(v.round() as u64),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Unit::Seconds => "seconds",
            Unit::Bytes => "bytes",
        }
    }
}

/// A Prometheus histogram with fixed buckets, plus the largest value seen.
pub struct Histogram {
    unit: Unit,
    /// Non-cumulative: `counts[i]` holds the values in bucket `i`, the last
    /// one those above every bound.
    counts: Vec<AtomicU64>,
    count: AtomicU64,
    sum: AtomicU64,
    max: AtomicU64,
}

impl Histogram {
    pub fn new(unit: Unit) -> Self {
        Histogram {
            unit,
            counts: (0..=unit.bounds().len())
                .map(|_| AtomicU64::new(0))
                .collect(),
            count: AtomicU64::new(0),
            sum: AtomicU64::new(0),
            max: AtomicU64::new(0),
        }
    }

    /// Records a duration (for a [`Unit::Seconds`] histogram).
    pub fn observe(&self, d: Duration) {
        self.observe_value(u64::try_from(d.as_micros()).unwrap_or(u64::MAX));
    }

    /// Records a value in the histogram's own unit (microseconds or bytes).
    pub fn observe_value(&self, v: u64) {
        let i = self.unit.bounds().partition_point(|b| *b < v);
        self.counts[i].fetch_add(1, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
        self.sum.fetch_add(v, Ordering::Relaxed);
        self.max.fetch_max(v, Ordering::Relaxed);
    }

    fn render(&self, out: &mut String, name: &str, labels: &str) {
        let mut cumulative = 0;
        for (i, b) in self.unit.bounds().iter().enumerate() {
            cumulative += self.counts[i].load(Ordering::Relaxed);
            let _ = writeln!(
                out,
                "{name}_bucket{{{labels},le=\"{}\"}} {cumulative}",
                self.unit.show(*b)
            );
        }
        let count = self.count.load(Ordering::Relaxed);
        let _ = writeln!(out, "{name}_bucket{{{labels},le=\"+Inf\"}} {count}");
        let _ = writeln!(
            out,
            "{name}_sum{{{labels}}} {}",
            self.unit.show(self.sum.load(Ordering::Relaxed))
        );
        let _ = writeln!(out, "{name}_count{{{labels}}} {count}");
    }

    /// For the status pages: count, mean, largest, the median and the 90th
    /// and 99th percentiles (each the upper bound of the bucket it falls in,
    /// `null` above the last bound), and the non-empty buckets, in the
    /// histogram's unit.
    pub fn summary(&self) -> serde_json::Value {
        let unit = self.unit;
        let bounds = unit.bounds();
        let counts: Vec<u64> = self
            .counts
            .iter()
            .map(|c| c.load(Ordering::Relaxed))
            .collect();
        let count: u64 = counts.iter().sum();
        let percentile = |q: f64| -> Option<serde_json::Value> {
            if count == 0 {
                return None;
            }
            let rank = (q * count as f64).ceil().max(1.0) as u64;
            let mut seen = 0;
            for (i, c) in counts.iter().enumerate() {
                seen += c;
                if seen >= rank {
                    return bounds.get(i).map(|b| unit.json(unit.show(*b)));
                }
            }
            None
        };
        let buckets: Vec<serde_json::Value> = counts
            .iter()
            .enumerate()
            .filter(|(_, c)| **c > 0)
            .map(|(i, c)| match bounds.get(i) {
                Some(b) => serde_json::json!({"up_to": unit.json(unit.show(*b)), "count": c}),
                None => serde_json::json!({"up_to": null, "count": c}),
            })
            .collect();
        let sum = self.sum.load(Ordering::Relaxed);
        serde_json::json!({
            "unit": unit.name(),
            "count": count,
            "mean": (count > 0).then(|| unit.json(unit.show(sum) / count as f64)),
            "max": (count > 0).then(|| unit.json(unit.show(self.max.load(Ordering::Relaxed)))),
            "p50": percentile(0.5),
            "p90": percentile(0.9),
            "p99": percentile(0.99),
            "buckets": buckets,
        })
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summaries_and_buckets() {
        let h = Histogram::new(Unit::Bytes);
        assert_eq!(h.summary()["count"], 0);
        assert!(h.summary()["p50"].is_null());
        // 90 small, 9 of 3 kB, one beyond every bound.
        for _ in 0..90 {
            h.observe_value(100);
        }
        for _ in 0..9 {
            h.observe_value(3_000);
        }
        h.observe_value(100 << 20);
        let s = h.summary();
        assert_eq!(s["count"], 100);
        assert_eq!(s["p50"], 256);
        assert_eq!(s["p90"], 256);
        assert_eq!(s["p99"], 4096);
        assert_eq!(s["max"], 100u64 << 20);
        assert_eq!(
            s["mean"],
            (90 * 100 + 9 * 3_000 + (100u64 << 20) + 50) / 100
        );
        assert_eq!(s["buckets"].as_array().unwrap().len(), 3);
        assert!(s["buckets"][2]["up_to"].is_null());
        // A value equal to a bound counts in that bucket.
        let mut out = String::new();
        h.render(&mut out, "x", "e=\"a\"");
        assert!(out.contains("x_bucket{e=\"a\",le=\"256\"} 90"), "{out}");
        assert!(out.contains("x_bucket{e=\"a\",le=\"4096\"} 99"), "{out}");
        assert!(out.contains("x_bucket{e=\"a\",le=\"+Inf\"} 100"), "{out}");

        let t = Histogram::new(Unit::Seconds);
        t.observe(Duration::from_millis(5));
        t.observe(Duration::from_millis(700));
        let mut out = String::new();
        t.render(&mut out, "t", "e=\"a\"");
        assert!(out.contains("t_bucket{e=\"a\",le=\"0.005\"} 1"), "{out}");
        assert!(out.contains("t_bucket{e=\"a\",le=\"1\"} 2"), "{out}");
        assert!(out.contains("t_sum{e=\"a\"} 0.705"), "{out}");
        assert_eq!(t.summary()["p50"], 0.005);
        assert_eq!(t.summary()["p90"], 1.0);
    }
}
