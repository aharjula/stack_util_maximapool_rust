// SPDX-License-Identifier: GPL-3.0-or-later
//! Histograms with fixed buckets, lock-free to record into, for the metrics
//! of requests (in `mp-server`) and of worker startups (kept by the pool).
//! Besides the Prometheus text format, a histogram gives a summary for the
//! status pages: count, mean, largest value and percentiles.

use std::fmt::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Upper bounds of the time buckets, in microseconds (0.25 ms to 2 min).
/// A request that finds a ready worker waits well under a millisecond.
const TIME_BOUNDS_US: [u64; 19] = [
    250,
    500,
    1_000,
    2_000,
    3_000,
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

/// Upper bounds of the worker startup buckets, in microseconds (0.25 ms
/// to 30 s): fine below a tenth of a second, where forked workers start.
/// On a fast machine, most steps of a forked startup take 0.5–4 ms.
const STARTUP_BOUNDS_US: [u64; 27] = [
    250, 500, 1_000, 2_000, 3_000, 5_000, 10_000, 15_000, 20_000, 25_000, 30_000, 40_000, 50_000,
    75_000, 100_000, 150_000, 200_000, 300_000, 500_000, 750_000, 1_000_000, 1_500_000, 2_000_000,
    3_000_000, 5_000_000, 10_000_000, 30_000_000,
];

/// What a [`Histogram`] measures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    /// Durations of requests, kept in microseconds and shown in seconds.
    Seconds,
    /// Worker startup times: like [`Unit::Seconds`], with finer buckets.
    StartupSeconds,
    /// Sizes in bytes.
    Bytes,
}

impl Unit {
    fn bounds(self) -> &'static [u64] {
        match self {
            Unit::Seconds => &TIME_BOUNDS_US,
            Unit::StartupSeconds => &STARTUP_BOUNDS_US,
            Unit::Bytes => &SIZE_BOUNDS,
        }
    }

    /// From the kept value to the shown one.
    fn show(self, v: u64) -> f64 {
        match self {
            Unit::Seconds | Unit::StartupSeconds => v as f64 / 1e6,
            Unit::Bytes => v as f64,
        }
    }

    /// A value for JSON: whole bytes, seconds to the microsecond.
    fn json(self, v: f64) -> serde_json::Value {
        match self {
            Unit::Seconds | Unit::StartupSeconds => serde_json::json!((v * 1e6).round() / 1e6),
            Unit::Bytes => serde_json::json!(v.round() as u64),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Unit::Seconds | Unit::StartupSeconds => "seconds",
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

    /// How many values were recorded.
    pub fn count(&self) -> u64 {
        self.count.load(Ordering::Relaxed)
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

    /// Writes the histogram in the Prometheus text format, as `name` with
    /// `labels` (`key="value"` pairs, without braces).
    pub fn render(&self, out: &mut String, name: &str, labels: &str) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_buckets_are_fine_below_a_tenth_of_a_second() {
        let h = Histogram::new(Unit::StartupSeconds);
        h.observe(Duration::from_millis(22));
        h.observe(Duration::from_millis(28));
        let mut out = String::new();
        h.render(&mut out, "s", "e=\"a\"");
        assert!(out.contains("s_bucket{e=\"a\",le=\"0.02\"} 0"), "{out}");
        assert!(out.contains("s_bucket{e=\"a\",le=\"0.025\"} 1"), "{out}");
        assert!(out.contains("s_bucket{e=\"a\",le=\"0.03\"} 2"), "{out}");
        assert_eq!(h.summary()["unit"], "seconds");
    }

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

        // Sub-millisecond steps of a forked startup.
        let f = Histogram::new(Unit::StartupSeconds);
        f.observe(Duration::from_micros(200));
        f.observe(Duration::from_micros(1_500));
        let mut out = String::new();
        f.render(&mut out, "f", "e=\"a\"");
        assert!(out.contains("f_bucket{e=\"a\",le=\"0.00025\"} 1"), "{out}");
        assert!(out.contains("f_bucket{e=\"a\",le=\"0.002\"} 2"), "{out}");
        assert!(out.contains("f_bucket{e=\"a\",le=\"0.003\"} 2"), "{out}");
    }
}
