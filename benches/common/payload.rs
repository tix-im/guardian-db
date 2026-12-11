//! Deterministic data generators.

use serde_json::{Value, json};

/// Seeded, incompressible bytes.
pub fn bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut rng = fastrand::Rng::with_seed(seed);
    let mut out = vec![0u8; len];
    rng.fill(&mut out);
    out
}

/// Seeded bytes that compress well (repeated short phrases), for paths with
/// size-dependent compression.
pub fn compressible(seed: u64, len: usize) -> Vec<u8> {
    let phrase = format!("guardian-db-benchmark-{seed:016x}-");
    let mut out = Vec::with_capacity(len + phrase.len());
    while out.len() < len {
        out.extend_from_slice(phrase.as_bytes());
    }
    out.truncate(len);
    out
}

/// Seeded ASCII text of exactly `len` bytes.
pub fn text(seed: u64, len: usize) -> String {
    let mut rng = fastrand::Rng::with_seed(seed);
    (0..len).map(|_| rng.alphanumeric()).collect()
}

/// Fixed-width record key.
///
/// The width is not cosmetic. iroh-docs treats keys as paths: writing or deleting a
/// key removes older entries whose key has it as a prefix. With variable-width keys
/// (`k1`, `k10`) a write to one record would silently delete others and the benchmark
/// would measure a shrinking dataset.
pub fn key(index: u64) -> String {
    format!("k{index:019}")
}

/// A JSON document of roughly `payload_bytes` bytes with a fixed-width `_id`.
///
/// `tenant` has 100 distinct values and `bucket` has 2, so equality filters on them
/// select about 1% and 50% of a collection.
pub fn document(index: u64, payload_bytes: usize) -> Value {
    json!({
        "_id": key(index),
        "tenant": format!("tenant-{:03}", index % 100),
        "bucket": index % 2,
        "counter": index,
        "payload": text(index, payload_bytes),
    })
}

/// Human-readable size label for benchmark ids (`64B`, `1KiB`, `1MiB`).
pub fn size_label(bytes: usize) -> String {
    const KI: usize = 1024;
    const MI: usize = 1024 * 1024;
    if bytes >= MI && bytes.is_multiple_of(MI) {
        format!("{}MiB", bytes / MI)
    } else if bytes >= KI && bytes.is_multiple_of(KI) {
        format!("{}KiB", bytes / KI)
    } else {
        format!("{bytes}B")
    }
}

/// Zipfian generator over `0..items` (rank 0 is the hottest), after Gray et al.,
/// "Quickly Generating Billion-Record Synthetic Databases" — the generator YCSB uses.
#[derive(Debug, Clone)]
pub struct Zipf {
    items: u64,
    theta: f64,
    zeta_n: f64,
    alpha: f64,
    eta: f64,
}

impl Zipf {
    /// `theta` is the skew; YCSB's default is `0.99`.
    pub fn new(items: u64, theta: f64) -> Self {
        assert!(items > 0, "zipf needs at least one item");
        assert!(theta > 0.0 && theta < 1.0, "zipf theta must be in (0, 1)");
        let zeta = |n: u64| (1..=n).map(|i| 1.0 / (i as f64).powf(theta)).sum::<f64>();
        let zeta_n = zeta(items);
        let zeta_2 = zeta(items.min(2));
        let alpha = 1.0 / (1.0 - theta);
        let eta = (1.0 - (2.0 / items as f64).powf(1.0 - theta)) / (1.0 - zeta_2 / zeta_n);
        Self {
            items,
            theta,
            zeta_n,
            alpha,
            eta,
        }
    }

    pub fn sample(&self, rng: &mut fastrand::Rng) -> u64 {
        let u = rng.f64();
        let uz = u * self.zeta_n;
        if uz < 1.0 {
            return 0;
        }
        if uz < 1.0 + 0.5f64.powf(self.theta) {
            return 1.min(self.items - 1);
        }
        let rank = (self.items as f64 * (self.eta * u - self.eta + 1.0).powf(self.alpha)) as u64;
        rank.min(self.items - 1)
    }
}
