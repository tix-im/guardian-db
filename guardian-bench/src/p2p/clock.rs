//! Relating the monotonic clocks of several machines.
//!
//! Wall clocks of benchmark machines are not synchronised well enough to time a message
//! that takes a millisecond. As in NTP, the driver asks a peer for its time and assumes
//! the answer was taken halfway between sending and receiving. The error is at most half
//! the round trip, so of each burst of probes only the fastest is kept. Bursts are
//! repeated during the run and the offset is interpolated between them, which absorbs the
//! constant drift between two quartz oscillators.

use std::sync::OnceLock;
use std::time::Instant;

/// Nanoseconds since the first call in this process.
pub fn now_ns() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

/// One exchange, with the driver's clock before and after and the peer's in between.
#[derive(Debug, Clone, Copy)]
pub struct Probe {
    pub sent_ns: u64,
    pub peer_ns: u64,
    pub received_ns: u64,
}

impl Probe {
    fn rtt_ns(&self) -> u64 {
        self.received_ns.saturating_sub(self.sent_ns)
    }

    /// What to add to the peer's clock to get the driver's.
    fn offset_ns(&self) -> f64 {
        (self.sent_ns as f64 + self.received_ns as f64) / 2.0 - self.peer_ns as f64
    }
}

/// The relation between one peer's clock and the driver's.
#[derive(Debug, Clone, Default)]
pub struct ClockTrack {
    /// Best probe of each burst: `(peer time, offset, rtt)`, ascending in peer time.
    points: Vec<(u64, f64, u64)>,
    /// The peer runs in the driver's process, so there is nothing to estimate.
    shared: bool,
}

impl ClockTrack {
    pub fn shared() -> Self {
        Self {
            points: Vec::new(),
            shared: true,
        }
    }

    pub fn add_burst(&mut self, probes: &[Probe]) {
        if let Some(best) = probes.iter().min_by_key(|p| p.rtt_ns()) {
            self.points
                .push((best.peer_ns, best.offset_ns(), best.rtt_ns()));
            self.points.sort_by_key(|(peer, ..)| *peer);
        }
    }

    /// Converts a timestamp of the peer to the driver's clock.
    pub fn to_driver_ns(&self, peer_ns: u64) -> f64 {
        peer_ns as f64 + self.offset_at(peer_ns)
    }

    fn offset_at(&self, peer_ns: u64) -> f64 {
        let next = self.points.partition_point(|(peer, ..)| *peer < peer_ns);
        match (
            next.checked_sub(1).map(|i| self.points[i]),
            self.points.get(next),
        ) {
            (Some((t0, o0, _)), Some(&(t1, o1, _))) => {
                let fraction = (peer_ns - t0) as f64 / (t1 - t0) as f64;
                o0 + (o1 - o0) * fraction
            }
            // Outside the probed interval, hold the closest value.
            (Some((_, offset, _)), None) | (None, Some(&(_, offset, _))) => offset,
            (None, None) => 0.0,
        }
    }

    /// The largest of the per-burst minimum round trips: the bound has to hold for the
    /// worst stretch of the run, not the best.
    pub fn rtt_min_ns(&self) -> u64 {
        self.points.iter().map(|(.., rtt)| *rtt).max().unwrap_or(0)
    }

    pub fn uncertainty_ns(&self) -> f64 {
        self.rtt_min_ns() as f64 / 2.0
    }

    pub fn is_shared(&self) -> bool {
        self.shared
    }

    pub fn bursts(&self) -> usize {
        self.points.len()
    }

    /// Offset change over the probed interval in parts per million.
    pub fn drift_ppm(&self) -> Option<f64> {
        let ((t0, o0, _), (t1, o1, _)) = (self.points.first()?, self.points.last()?);
        (t1 > t0).then(|| (o1 - o0) / (t1 - t0) as f64 * 1e6)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A peer whose clock started `epoch` ns after the driver's and runs fast by `ppm`.
    struct Skewed {
        epoch: f64,
        ppm: f64,
    }

    impl Skewed {
        fn at(&self, driver_ns: u64) -> u64 {
            ((driver_ns as f64 - self.epoch) * (1.0 + self.ppm / 1e6)).round() as u64
        }

        /// A burst of probes with noisy, asymmetric paths around `driver_ns`.
        fn burst(&self, driver_ns: u64, rng: &mut fastrand::Rng) -> Vec<Probe> {
            (0..16)
                .map(|i| {
                    let sent_ns = driver_ns + i * 1_000_000;
                    let there = 50_000 + rng.u64(0..400_000);
                    let back = 50_000 + rng.u64(0..400_000);
                    Probe {
                        sent_ns,
                        peer_ns: self.at(sent_ns + there),
                        received_ns: sent_ns + there + back,
                    }
                })
                .collect()
        }
    }

    #[test]
    fn recovers_a_skewed_and_drifting_clock_within_its_bound() {
        let peer = Skewed {
            epoch: 3_600e9,
            ppm: 80.0,
        };
        let mut rng = fastrand::Rng::with_seed(3);
        let mut track = ClockTrack::default();
        let start = 4_000_000_000_000u64;
        for second in 0..=60 {
            track.add_burst(&peer.burst(start + second * 1_000_000_000, &mut rng));
        }
        assert_eq!(track.bursts(), 61);
        let bound = track.uncertainty_ns();
        assert!((50_000.0..450_000.0).contains(&bound), "{bound}");
        for second in 0..60 {
            let truth = start + second * 1_000_000_000 + 400_000_000;
            let error = track.to_driver_ns(peer.at(truth)) - truth as f64;
            assert!(error.abs() <= bound, "off by {error} ns, bound {bound}");
        }
        // 80 ppm is 4.8 ms over a minute: ignoring drift would have exceeded the bound.
        let drift = track.drift_ppm().unwrap();
        assert!((-100.0..-60.0).contains(&drift), "{drift}");
    }

    #[test]
    fn one_way_latency_between_two_skewed_peers() {
        let (writer, reader) = (
            Skewed {
                epoch: 1e12,
                ppm: 0.0,
            },
            Skewed {
                epoch: -5e11,
                ppm: 0.0,
            },
        );
        let exact = |peer: &Skewed| {
            let mut track = ClockTrack::default();
            track.add_burst(&[Probe {
                sent_ns: 2_000_000_000_000,
                peer_ns: peer.at(2_000_000_050_000),
                received_ns: 2_000_000_100_000,
            }]);
            track
        };
        let (sent, received) = (2_000_500_000_000, 2_000_507_000_000);
        let latency = exact(&reader).to_driver_ns(reader.at(received))
            - exact(&writer).to_driver_ns(writer.at(sent));
        assert!((latency - 7e6).abs() < 2.0, "{latency}");
    }

    #[test]
    fn without_probes_the_clock_is_taken_as_is() {
        let track = ClockTrack::shared();
        assert_eq!(track.to_driver_ns(5), 5.0);
        assert_eq!(track.uncertainty_ns(), 0.0);
        assert_eq!(track.drift_ppm(), None);
    }
}
