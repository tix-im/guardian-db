//! Alone in its own test binary: it keeps every core busy, which would starve
//! timing-sensitive tests running beside it.
#![cfg(feature = "vector-index")]

use guardian_db::relational::hnsw::{HnswIndexState, HnswOptions, VectorOpClass};

/// `hnsw_rs` 0.3.4 and 0.3.5 could deadlock when points that pick each other as
/// neighbours were inserted in parallel. Tight clusters and a small `m`
/// (many multi-layer points) make that likely on a many-core machine.
#[test]
fn build_bulk_does_not_deadlock() {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut rng = fastrand::Rng::with_seed(7);
        let mut coord = |scale: f32| (rng.f32() * 2.0 - 1.0) * scale;
        let options = HnswOptions {
            m: 2,
            ..HnswOptions::default()
        };
        for _ in 0..40 {
            let mut rows: Vec<(String, Vec<f32>)> = Vec::new();
            for cluster in 0..64 {
                let centre: Vec<f32> = (0..8).map(|_| coord(1.0)).collect();
                for i in 0..32 {
                    let v = centre.iter().map(|c| c + coord(1e-2)).collect();
                    rows.push((format!("{cluster}-{i}"), v));
                }
            }
            let state = HnswIndexState::build_bulk(
                VectorOpClass::L2,
                options,
                8,
                rows.iter().map(|(id, v)| (id.as_str(), 1, Some(v))),
            );
            if tx.send(state.live_count()).is_err() {
                return;
            }
        }
    });
    for round in 0..40 {
        let live = rx
            .recv_timeout(std::time::Duration::from_secs(60))
            .unwrap_or_else(|e| panic!("bulk build {round} did not finish: {e}"));
        assert_eq!(live, 64 * 32);
    }
}
