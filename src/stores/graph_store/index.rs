use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use parking_lot::RwLock;

use crate::guardian::error::GuardianError;
use crate::log::{Log, entry::Entry};
use crate::stores::operation::parse_operation;
use crate::traits::StoreIndex;

const NODE_PREFIX: &str = "node:";
const EDGE_PREFIX: &str = "edge:";

/// Materialized node/edge maps folded from the store's oplog.
///
/// Mirrors the pre-Willow `KvIndex` fold (newest-entry-wins, one pass over
/// the log in reverse clock order), but partitions the combined `node:<id>` /
/// `edge:<id>` keyspace into two maps so `GuardianDBGraphStore::all_nodes`
/// and `all_edges` can each hand back a plain `id -> payload` view.
pub struct GraphIndex {
    nodes: Arc<RwLock<HashMap<String, Vec<u8>>>>,
    edges: Arc<RwLock<HashMap<String, Vec<u8>>>>,
}

impl Default for GraphIndex {
    fn default() -> Self {
        Self::new()
    }
}

impl GraphIndex {
    pub fn new() -> Self {
        GraphIndex {
            nodes: Arc::new(RwLock::new(HashMap::new())),
            edges: Arc::new(RwLock::new(HashMap::new())),
        }
    }
}

impl StoreIndex for GraphIndex {
    type Error = GuardianError;

    fn contains_key(&self, key: &str) -> std::result::Result<bool, Self::Error> {
        if let Some(id) = key.strip_prefix(NODE_PREFIX) {
            return Ok(self.nodes.read().contains_key(id));
        }
        if let Some(id) = key.strip_prefix(EDGE_PREFIX) {
            return Ok(self.edges.read().contains_key(id));
        }
        Ok(false)
    }

    fn get_bytes(&self, key: &str) -> std::result::Result<Option<Vec<u8>>, Self::Error> {
        if let Some(id) = key.strip_prefix(NODE_PREFIX) {
            return Ok(self.nodes.read().get(id).cloned());
        }
        if let Some(id) = key.strip_prefix(EDGE_PREFIX) {
            return Ok(self.edges.read().get(id).cloned());
        }
        Ok(None)
    }

    fn keys(&self) -> std::result::Result<Vec<String>, Self::Error> {
        let nodes = self.nodes.read();
        let edges = self.edges.read();
        let mut keys: Vec<String> = nodes
            .keys()
            .map(|id| format!("{NODE_PREFIX}{id}"))
            .chain(edges.keys().map(|id| format!("{EDGE_PREFIX}{id}")))
            .collect();
        keys.sort();
        Ok(keys)
    }

    fn len(&self) -> std::result::Result<usize, Self::Error> {
        Ok(self.nodes.read().len() + self.edges.read().len())
    }

    fn is_empty(&self) -> std::result::Result<bool, Self::Error> {
        Ok(self.nodes.read().is_empty() && self.edges.read().is_empty())
    }

    /// Folds the oplog into `nodes`/`edges`, newest-write-wins per id.
    ///
    /// Entries are walked in reverse clock order and each id is only ever
    /// resolved from the first (i.e. newest) entry seen for it, mirroring the
    /// pre-Willow `KvIndex::update_index` fold. `update_index` is always
    /// called with the store's complete oplog (see
    /// `LogAndIndex::update_index_safe`), so folding is exhaustive and
    /// idempotent — no explicit clear is needed before each pass.
    fn update_index(
        &mut self,
        _log: &Log,
        entries: &[Entry],
    ) -> std::result::Result<(), Self::Error> {
        let (nodes, edges) = fold_entries(entries);
        *self.nodes.write() = nodes;
        *self.edges.write() = edges;
        Ok(())
    }

    fn clear(&mut self) -> std::result::Result<(), Self::Error> {
        self.nodes.write().clear();
        self.edges.write().clear();
        Ok(())
    }

    fn entries_with_prefix(
        &self,
        prefix: &str,
    ) -> Option<std::collections::HashMap<String, Vec<u8>>> {
        match prefix {
            NODE_PREFIX => Some(self.nodes.read().clone()),
            EDGE_PREFIX => Some(self.edges.read().clone()),
            _ => None,
        }
    }
}

/// Folds a full entry set into materialized `(nodes, edges)` maps,
/// newest-write-wins per `node:<id>` / `edge:<id>` key.
fn fold_entries(entries: &[Entry]) -> (HashMap<String, Vec<u8>>, HashMap<String, Vec<u8>>) {
    let mut sorted: Vec<&Entry> = entries.iter().collect();
    sorted.sort_by_key(|entry| entry.clock().time());

    let mut handled = HashSet::new();
    let mut nodes = HashMap::new();
    let mut edges = HashMap::new();

    for entry in sorted.into_iter().rev() {
        let operation = match parse_operation(entry.clone()) {
            Ok(op) => op,
            Err(_) => continue,
        };
        let Some(key) = operation.key() else {
            continue;
        };
        if !handled.insert(key.clone()) {
            continue;
        }

        if let Some(id) = key.strip_prefix(NODE_PREFIX) {
            match operation.op() {
                "PUT_NODE" => {
                    nodes.insert(id.to_string(), operation.value().to_vec());
                }
                "DEL_NODE" => {
                    nodes.remove(id);
                }
                _ => {}
            }
        } else if let Some(id) = key.strip_prefix(EDGE_PREFIX) {
            match operation.op() {
                "PUT_EDGE" => {
                    edges.insert(id.to_string(), operation.value().to_vec());
                }
                "DEL_EDGE" => {
                    edges.remove(id);
                }
                _ => {}
            }
        }
    }

    (nodes, edges)
}

/// Factory function registered as the store's `IndexConstructor`.
pub fn new_graph_index(_params: &[u8]) -> Box<dyn StoreIndex<Error = GuardianError>> {
    Box::new(GraphIndex::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log::identity::{Identity, Signatures};
    use crate::log::lamport_clock::LamportClock;
    use crate::stores::operation::Operation;

    fn identity() -> Identity {
        Identity::new(
            "test_id",
            "test_public_key",
            Signatures::new("id_signature", "public_signature"),
        )
    }

    fn entry_for(op: Operation, time: u64) -> Entry {
        use base64::{Engine as _, engine::general_purpose};
        let marshaled = op.marshal().expect("marshal operation");
        let payload = general_purpose::STANDARD.encode(&marshaled);
        let clock = LamportClock::new("test_id").set_time(time);
        Entry::new(identity(), "test_log", payload.as_bytes(), &[], Some(clock))
    }

    #[test]
    fn folds_put_and_delete_per_kind() {
        let put_node = entry_for(
            Operation::new(
                Some("node:a".to_string()),
                "PUT_NODE".to_string(),
                Some(b"alice".to_vec()),
            ),
            1,
        );
        let put_edge = entry_for(
            Operation::new(
                Some("edge:e1".to_string()),
                "PUT_EDGE".to_string(),
                Some(b"a->b".to_vec()),
            ),
            2,
        );

        let index = GraphIndex::new();
        let (nodes, edges) = fold_entries(&[put_node.clone(), put_edge.clone()]);
        *index.nodes.write() = nodes;
        *index.edges.write() = edges;

        assert!(index.contains_key("node:a").unwrap());
        assert!(index.contains_key("edge:e1").unwrap());
        assert_eq!(index.get_bytes("node:a").unwrap(), Some(b"alice".to_vec()));
        assert_eq!(index.len().unwrap(), 2);

        let all_nodes = index.entries_with_prefix(NODE_PREFIX).unwrap();
        assert_eq!(all_nodes.get("a"), Some(&b"alice".to_vec()));
        let all_edges = index.entries_with_prefix(EDGE_PREFIX).unwrap();
        assert_eq!(all_edges.get("e1"), Some(&b"a->b".to_vec()));

        // A full re-fold (the real update_index always sees the complete
        // oplog) with a newer DEL_NODE removes the node but leaves the edge.
        let del_node = entry_for(
            Operation::new(Some("node:a".to_string()), "DEL_NODE".to_string(), None),
            3,
        );
        let (nodes, edges) = fold_entries(&[put_node, put_edge, del_node]);
        assert!(!nodes.contains_key("a"));
        assert!(edges.contains_key("e1"));
    }

    #[test]
    fn newest_entry_wins_regardless_of_input_order() {
        let older = entry_for(
            Operation::new(
                Some("node:a".to_string()),
                "PUT_NODE".to_string(),
                Some(b"old".to_vec()),
            ),
            1,
        );
        let newer = entry_for(
            Operation::new(Some("node:a".to_string()), "DEL_NODE".to_string(), None),
            2,
        );

        // Feed newest-first to prove the fold sorts by clock rather than
        // trusting caller order.
        let (nodes, _edges) = fold_entries(&[newer, older]);
        assert!(!nodes.contains_key("a"));
    }
}
