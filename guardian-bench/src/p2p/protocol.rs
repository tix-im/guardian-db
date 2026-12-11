//! The control protocol between driver and peers: one JSON object per line in each
//! direction over TCP, one request at a time per connection. The driver opens as many
//! connections as it needs; requests on different connections run concurrently.
//!
//! Also defines the header every benchmark value starts with.

use crate::Result;
use crate::resources::Snapshot;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StoreKind {
    Eventlog,
    Kv,
    Document,
}

impl StoreKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Eventlog => "eventlog",
            Self::Kv => "kv",
            Self::Document => "document",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Detect {
    Event,
    Poll,
    Auto,
}

/// A contiguous block of sequence numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeqRange {
    pub start: u64,
    pub count: u64,
}

impl SeqRange {
    pub fn iter(self) -> std::ops::Range<u64> {
        self.start..self.start + self.count
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerAddr {
    pub node_id: String,
    pub addrs: Vec<SocketAddr>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Hello,
    /// Registers addresses, then opens the gossip connections.
    AddPeers {
        peers: Vec<PeerAddr>,
    },
    /// Opens the store under test and starts recording what arrives for this run.
    OpenStore {
        kind: StoreKind,
        name: String,
        run_id: u64,
        detect: Detect,
    },
    /// Starts synchronisation with a peer (`GuardianDB::connect_to_peer`).
    ConnectStore {
        node_id: String,
    },
    /// Announces sequence numbers to look for; needed by polling detection only.
    Observe {
        range: SeqRange,
    },
    /// Writes `range` in order, `rate` per second or as fast as possible.
    Write {
        range: SeqRange,
        value_bytes: usize,
        rate: Option<f64>,
    },
    /// Returns once everything in `ranges` has arrived or the time is up.
    WaitObserved {
        ranges: Vec<SeqRange>,
        timeout_ms: u64,
    },
    /// Returns what was recorded for `ranges`.
    Collect {
        ranges: Vec<SeqRange>,
    },
    /// Number of entries currently visible in the store.
    Count,
    /// This peer's monotonic clock.
    Time,
    Stats,
    Shutdown,
}

/// Every reply is `{"ok": true, ...fields}` or `{"ok": false, "error": "..."}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Reply<T> {
    Ok {
        ok: True,
        #[serde(flatten)]
        body: T,
    },
    Err {
        ok: bool,
        error: String,
    },
}

/// Serialises as `true` and accepts nothing else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct True;

impl Serialize for True {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_bool(true)
    }
}

impl<'de> Deserialize<'de> for True {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        if bool::deserialize(d)? {
            Ok(Self)
        } else {
            Err(serde::de::Error::custom("expected true"))
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelloReply {
    pub node_id: String,
    /// Where other peers reach this node's data plane.
    pub addrs: Vec<SocketAddr>,
    pub version: String,
    pub pid: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenReply {
    /// Differs between nodes for the same store: it embeds the creator's identity.
    pub address: String,
    /// What replicas actually find each other by; must be equal on all nodes.
    pub replication_key: String,
    pub detection: Detection,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "lowercase")]
pub enum Detection {
    Event,
    Poll { interval_ns: u64 },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WriteReply {
    /// This peer's clock at the start of the first and the end of the last write.
    pub first_ns: u64,
    pub last_ns: u64,
    /// Duration of the local write call, in order.
    pub commit_ns: Vec<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WaitReply {
    pub complete: bool,
    pub missing: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CollectReply {
    /// `[seq, t_send_ns, t_recv_ns]`: the writer's clock at sending, this peer's clock at
    /// arrival.
    pub samples: Vec<(u64, u64, u64)>,
    /// Entries that are in the store but whose arrival was not observed, because events
    /// were dropped. They count as delivered but have no latency.
    pub unobserved: Vec<u64>,
    /// Entries of a keyed store that were replicated but not visible: they only appeared
    /// when the store was told to reload its index, after the measurement. They count as
    /// missing, since an application would not have seen them either.
    #[serde(default)]
    pub stale_index: u64,
    /// Events lost to broadcast lag.
    pub lagged: u64,
    /// Mean time between two lookups, with polling detection.
    #[serde(default)]
    pub poll_period_ns: Option<u64>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct CountReply {
    pub count: u64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct TimeReply {
    pub now_ns: u64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct StatsReply {
    pub usage: Snapshot,
    pub disk_bytes: u64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Empty {}

/// First bytes of every value written by a benchmark.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    /// Keeps entries of an earlier run in a reused store from being counted.
    pub run_id: u64,
    pub seq: u64,
    /// The writer's monotonic clock.
    pub t_send_ns: u64,
}

impl Header {
    const MAGIC: [u8; 8] = *b"GDBBENCH";
    pub const LEN: usize = 32;

    pub fn encode(self) -> [u8; Self::LEN] {
        let mut out = [0; Self::LEN];
        out[..8].copy_from_slice(&Self::MAGIC);
        out[8..16].copy_from_slice(&self.run_id.to_le_bytes());
        out[16..24].copy_from_slice(&self.seq.to_le_bytes());
        out[24..].copy_from_slice(&self.t_send_ns.to_le_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let header: &[u8; Self::LEN] = bytes.first_chunk()?;
        if header[..8] != Self::MAGIC {
            return None;
        }
        let word = |i: usize| {
            let bytes: [u8; 8] = header[i..i + 8].try_into().expect("eight bytes");
            u64::from_le_bytes(bytes)
        };
        Some(Self {
            run_id: word(8),
            seq: word(16),
            t_send_ns: word(24),
        })
    }

    /// Hex form for JSON documents.
    pub fn encode_text(self) -> String {
        self.encode().iter().map(|b| format!("{b:02x}")).collect()
    }

    pub fn decode_text(text: &str) -> Option<Self> {
        let digits = text.as_bytes().get(..2 * Self::LEN)?;
        let mut bytes = [0; Self::LEN];
        for (byte, pair) in bytes.iter_mut().zip(digits.as_chunks::<2>().0) {
            *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
        }
        Self::decode(&bytes)
    }
}

pub fn encode_reply<T: Serialize>(result: Result<T>) -> String {
    let encoded = match result {
        Ok(body) => serde_json::to_string(&Reply::Ok { ok: True, body }),
        Err(error) => serde_json::to_string(&Reply::<Empty>::Err {
            ok: false,
            error: error.to_string(),
        }),
    };
    encoded.unwrap_or_else(|e| {
        format!(
            r#"{{"ok":false,"error":"reply could not be encoded: {}"}}"#,
            e.classify() as u8
        )
    })
}

pub fn decode_reply<T: for<'de> Deserialize<'de>>(line: &str) -> Result<T> {
    match serde_json::from_str::<Reply<T>>(line) {
        Ok(Reply::Ok { body, .. }) => Ok(body),
        Ok(Reply::Err { error, .. }) => Err(error.into()),
        Err(error) => Err(format!("malformed reply ({error}): {line:.200}").into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_round_trip() {
        let header = Header {
            run_id: 7,
            seq: u64::MAX,
            t_send_ns: 123_456_789,
        };
        let mut bytes = header.encode().to_vec();
        bytes.extend([0xff; 10]);
        assert_eq!(Header::decode(&bytes), Some(header));
        assert_eq!(
            Header::decode_text(&(header.encode_text() + "padding")),
            Some(header)
        );
        assert_eq!(Header::decode(&bytes[..31]), None);
        assert_eq!(Header::decode(&[0; 64]), None);
        assert_eq!(Header::decode_text(&"é".repeat(64)), None);
    }

    #[test]
    fn replies() {
        let ok = encode_reply(Ok(CountReply { count: 3 }));
        assert_eq!(ok, r#"{"ok":true,"count":3}"#);
        assert_eq!(decode_reply::<CountReply>(&ok).unwrap().count, 3);
        assert_eq!(encode_reply(Ok(Empty {})), r#"{"ok":true}"#);

        let error = encode_reply::<CountReply>(Err("no store".into()));
        assert_eq!(error, r#"{"ok":false,"error":"no store"}"#);
        // Also when the expected body has no required fields.
        assert!(decode_reply::<Empty>(&error).is_err());
        assert!(decode_reply::<CountReply>(&error).is_err());
        assert!(decode_reply::<CountReply>("{}").is_err());
    }

    #[test]
    fn request_encoding() {
        let request = Request::WaitObserved {
            ranges: vec![SeqRange { start: 1, count: 2 }],
            timeout_ms: 5,
        };
        assert_eq!(
            serde_json::to_string(&request).unwrap(),
            r#"{"op":"wait_observed","ranges":[{"start":1,"count":2}],"timeout_ms":5}"#
        );
    }
}
