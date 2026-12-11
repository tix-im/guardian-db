//! Which record an operation touches.

use crate::common::payload::Zipf;
use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum KeyDist {
    Uniform,
    /// Skewed towards a few hot records, which are scattered over the key space.
    Zipfian {
        theta: f64,
    },
    /// Skewed towards the most recently inserted records.
    Latest,
}

/// YCSB's skew.
const DEFAULT_THETA: f64 = 0.99;

impl KeyDist {
    pub const ZIPFIAN: Self = Self::Zipfian {
        theta: DEFAULT_THETA,
    };
}

impl fmt::Display for KeyDist {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Uniform => f.write_str("uniform"),
            Self::Zipfian { theta } => write!(f, "zipfian:{theta}"),
            Self::Latest => f.write_str("latest"),
        }
    }
}

impl FromStr for KeyDist {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        match text {
            "uniform" => Ok(Self::Uniform),
            "latest" => Ok(Self::Latest),
            "zipfian" => Ok(Self::ZIPFIAN),
            _ => {
                let theta = text
                    .strip_prefix("zipfian:")
                    .ok_or_else(|| {
                        format!(
                            "unknown distribution `{text}`: expected uniform, zipfian[:THETA] or latest"
                        )
                    })?
                    .parse::<f64>()
                    .ok()
                    .filter(|t| *t > 0.0 && *t < 1.0)
                    .ok_or("the zipfian exponent must lie strictly between 0 and 1")?;
                Ok(Self::Zipfian { theta })
            }
        }
    }
}

/// The set of records that exist, shared by all clients: a contiguous index range that
/// grows at the top with inserts and shrinks at the bottom with deletes (oldest first).
#[derive(Debug)]
pub struct Keyspace {
    /// Oldest live record.
    head: AtomicU64,
    /// Every record below this has been written completely.
    committed: AtomicU64,
    next: AtomicU64,
    /// Finished inserts above `committed`, waiting for an earlier one to finish.
    out_of_order: Mutex<BTreeSet<u64>>,
}

impl Keyspace {
    pub fn new(records: u64) -> Self {
        Self {
            head: AtomicU64::new(0),
            committed: AtomicU64::new(records),
            next: AtomicU64::new(records),
            out_of_order: Mutex::default(),
        }
    }

    /// Reserves the index of a new record. Pair with [`Self::finish_insert`].
    pub fn begin_insert(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }

    /// Makes an inserted record visible to [`KeyChooser`]. To be called for failed
    /// inserts as well; otherwise no later record would ever become visible.
    pub fn finish_insert(&self, index: u64) {
        let mut waiting = self.out_of_order.lock().expect("keyspace lock");
        waiting.insert(index);
        let mut committed = self.committed.load(Ordering::Relaxed);
        while waiting.remove(&committed) {
            committed += 1;
        }
        self.committed.store(committed, Ordering::Release);
    }

    /// Takes the oldest record for deletion, or `None` if it is the only one left.
    pub fn take_oldest(&self) -> Option<u64> {
        let mut head = self.head.load(Ordering::Acquire);
        while head + 1 < self.committed.load(Ordering::Acquire) {
            match self.head.compare_exchange_weak(
                head,
                head + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(taken) => return Some(taken),
                Err(current) => head = current,
            }
        }
        None
    }

    fn live(&self) -> (u64, u64) {
        let head = self.head.load(Ordering::Acquire);
        (head, self.committed.load(Ordering::Acquire).max(head + 1))
    }
}

/// Draws existing records according to a distribution. One per client.
#[derive(Debug, Clone)]
pub struct KeyChooser {
    kind: KeyDist,
    zipf: Option<Zipf>,
}

impl KeyChooser {
    pub fn new(kind: KeyDist, records: u64) -> Self {
        let theta = match kind {
            KeyDist::Uniform => None,
            KeyDist::Zipfian { theta } => Some(theta),
            KeyDist::Latest => Some(DEFAULT_THETA),
        };
        Self {
            kind,
            // Sized for the initial data set: re-deriving the constants on every insert
            // is linear in the number of records, and slow growth barely moves them.
            zipf: theta.map(|theta| Zipf::new(records.max(1), theta)),
        }
    }

    pub fn choose(&self, keyspace: &Keyspace, rng: &mut fastrand::Rng) -> u64 {
        let (low, high) = keyspace.live();
        let count = high - low;
        let Some(zipf) = &self.zipf else {
            return low + rng.u64(0..count);
        };
        let rank = zipf.sample(rng);
        match self.kind {
            // Hashing scatters the hot ranks, as in YCSB: neighbouring hot keys would
            // all sit in the same few pages.
            KeyDist::Zipfian { .. } => low + splitmix64(rank) % count,
            _ => high - 1 - rank % count,
        }
    }
}

/// A cheap bijective mixer (Steele et al., "Fast Splittable Pseudorandom Number
/// Generators").
pub fn splitmix64(value: u64) -> u64 {
    let mut z = value.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::payload;
    use std::collections::HashMap;

    fn draw(dist: &str, keyspace: &Keyspace, n: usize) -> HashMap<u64, usize> {
        let chooser = KeyChooser::new(dist.parse().unwrap(), 1000);
        let mut rng = fastrand::Rng::with_seed(7);
        let mut counts = HashMap::new();
        for _ in 0..n {
            *counts
                .entry(chooser.choose(keyspace, &mut rng))
                .or_default() += 1;
        }
        counts
    }

    #[test]
    fn distributions_have_their_shape() {
        let keyspace = Keyspace::new(1000);

        let uniform = draw("uniform", &keyspace, 100_000);
        assert_eq!(uniform.len(), 1000);
        assert!(uniform.values().all(|c| (50..200).contains(c)));

        let zipfian = draw("zipfian", &keyspace, 100_000);
        assert!(zipfian.keys().all(|k| *k < 1000));
        let (hottest, count) = zipfian.iter().max_by_key(|(_, c)| **c).unwrap();
        assert!(*count > 10_000, "hottest key drew only {count}");
        assert_eq!(*hottest, splitmix64(0) % 1000);

        let latest = draw("latest", &keyspace, 100_000);
        assert_eq!(latest.iter().max_by_key(|(_, c)| **c).unwrap().0, &999);
    }

    #[test]
    fn same_seed_same_sequence() {
        let keyspace = Keyspace::new(1000);
        assert_eq!(
            draw("zipfian:0.5", &keyspace, 1000),
            draw("zipfian:0.5", &keyspace, 1000)
        );
    }

    #[test]
    fn inserts_become_visible_in_order() {
        let keyspace = Keyspace::new(10);
        let (a, b) = (keyspace.begin_insert(), keyspace.begin_insert());
        assert_eq!((a, b), (10, 11));
        keyspace.finish_insert(b);
        assert_eq!(keyspace.live(), (0, 10), "10 is still being written");
        keyspace.finish_insert(a);
        assert_eq!(keyspace.live(), (0, 12));
    }

    #[test]
    fn deletes_take_the_oldest_and_keep_one() {
        let keyspace = Keyspace::new(3);
        assert_eq!(keyspace.take_oldest(), Some(0));
        assert_eq!(keyspace.take_oldest(), Some(1));
        assert_eq!(keyspace.take_oldest(), None);
        assert!(draw("uniform", &keyspace, 10).contains_key(&2));
    }

    #[test]
    fn keys_have_fixed_width_and_sort_by_index() {
        let keys: Vec<String> = [0, 9, 10, 99, 100, u32::MAX as u64]
            .map(payload::key)
            .to_vec();
        assert!(keys.iter().all(|k| k.len() == keys[0].len()));
        assert!(keys.is_sorted());
    }

    #[test]
    fn parse_and_display() {
        for text in ["uniform", "latest", "zipfian:0.5"] {
            assert_eq!(text.parse::<KeyDist>().unwrap().to_string(), text);
        }
        assert_eq!("zipfian".parse::<KeyDist>().unwrap(), KeyDist::ZIPFIAN);
        for bad in ["", "zipf", "zipfian:0", "zipfian:1", "zipfian:x"] {
            assert!(bad.parse::<KeyDist>().is_err(), "`{bad}` should not parse");
        }
    }
}
