//! Prefix-free iroh-docs keys for store records.
//!
//! iroh-docs treats keys as Willow paths: writing **or** deleting a key also
//! removes every older entry of the same author whose key merely *starts with*
//! it. Storing a record under its bare key therefore loses data — a write to
//! `"a"` wipes `"ab"`, and a write to SQL row `1` wipes rows `10` and `11`.
//!
//! Records are stored as `0xFF <utf-8 key> 0xFF` instead. The byte `0xFF` never
//! occurs in UTF-8, which gives two guarantees:
//!
//! - no stored key is a proper prefix of another one, so a write touches exactly
//!   one record;
//! - the format is recognizable by its first byte, and can neither prefix nor be
//!   prefixed by a non-empty bare key written by GuardianDB ≤ 0.20.26.
//!
//! Bare-key entries stay readable: [`newest_records`] merges both forms by
//! timestamp, so an existing namespace needs no rewrite. A record moves to the
//! new form the next time it is written, and deleting it leaves a newer tombstone
//! that hides the bare-key entry.

use bytes::Bytes;
use iroh_docs::sync::Entry;
use std::collections::HashMap;
use tracing::warn;

/// Delimits a record key on both sides; never part of valid UTF-8.
const MARK: u8 = 0xFF;

/// The iroh-docs key under which the record `key` is stored.
pub(super) fn encode(key: &str) -> Bytes {
    let mut out = Vec::with_capacity(key.len() + 2);
    out.push(MARK);
    out.extend_from_slice(key.as_bytes());
    out.push(MARK);
    out.into()
}

/// The record key behind a stored key, and whether it is in the current form
/// (`false`: a bare key from before this encoding). `None` if malformed.
fn decode(stored: &[u8]) -> Option<(String, bool)> {
    match stored.strip_prefix(&[MARK]) {
        Some(rest) => {
            let key = std::str::from_utf8(rest.strip_suffix(&[MARK])?).ok()?;
            Some((key.to_string(), true))
        }
        None => Some((String::from_utf8_lossy(stored).into_owned(), false)),
    }
}

/// Reduce the latest entry per *stored* key to the live entry per *record*.
///
/// The newest entry wins across both key forms (the current form on a tie).
/// `entries` must include tombstones, or a deleted record would resurface from
/// its bare-key entry; records whose newest entry is a tombstone are dropped.
pub(super) fn newest_records(entries: Vec<Entry>) -> Vec<(String, Entry)> {
    let mut newest: HashMap<String, (Entry, bool)> = HashMap::with_capacity(entries.len());
    for entry in entries {
        let Some((key, current)) = decode(entry.key()) else {
            warn!(key = ?entry.key(), "Ignoring iroh-docs entry with a malformed record key");
            continue;
        };
        let rank = (entry.timestamp(), current);
        if newest
            .get(&key)
            .is_none_or(|(e, c)| rank > (e.timestamp(), *c))
        {
            newest.insert(key, (entry, current));
        }
    }
    newest
        .into_iter()
        .filter(|(_, (entry, _))| entry.content_len() != 0)
        .map(|(key, (entry, _))| (key, entry))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh_docs::{AuthorId, NamespaceId, RecordIdentifier, sync::Record};

    const KEYS: [&str; 9] = [
        "",
        "a",
        "ab",
        "abc",
        "t\u{1f}n:1",
        "t\u{1f}n:10",
        "t\u{1f}n:11",
        "é",
        "é\u{10FFFF}",
    ];

    #[test]
    fn no_stored_key_prefixes_another() {
        for a in KEYS {
            assert_eq!(decode(&encode(a)), Some((a.to_string(), true)));
            for b in KEYS {
                assert_eq!(encode(b).starts_with(&encode(a)), a == b, "{a:?} {b:?}");
                assert!(!b.as_bytes().starts_with(&encode(a)), "{a:?} {b:?}");
                assert!(
                    a.is_empty() || !encode(b).starts_with(a.as_bytes()),
                    "{a:?} {b:?}"
                );
            }
        }
    }

    #[test]
    fn malformed_keys_are_rejected() {
        for bad in [&b"\xff"[..], b"\xffa", b"\xffa\xffb\xff", b"\xff\xfe\xff"] {
            assert_eq!(decode(bad), None, "{bad:?}");
        }
        assert_eq!(decode(b"a"), Some(("a".to_string(), false)));
    }

    /// An entry at `key` with `len` content bytes (0 = tombstone).
    fn entry(key: &[u8], ts: u64, len: u64) -> Entry {
        let id = RecordIdentifier::new(NamespaceId::from(&[0; 32]), AuthorId::from(&[0; 32]), key);
        let hash = if len == 0 {
            iroh_blobs::Hash::EMPTY
        } else {
            iroh_blobs::Hash::new(ts.to_le_bytes())
        };
        Entry::new(id, Record::new(hash, len, ts))
    }

    fn live(entries: Vec<Entry>) -> Vec<(String, u64)> {
        let mut out: Vec<_> = newest_records(entries)
            .into_iter()
            .map(|(k, e)| (k, e.timestamp()))
            .collect();
        out.sort();
        out
    }

    #[test]
    fn newest_entry_wins_across_key_forms() {
        let a = encode("a");
        let one = |ts| vec![("a".to_string(), ts)];
        // Bare-key records remain readable, next to new ones.
        assert_eq!(
            live(vec![entry(b"a", 1, 1), entry(&encode("b"), 2, 1)]),
            vec![("a".to_string(), 1), ("b".to_string(), 2)]
        );
        for flip in [false, true] {
            let run = |mut v: Vec<Entry>| {
                if flip {
                    v.reverse();
                }
                live(v)
            };
            assert_eq!(run(vec![entry(b"a", 1, 1), entry(&a, 2, 1)]), one(2));
            assert_eq!(run(vec![entry(b"a", 3, 1), entry(&a, 2, 1)]), one(3));
            // A deletion hides the older bare-key record, and only that one.
            assert_eq!(run(vec![entry(b"a", 1, 1), entry(&a, 2, 0)]), vec![]);
            assert_eq!(run(vec![entry(b"a", 2, 1), entry(&a, 2, 0)]), vec![]);
            assert_eq!(run(vec![entry(b"a", 3, 1), entry(&a, 2, 0)]), one(3));
            assert_eq!(run(vec![entry(b"a", 3, 0), entry(&a, 2, 1)]), vec![]);
        }
    }
}
