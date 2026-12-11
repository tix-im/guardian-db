//! Latency histograms.

use crate::envelope::{Metric, measure};
use hdrhistogram::Histogram;
use serde_json::{Value, json};
use std::time::Duration;

/// Nanosecond histogram with 0.1% resolution that grows with the largest value seen.
#[derive(Debug, Clone)]
pub struct LatencyHist(Histogram<u64>);

impl Default for LatencyHist {
    fn default() -> Self {
        Self(Histogram::new(3).expect("3 significant digits is a valid precision"))
    }
}

impl LatencyHist {
    pub fn record(&mut self, latency: Duration) {
        self.record_ns(u64::try_from(latency.as_nanos()).unwrap_or(u64::MAX));
    }

    pub fn record_ns(&mut self, ns: u64) {
        // Zero is not representable on a logarithmic scale, and no operation takes hours:
        // the upper clamp only bounds memory against a corrupt timestamp.
        const MAX_NS: u64 = 24 * 3600 * 1_000_000_000;
        self.0
            .record(ns.clamp(1, MAX_NS))
            .expect("auto-resizing histogram accepts any value in range");
    }

    pub fn merge(&mut self, other: &Self) {
        self.0
            .add(&other.0)
            .expect("auto-resizing histograms with equal precision merge");
    }

    pub fn len(&self) -> u64 {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn mean_ns(&self) -> f64 {
        self.0.mean()
    }

    pub fn quantile_ns(&self, quantile: f64) -> u64 {
        self.0.value_at_quantile(quantile)
    }

    pub fn max_ns(&self) -> u64 {
        self.0.max()
    }

    /// Mean, percentiles and maximum as measures; nothing if the histogram is empty.
    ///
    /// No confidence bounds: consecutive operations of one run are correlated, so an
    /// interval computed from them would be far narrower than the run-to-run spread and
    /// would make `compare` trust noise.
    pub fn metrics(&self) -> Vec<(&'static str, Metric)> {
        if self.is_empty() {
            return Vec::new();
        }
        [
            (measure::LATENCY, self.mean_ns()),
            (measure::LATENCY_P50, self.quantile_ns(0.50) as f64),
            (measure::LATENCY_P95, self.quantile_ns(0.95) as f64),
            (measure::LATENCY_P99, self.quantile_ns(0.99) as f64),
            (measure::LATENCY_P999, self.quantile_ns(0.999) as f64),
            (measure::LATENCY_MAX, self.max_ns() as f64),
        ]
        .into_iter()
        .map(|(name, value)| (name, Metric::new(value)))
        .collect()
    }

    /// Summary numbers plus the distribution, re-bucketed to 1% resolution to keep
    /// results small. `buckets` holds `[value_ns, count]` pairs.
    pub fn to_json(&self) -> Value {
        if self.is_empty() {
            return json!({ "count": 0 });
        }
        let mut coarse = Histogram::<u64>::new(2).expect("valid precision");
        for bucket in self.0.iter_recorded() {
            coarse
                .record_n(
                    bucket.value_iterated_to().max(1),
                    bucket.count_since_last_iteration(),
                )
                .expect("auto-resizing histogram");
        }
        json!({
            "count": self.len(),
            "mean_ns": self.mean_ns(),
            "stdev_ns": self.0.stdev(),
            "min_ns": self.0.min(),
            "p50_ns": self.quantile_ns(0.50),
            "p90_ns": self.quantile_ns(0.90),
            "p95_ns": self.quantile_ns(0.95),
            "p99_ns": self.quantile_ns(0.99),
            "p999_ns": self.quantile_ns(0.999),
            "max_ns": self.max_ns(),
            "buckets": coarse
                .iter_recorded()
                .map(|b| json!([b.value_iterated_to(), b.count_since_last_iteration()]))
                .collect::<Vec<_>>(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_and_merge() {
        let (mut low, mut high) = (LatencyHist::default(), LatencyHist::default());
        for i in 1..=500u64 {
            low.record_ns(i * 1000);
            high.record_ns((i + 500) * 1000);
        }
        low.merge(&high);
        assert_eq!(low.len(), 1000);
        let near = |value: u64, expected: f64| {
            assert!(
                (value as f64 / expected - 1.0).abs() < 0.002,
                "{value} != {expected}"
            );
        };
        near(low.quantile_ns(0.5), 500_000.0);
        near(low.quantile_ns(0.99), 990_000.0);
        near(low.max_ns(), 1_000_000.0);
        near(low.mean_ns() as u64, 500_500.0);
    }

    #[test]
    fn json_keeps_every_count() {
        let mut hist = LatencyHist::default();
        for i in 0..10_000u64 {
            hist.record_ns(i * i);
        }
        let json = hist.to_json();
        let total: u64 = json["buckets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b[1].as_u64().unwrap())
            .sum();
        assert_eq!(total, 10_000);
        assert_eq!(LatencyHist::default().to_json(), json!({ "count": 0 }));
    }

    #[test]
    fn extreme_values_do_not_panic() {
        let mut hist = LatencyHist::default();
        hist.record_ns(0);
        hist.record_ns(u64::MAX);
        hist.record(Duration::MAX);
        assert_eq!(hist.len(), 3);
    }
}
