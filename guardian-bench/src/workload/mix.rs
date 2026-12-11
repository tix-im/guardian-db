//! Operation mixes.

use super::keys::KeyDist;
use serde_json::{Value, json};
use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Op {
    Read,
    Update,
    Insert,
    Scan,
    Delete,
    ReadModifyWrite,
}

impl Op {
    pub const ALL: [Self; 6] = [
        Self::Read,
        Self::Update,
        Self::Insert,
        Self::Scan,
        Self::Delete,
        Self::ReadModifyWrite,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Update => "update",
            Self::Insert => "insert",
            Self::Scan => "scan",
            Self::Delete => "delete",
            Self::ReadModifyWrite => "read-modify-write",
        }
    }
}

/// A weighted choice of operations. Displays as the benchmark name segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mix {
    name: String,
    /// Indexed like [`Op::ALL`]. All zero for `load`.
    weights: [u32; 6],
}

impl Mix {
    pub fn is_load_only(&self) -> bool {
        self.weights.iter().all(|w| *w == 0)
    }

    pub fn weight(&self, op: Op) -> u32 {
        self.weights[op as usize]
    }

    pub fn default_key_dist(&self) -> KeyDist {
        match self.name.as_str() {
            "d" => KeyDist::Latest,
            "a" | "b" | "c" | "e" | "f" => KeyDist::ZIPFIAN,
            _ => KeyDist::Uniform,
        }
    }

    pub fn choose(&self, rng: &mut fastrand::Rng) -> Op {
        let total = self.weights.iter().sum::<u32>();
        assert!(total > 0, "the load mix has no operations to choose from");
        let mut pick = rng.u32(0..total);
        for (op, weight) in Op::ALL.into_iter().zip(self.weights) {
            if pick < weight {
                return op;
            }
            pick -= weight;
        }
        unreachable!("pick is below the sum of weights")
    }

    pub fn to_json(&self) -> Value {
        Op::ALL
            .into_iter()
            .filter(|op| self.weight(*op) > 0)
            .map(|op| (op.as_str().to_string(), json!(self.weight(op))))
            .collect::<serde_json::Map<_, _>>()
            .into()
    }
}

impl fmt::Display for Mix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name)
    }
}

impl FromStr for Mix {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        // Order: read, update, insert, scan, delete, read-modify-write.
        let weights = match text {
            "load" => [0; 6],
            "a" => [50, 50, 0, 0, 0, 0],
            "b" => [95, 5, 0, 0, 0, 0],
            "c" => [100, 0, 0, 0, 0, 0],
            "d" => [95, 0, 5, 0, 0, 0],
            "e" => [0, 0, 5, 95, 0, 0],
            "f" => [50, 0, 0, 0, 0, 50],
            _ => {
                let spec = text.strip_prefix("custom:").ok_or_else(|| {
                    format!(
                        "unknown mix `{text}`: expected load, a-f or custom:r=N,u=N,i=N,s=N,d=N"
                    )
                })?;
                return parse_custom(spec);
            }
        };
        Ok(Self {
            name: text.to_string(),
            weights,
        })
    }
}

const CUSTOM_KEYS: [&str; 5] = ["r", "u", "i", "s", "d"];

fn parse_custom(spec: &str) -> Result<Mix, String> {
    let mut weights = [0u32; 6];
    let mut seen = [false; 5];
    for part in spec.split(',') {
        let (key, value) = part
            .split_once('=')
            .ok_or_else(|| format!("expected KEY=WEIGHT in custom mix, got `{part}`"))?;
        let index = CUSTOM_KEYS
            .iter()
            .position(|k| *k == key.trim())
            .ok_or_else(|| format!("unknown operation `{key}` in custom mix (r, u, i, s, d)"))?;
        if std::mem::replace(&mut seen[index], true) {
            return Err(format!("operation `{key}` given twice in custom mix"));
        }
        weights[index] = value
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|w| *w <= 1_000_000)
            .ok_or_else(|| format!("invalid weight `{value}` for `{key}` in custom mix"))?;
    }
    if weights.iter().all(|w| *w == 0) {
        return Err("a custom mix needs at least one non-zero weight".to_string());
    }
    // Canonical order, so equal mixes get equal benchmark names.
    let parts: Vec<String> = CUSTOM_KEYS
        .iter()
        .zip(weights)
        .filter(|(_, weight)| *weight > 0)
        .map(|(key, weight)| format!("{key}={weight}"))
        .collect();
    Ok(Mix {
        name: format!("custom:{}", parts.join(",")),
        weights,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets() {
        let mix = |s: &str| s.parse::<Mix>().unwrap();
        assert!(mix("load").is_load_only());
        assert_eq!(mix("a").weight(Op::Update), 50);
        assert_eq!(mix("d").weight(Op::Insert), 5);
        assert_eq!(mix("d").default_key_dist(), KeyDist::Latest);
        assert_eq!(mix("e").weight(Op::Scan), 95);
        assert_eq!(mix("f").weight(Op::ReadModifyWrite), 50);
        for preset in ["a", "b", "c", "d", "e", "f"] {
            assert_eq!(mix(preset).weights.iter().sum::<u32>(), 100, "{preset}");
        }
    }

    #[test]
    fn custom_is_canonicalised() {
        let mix: Mix = "custom:d=1,r=7,u=0".parse().unwrap();
        assert_eq!(mix.to_string(), "custom:r=7,d=1");
        assert_eq!(mix.weight(Op::Read), 7);
        assert_eq!(mix.weight(Op::Delete), 1);
    }

    #[test]
    fn rejects_nonsense() {
        for bad in [
            "",
            "g",
            "custom:",
            "custom:r",
            "custom:x=1",
            "custom:r=0",
            "custom:r=-1",
            "custom:r=1,r=2",
        ] {
            assert!(bad.parse::<Mix>().is_err(), "`{bad}` should not parse");
        }
    }

    #[test]
    fn choice_follows_the_weights() {
        let mix: Mix = "custom:r=3,i=1".parse().unwrap();
        let mut rng = fastrand::Rng::with_seed(1);
        let inserts = (0..10_000)
            .filter(|_| match mix.choose(&mut rng) {
                Op::Insert => true,
                Op::Read => false,
                other => panic!("{other:?} has no weight"),
            })
            .count();
        assert!((2_300..2_700).contains(&inserts), "{inserts}");
    }
}
