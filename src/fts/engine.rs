//! The persistent full-text index: [`FtsIndex`].
//!
//! # Document model
//!
//! Tantivy schema: `rid` (STRING + FAST str; the delete key and the hit →
//! row mapping), `ver` (u64 FAST; the row's content hash), and one text
//! field `f_<n>` per index field (`WithFreqsAndPositions`, fieldnorms on).
//! Text is always fed **pre-tokenized**: one token per `(lexeme, position)`
//! sorted by position, one token at position 0 for a positionless lexeme,
//! so the fieldnorm is exactly Σ positions. A row whose lexeme list is
//! empty is still indexed (a zero-token doc) so negation matches it; a NULL
//! row has no doc and is tracked as `Known::Null`.
//!
//! # Identity
//!
//! Every commit carries a JSON payload `{format, analyzer_version,
//! spec_hash, fingerprint, rows}`. On open a mismatch of format, analyzer
//! version or spec hash (or an unreadable index) wipes the directory and
//! starts empty; the next [`FtsIndex::reconcile`] rebuilds from rows. The
//! payload fingerprint is only written when the commit holds every change
//! up to the view it was computed from, so `payload.fingerprint == view
//! fingerprint` proves the committed index equals the view and lets a
//! restarted process skip reconcile entirely.
//!
//! # Write path
//!
//! [`FtsIndex::reconcile`] diffs the caller's view `(rid, hash)` against the
//! known map, and puts changes into the in-memory **delta** (`rid → doc`,
//! or `rid → deleted`) and the pending-ops queue. Searches return committed
//! hits minus rids shadowed by the delta, plus delta docs matched by the
//! exact evaluator. The process-wide **committer** thread applies pending
//! ops to the tantivy writer and commits when the delta reaches
//! `delta_commit_rows`, on [`FtsIndex::flush`], and on close; it then swaps
//! the searcher and prunes the committed delta entries under one lock, so a
//! snapshot never sees a gap. Statements therefore never fsync, and writer
//! back-pressure never blocks the caller. A cold index (empty known map)
//! that receives a large first view is bulk-built synchronously instead.
//!
//! Writers use 1 indexing thread, 1 merge thread and a fixed memory budget;
//! an LRU cap closes cold writers through `wait_merging_threads` on the
//! committer thread. An `IndexWriter` is never dropped implicitly (that
//! cancels merges without committing).
//!
//! # Sharing
//!
//! On-disk indexes are shared process-wide through a registry keyed by the
//! canonical directory, so several handles for one database reuse one index
//! instead of failing on tantivy's exclusive writer lock. RAM indexes (no
//! directory) are private to their handle.

use super::eval::Prepared;
use super::query::Plan;
use super::score::{FtsStats, indexable};
use super::tokenizer::{AnalyzerTokenizer, tokenizer_name};
use super::{FtsDoc, FtsError, Result};
use crate::text::analyzer::{ANALYZER_VERSION, TsConfig};
use parking_lot::{Mutex, RwLock};
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, OnceLock, Weak};
use tantivy::collector::{Collector, DocSetCollector, SegmentCollector};
use tantivy::directory::MmapDirectory;
use tantivy::indexer::IndexWriterOptions;
use tantivy::query::{
    AllQuery, BooleanQuery, BoostQuery, FuzzyTermQuery, InvertedIndexRangeQuery, Occur,
    PhraseQuery, Query, TermQuery,
};
use tantivy::schema::{
    FAST, Field, IndexRecordOption, STRING, Schema, TextFieldIndexing, TextOptions,
};
use tantivy::tokenizer::{PreTokenizedString, Token};
use tantivy::{
    DocAddress, Index, IndexReader, IndexSettings, IndexWriter, ReloadPolicy, Searcher,
    TantivyDocument, Term,
};

/// On-disk layout version of the index (bump on schema/token model change).
pub const INDEX_FORMAT_VERSION: u32 = 1;
/// Delta size that triggers a background commit.
pub const DEFAULT_DELTA_COMMIT_ROWS: usize = 4096;
/// Writer memory budget (tantivy's minimum is 15 MB).
pub const DEFAULT_WRITER_MEMORY_BYTES: usize = 32 * 1024 * 1024;
/// Most tantivy writers kept open process-wide before the coldest closes.
pub const DEFAULT_MAX_OPEN_WRITERS: usize = 8;
/// Tantivy's per-thread writer memory minimum (`MEMORY_BUDGET_NUM_BYTES_MIN`,
/// not exported by the crate).
const MIN_WRITER_MEMORY_BYTES: usize = 15_000_000;

const F_RID: &str = "rid";
const F_VER: &str = "ver";

fn text_field_name(ord: usize) -> String {
    format!("f_{ord}")
}

/// How to open an index.
#[derive(Debug, Clone)]
pub struct FtsIndexOptions {
    /// Index directory (`MmapDirectory`); `None` = RAM, rebuilt per process.
    pub dir: Option<PathBuf>,
    /// Logical field names (ordinal = position). Only the count is part of
    /// the on-disk identity, so renames never force a rebuild.
    pub fields: Vec<String>,
    /// Configuration of the registered snippet tokenizer.
    pub config: TsConfig,
    /// Caller identity of the index definition (kind, column, expression,
    /// config, dictionaries, …). A change wipes and rebuilds.
    pub spec_hash: u64,
    /// Delta size that triggers a background commit.
    pub delta_commit_rows: usize,
    /// Writer memory budget in bytes (clamped to tantivy's 15 MB minimum).
    pub writer_memory_bytes: usize,
}

impl FtsIndexOptions {
    pub fn new(fields: Vec<String>, config: TsConfig, spec_hash: u64) -> Self {
        FtsIndexOptions {
            dir: None,
            fields,
            config,
            spec_hash,
            delta_commit_rows: DEFAULT_DELTA_COMMIT_ROWS,
            writer_memory_bytes: DEFAULT_WRITER_MEMORY_BYTES,
        }
    }

    pub fn with_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.dir = Some(dir.into());
        self
    }

    /// The identity recorded in the payload: caller spec + engine schema.
    fn effective_spec(&self) -> u64 {
        let mut h = blake3::Hasher::new();
        h.update(&self.spec_hash.to_le_bytes());
        h.update(&(self.fields.len() as u64).to_le_bytes());
        h.update(self.config.name().as_bytes());
        super::hash64(h.finalize().as_bytes())
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Payload {
    format: u32,
    analyzer_version: u32,
    spec_hash: u64,
    fingerprint: Option<u64>,
    rows: u64,
}

/// One row of the caller's view: its id and the content hash of its indexed
/// source, `None` when the indexed value is SQL NULL (no doc).
#[derive(Debug, Clone, Copy)]
pub struct ViewRow<'a> {
    pub rid: &'a str,
    pub hash: Option<u64>,
}

/// What a reconcile did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconcileOutcome {
    /// The view fingerprint matched; nothing was examined.
    pub fast_path: bool,
    /// The changes were bulk-built and committed synchronously.
    pub bulk: bool,
    pub added: usize,
    pub updated: usize,
    pub removed: usize,
    pub nulls: usize,
}

impl ReconcileOutcome {
    pub fn changed(&self) -> usize {
        self.added + self.updated + self.removed
    }
}

/// Point-in-time counters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FtsIndexStats {
    /// Alive committed documents.
    pub committed_docs: u64,
    /// Delta entries (upserts + deletes) not yet committed.
    pub delta_entries: usize,
    /// Rows known to the index (docs + NULLs).
    pub known_rows: usize,
    pub null_rows: usize,
    /// Last background commit failure, if any.
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Known {
    Doc(u64),
    Null,
}

/// One uncommitted change, visible to searches until its commit lands.
#[derive(Debug, Clone)]
pub(crate) struct DeltaEntry {
    pub(crate) seq: u64,
    /// `None` = the row has no doc (deleted or NULL): shadows the committed doc.
    pub(crate) doc: Option<Arc<FtsDoc>>,
}

pub(crate) type DeltaMap = HashMap<String, DeltaEntry>;

enum OneChange {
    /// `None` = NULL (no doc); `Some((hash, doc))` = upsert.
    Set(Option<(u64, FtsDoc)>),
    Remove,
}

enum Op {
    Upsert {
        rid: String,
        hash: u64,
        doc: Arc<FtsDoc>,
    },
    Delete {
        rid: String,
    },
}

impl Op {
    fn rid(&self) -> &str {
        match self {
            Op::Upsert { rid, .. } | Op::Delete { rid } => rid,
        }
    }
}

/// What searches read: the committed searcher and the delta, swapped
/// together by the committer.
struct SearchState {
    searcher: Searcher,
    delta: Arc<DeltaMap>,
}

/// Guarded by `Inner::reconcile`: the known map and the op sequence.
struct ReconcileState {
    known: HashMap<String, Known>,
    seq: u64,
}

struct Inner {
    id: u64,
    opts: FtsIndexOptions,
    key: Option<PathBuf>,
    index: Index,
    reader: IndexReader,
    rid_field: Field,
    ver_field: Field,
    text_fields: Arc<[Field]>,
    search: RwLock<SearchState>,
    reconcile: Mutex<ReconcileState>,
    /// `(view fingerprint, op seq at that view)`; cleared *before* new ops
    /// are queued so a racing commit never pairs a stale fingerprint with
    /// newer ops.
    fingerprint: Mutex<Option<(u64, u64)>>,
    pending: Mutex<Vec<(u64, Op)>>,
    /// Touched only on the committer thread.
    writer: Mutex<Option<IndexWriter>>,
    doc_count: AtomicU64,
    /// Highest op seq applied to the writer (committer thread only writes).
    applied_seq: AtomicU64,
    commit_queued: AtomicBool,
    closed: AtomicBool,
    last_error: Mutex<Option<String>>,
}

/// A full-text index handle. Cheap to share as `Arc<FtsIndex>`; dropping the
/// last handle flushes and closes the writer on the committer thread.
pub struct FtsIndex {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for FtsIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FtsIndex")
            .field("dir", &self.inner.key)
            .field("fields", &self.inner.opts.fields)
            .finish_non_exhaustive()
    }
}

// ---------------------------------------------------------------------------
// Registry.
// ---------------------------------------------------------------------------

fn registry() -> &'static Mutex<HashMap<PathBuf, Weak<FtsIndex>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Weak<FtsIndex>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

impl FtsIndex {
    /// Open (or create) an index, reusing a live handle for the same
    /// directory. A payload mismatch wipes and recreates the directory; the
    /// caller's next [`reconcile`](Self::reconcile) rebuilds from rows.
    pub fn open(opts: FtsIndexOptions) -> Result<Arc<FtsIndex>> {
        if opts.fields.is_empty() {
            return Err(FtsError::InvalidParameter(
                "a full-text index needs at least one field".into(),
            ));
        }
        let Some(dir) = opts.dir.clone() else {
            return Ok(Arc::new(FtsIndex {
                inner: Arc::new(Inner::open(opts, None)?),
            }));
        };
        std::fs::create_dir_all(&dir)?;
        let key = std::fs::canonicalize(&dir)?;
        let mut reg = registry().lock();
        if let Some(weak) = reg.get(&key) {
            if let Some(live) = weak.upgrade() {
                if live.inner.opts.effective_spec() != opts.effective_spec() {
                    return Err(FtsError::Index(format!(
                        "full-text index directory {} is open with a different definition",
                        key.display()
                    )));
                }
                return Ok(live);
            }
            // A dropped handle may still have its close queued on the
            // committer (holding the writer lock): let it finish first.
            committer_barrier();
        }
        let index = Arc::new(FtsIndex {
            inner: Arc::new(Inner::open(opts, Some(key.clone()))?),
        });
        reg.insert(key, Arc::downgrade(&index));
        Ok(index)
    }

    /// The options the index was opened with.
    pub fn options(&self) -> &FtsIndexOptions {
        &self.inner.opts
    }

    /// Bring the index in line with the caller's view.
    ///
    /// * `rows` — every row of the view with its indexed-source hash;
    /// * `exclude` — rids whose view version is transaction-private: they
    ///   are neither added, changed nor removed (the caller evaluates them
    ///   exactly and subtracts them from index hits);
    /// * `fingerprint` — optional whole-view fingerprint: equal to the last
    ///   reconciled one ⇒ return immediately;
    /// * `doc_of` — produces the lexemes of a changed row (only called for
    ///   rows whose hash moved).
    pub fn reconcile<'a, I, F>(
        &self,
        rows: I,
        exclude: &dyn Fn(&str) -> bool,
        fingerprint: Option<u64>,
        mut doc_of: F,
    ) -> Result<ReconcileOutcome>
    where
        I: IntoIterator<Item = ViewRow<'a>>,
        F: FnMut(&str) -> FtsDoc,
    {
        let inner = &self.inner;
        inner.check_open()?;
        let mut rs = inner.reconcile.lock();
        inner.check_open()?;
        if let Some(fp) = fingerprint
            && inner.fingerprint.lock().map(|(f, _)| f) == Some(fp)
        {
            return Ok(ReconcileOutcome {
                fast_path: true,
                ..Default::default()
            });
        }
        let mut out = ReconcileOutcome::default();
        let mut excluded_any = false;
        let mut seen: HashSet<&'a str> = HashSet::new();
        // (rid, new known state — `None` = forget the row, op to queue)
        let mut changes: Vec<(String, Option<Known>, Option<Op>)> = Vec::new();
        for row in rows {
            seen.insert(row.rid);
            if exclude(row.rid) {
                excluded_any = true;
                continue;
            }
            let prev = rs.known.get(row.rid).copied();
            match row.hash {
                None => {
                    if prev == Some(Known::Null) {
                        continue;
                    }
                    out.nulls += 1;
                    let op = matches!(prev, Some(Known::Doc(_))).then(|| Op::Delete {
                        rid: row.rid.to_string(),
                    });
                    if op.is_some() {
                        out.removed += 1;
                    }
                    changes.push((row.rid.to_string(), Some(Known::Null), op));
                }
                Some(h) => {
                    if prev == Some(Known::Doc(h)) {
                        continue;
                    }
                    let doc = inner.shape(doc_of(row.rid));
                    match prev {
                        Some(Known::Doc(_)) => out.updated += 1,
                        _ => out.added += 1,
                    }
                    changes.push((
                        row.rid.to_string(),
                        Some(Known::Doc(h)),
                        Some(Op::Upsert {
                            rid: row.rid.to_string(),
                            hash: h,
                            doc: Arc::new(doc),
                        }),
                    ));
                }
            }
        }
        for (rid, k) in rs.known.iter() {
            if seen.contains(rid.as_str()) {
                continue;
            }
            if exclude(rid) {
                excluded_any = true;
                continue;
            }
            let op = matches!(k, Known::Doc(_)).then(|| Op::Delete { rid: rid.clone() });
            if op.is_some() {
                out.removed += 1;
            }
            changes.push((rid.clone(), None, op));
        }

        if changes.is_empty() {
            if let Some(fp) = fingerprint
                && !excluded_any
            {
                *inner.fingerprint.lock() = Some((fp, rs.seq));
            }
            return Ok(out);
        }
        // Invalidate before queueing (see `Inner::fingerprint`).
        *inner.fingerprint.lock() = None;

        let bulk = rs.known.is_empty() && changes.len() >= inner.opts.delta_commit_rows.max(1);
        let mut ops: Vec<(u64, Op)> = Vec::with_capacity(changes.len());
        let mut delta_entries: Vec<(String, DeltaEntry)> = Vec::new();
        for (rid, known, op) in changes {
            if let Some(op) = op {
                rs.seq += 1;
                let seq = rs.seq;
                let doc = match &op {
                    Op::Upsert { doc, .. } => Some(doc.clone()),
                    Op::Delete { .. } => None,
                };
                delta_entries.push((rid.clone(), DeltaEntry { seq, doc }));
                ops.push((seq, op));
            }
            match known {
                Some(k) => rs.known.insert(rid, k),
                None => rs.known.remove(&rid),
            };
        }
        let docs = rs
            .known
            .values()
            .filter(|k| matches!(k, Known::Doc(_)))
            .count() as u64;
        inner.doc_count.store(docs, Ordering::Relaxed);
        let seq_now = rs.seq;

        if bulk {
            out.bulk = true;
            let chunk = inner.opts.delta_commit_rows.max(1);
            let mut ops = ops.into_iter().peekable();
            let mut result = Ok(());
            while result.is_ok() && ops.peek().is_some() {
                inner.pending.lock().extend(ops.by_ref().take(chunk));
                result = submit_wait(inner, JobKind::Apply);
            }
            if result.is_ok() {
                if let Some(fp) = fingerprint
                    && !excluded_any
                {
                    *inner.fingerprint.lock() = Some((fp, seq_now));
                }
                result = submit_wait(inner, JobKind::Commit);
            }
            if let Err(e) = result {
                inner.pending.lock().extend(ops);
                let mut st = inner.search.write();
                let delta = Arc::make_mut(&mut st.delta);
                for (rid, entry) in delta_entries {
                    delta.insert(rid, entry);
                }
                *inner.fingerprint.lock() = None;
                return Err(e);
            }
            return Ok(out);
        }

        let (delta_len, pending_len) = {
            let mut st = inner.search.write();
            let delta = Arc::make_mut(&mut st.delta);
            for (rid, e) in delta_entries {
                delta.insert(rid, e);
            }
            let mut pending = inner.pending.lock();
            pending.extend(ops);
            (delta.len(), pending.len())
        };
        if let Some(fp) = fingerprint
            && !excluded_any
        {
            *inner.fingerprint.lock() = Some((fp, seq_now));
        }
        drop(rs);
        if delta_len.max(pending_len) >= inner.opts.delta_commit_rows.max(1)
            && !inner.commit_queued.swap(true, Ordering::AcqRel)
        {
            submit(inner, JobKind::Commit, None);
        }
        Ok(out)
    }

    /// Insert or replace one row (incremental sync, e.g. native stores).
    /// `doc = None` records a NULL (no doc).
    pub fn upsert(&self, rid: &str, hash: u64, doc: Option<FtsDoc>) -> Result<()> {
        self.apply_one(rid, OneChange::Set(doc.map(|d| (hash, d))))
    }

    /// Remove one row.
    pub fn remove(&self, rid: &str) -> Result<()> {
        self.apply_one(rid, OneChange::Remove)
    }

    fn apply_one(&self, rid: &str, change: OneChange) -> Result<()> {
        let inner = &self.inner;
        inner.check_open()?;
        let mut rs = inner.reconcile.lock();
        inner.check_open()?;
        let prev = rs.known.get(rid).copied();
        let had_doc = matches!(prev, Some(Known::Doc(_)));
        // (new known state, op: None = no index change)
        let (known, op): (Option<Known>, Option<Op>) = match change {
            OneChange::Set(None) => {
                if prev == Some(Known::Null) {
                    return Ok(());
                }
                let op = had_doc.then(|| Op::Delete {
                    rid: rid.to_string(),
                });
                (Some(Known::Null), op)
            }
            OneChange::Set(Some((hash, doc))) => {
                if prev == Some(Known::Doc(hash)) {
                    return Ok(());
                }
                let op = Op::Upsert {
                    rid: rid.to_string(),
                    hash,
                    doc: Arc::new(inner.shape(doc)),
                };
                (Some(Known::Doc(hash)), Some(op))
            }
            OneChange::Remove => {
                if prev.is_none() {
                    return Ok(());
                }
                let op = had_doc.then(|| Op::Delete {
                    rid: rid.to_string(),
                });
                (None, op)
            }
        };
        match known {
            Some(k) => rs.known.insert(rid.to_string(), k),
            None => rs.known.remove(rid),
        };
        let Some(op) = op else {
            return Ok(());
        };
        *inner.fingerprint.lock() = None;
        rs.seq += 1;
        let seq = rs.seq;
        let entry_doc = match &op {
            Op::Upsert { doc, .. } => Some(doc.clone()),
            Op::Delete { .. } => None,
        };
        match (had_doc, matches!(known, Some(Known::Doc(_)))) {
            (false, true) => {
                inner.doc_count.fetch_add(1, Ordering::Relaxed);
            }
            (true, false) => {
                inner.doc_count.fetch_sub(1, Ordering::Relaxed);
            }
            _ => {}
        }
        let (delta_len, pending_len) = {
            let mut st = inner.search.write();
            let delta = Arc::make_mut(&mut st.delta);
            delta.insert(
                rid.to_string(),
                DeltaEntry {
                    seq,
                    doc: entry_doc,
                },
            );
            let mut pending = inner.pending.lock();
            pending.push((seq, op));
            (delta.len(), pending.len())
        };
        drop(rs);
        if delta_len.max(pending_len) >= inner.opts.delta_commit_rows.max(1)
            && !inner.commit_queued.swap(true, Ordering::AcqRel)
        {
            submit(inner, JobKind::Commit, None);
        }
        Ok(())
    }

    /// A consistent search/scoring snapshot (committed searcher + delta).
    pub fn snapshot(&self) -> FtsSnapshot {
        let st = self.inner.search.read();
        FtsSnapshot {
            inner: self.inner.clone(),
            searcher: st.searcher.clone(),
            stats: FtsStats::new(
                Some(st.searcher.clone()),
                st.delta.clone(),
                self.inner.text_fields.clone(),
            ),
            delta: st.delta.clone(),
        }
    }

    /// Row ids matching `plan` (a superset is never needed: this is exact
    /// for the reconciled view).
    pub fn candidates(&self, plan: &Plan) -> Result<HashSet<String>> {
        self.snapshot().candidates(plan)
    }

    /// The `k` best-scoring row ids (BM25, ties by row id).
    pub fn top_k(&self, plan: &Plan, k: usize) -> Result<Vec<(String, f32)>> {
        self.snapshot().top_k(plan, k)
    }

    /// Point-in-time counters.
    pub fn stats(&self) -> FtsIndexStats {
        let (committed_docs, delta_entries) = {
            let st = self.inner.search.read();
            (st.searcher.num_docs(), st.delta.len())
        };
        let (known_rows, null_rows) = {
            let rs = self.inner.reconcile.lock();
            (
                rs.known.len(),
                rs.known.values().filter(|k| **k == Known::Null).count(),
            )
        };
        FtsIndexStats {
            committed_docs,
            delta_entries,
            known_rows,
            null_rows,
            last_error: self.inner.last_error.lock().clone(),
        }
    }

    /// Commit every pending change now and wait for it to be searchable.
    pub fn flush(&self) -> Result<()> {
        self.inner.check_open()?;
        submit_wait(&self.inner, JobKind::Commit)
    }

    /// Flush, close the writer (waiting for merges) and release the
    /// directory. Further use of this handle errors.
    pub fn close(&self) -> Result<()> {
        let _admission = self.inner.reconcile.lock();
        if self.inner.closed.load(Ordering::Acquire) {
            return Ok(());
        }
        let r = submit_wait(&self.inner, JobKind::Close);
        self.unregister();
        r
    }

    fn unregister(&self) {
        if let Some(key) = &self.inner.key {
            let mut reg = registry().lock();
            if reg.get(key).is_some_and(|w| {
                w.upgrade()
                    .is_none_or(|l| Arc::ptr_eq(&l.inner, &self.inner))
            }) {
                reg.remove(key);
            }
        }
    }
}

impl Drop for FtsIndex {
    fn drop(&mut self) {
        if !self.inner.closed.load(Ordering::Acquire) {
            submit(&self.inner, JobKind::Close, None);
        }
    }
}

// ---------------------------------------------------------------------------
// Snapshot: search + scoring.
// ---------------------------------------------------------------------------

/// A consistent view for searching and per-row scoring. The index path
/// ([`Self::top_k`]) and the per-row path ([`Self::prepare`] +
/// [`Prepared::score`]) use the same statistics, so their scores agree.
pub struct FtsSnapshot {
    inner: Arc<Inner>,
    searcher: Searcher,
    stats: FtsStats,
    delta: Arc<DeltaMap>,
}

impl FtsSnapshot {
    pub fn stats(&self) -> &FtsStats {
        &self.stats
    }

    /// Uncommitted delta entries in this snapshot.
    pub fn delta_len(&self) -> usize {
        self.delta.len()
    }

    /// Compile a plan for per-row scoring under this snapshot's statistics.
    pub fn prepare(&self, plan: &Plan) -> Result<Prepared> {
        self.check_plan(plan)?;
        Prepared::with_stats(plan, &self.stats)
    }

    fn check_plan(&self, plan: &Plan) -> Result<()> {
        if let Some(f) = plan.max_field()
            && f as usize >= self.inner.text_fields.len()
        {
            return Err(FtsError::InvalidParameter(format!(
                "full-text field ordinal {f} out of range"
            )));
        }
        Ok(())
    }

    /// Exact matching row ids: committed hits not shadowed by the delta,
    /// plus matching delta docs.
    pub fn candidates(&self, plan: &Plan) -> Result<HashSet<String>> {
        self.check_plan(plan)?;
        let query = self.inner.compile(plan);
        let searcher = &self.searcher;
        let hits = searcher.search(query.as_ref(), &DocSetCollector)?;
        let mut out = HashSet::with_capacity(hits.len());
        let mut rids = RidResolver::new(searcher, self.inner.rid_field);
        for addr in hits {
            let rid = rids.resolve(addr)?;
            if !self.delta.contains_key(&rid) {
                out.insert(rid);
            }
        }
        let prepared = Prepared::new(plan);
        for (rid, e) in self.delta.iter() {
            if let Some(doc) = &e.doc
                && prepared.matches(&doc_view(doc))
            {
                out.insert(rid.clone());
            }
        }
        Ok(out)
    }

    /// The `k` best `(rid, score)` pairs, score descending, ties by rid.
    pub fn top_k(&self, plan: &Plan, k: usize) -> Result<Vec<(String, f32)>> {
        self.check_plan(plan)?;
        if k == 0 {
            return Ok(Vec::new());
        }
        let query = self.inner.compile(plan);
        let searcher = &self.searcher;
        // Delta entries can shadow at most delta.len() committed hits.
        let limit = k.saturating_add(self.delta.len());
        let collector = RidTopDocs { limit };
        let hits =
            searcher.search_with_statistics_provider(query.as_ref(), &collector, &self.stats)?;
        let mut rids = RidResolver::new(searcher, self.inner.rid_field);
        let mut out: Vec<(String, f32)> = Vec::new();
        for (score, addr) in hits {
            let rid = rids.resolve(addr)?;
            if !self.delta.contains_key(&rid) {
                out.push((rid, score));
            }
        }
        if !self.delta.is_empty() {
            let prepared = Prepared::with_stats(plan, &self.stats)?;
            for (rid, e) in self.delta.iter() {
                if let Some(doc) = &e.doc
                    && let Some(s) = prepared.score(&doc_view(doc))
                {
                    out.push((rid.clone(), s));
                }
            }
        }
        out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        out.truncate(k);
        Ok(out)
    }
}

// String ordinals are lexicographically ordered within a segment. Keeping
// its best `limit` hits is sufficient for the global best `limit`, even
// though ordinals from different segments cannot be compared directly.
struct RidTopDocs {
    limit: usize,
}

struct RankedHit {
    score: f32,
    ord: u64,
    doc: u32,
}

impl PartialEq for RankedHit {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for RankedHit {}
impl PartialOrd for RankedHit {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for RankedHit {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other
            .score
            .total_cmp(&self.score)
            .then_with(|| self.ord.cmp(&other.ord))
            .then_with(|| self.doc.cmp(&other.doc))
    }
}

struct RidSegmentCollector {
    limit: usize,
    segment: u32,
    column: tantivy::columnar::StrColumn,
    hits: BinaryHeap<RankedHit>,
    missing: bool,
}

impl SegmentCollector for RidSegmentCollector {
    type Fruit = (bool, Vec<(f32, DocAddress)>);

    fn collect(&mut self, doc: u32, score: f32) {
        let Some(ord) = self.column.term_ords(doc).next() else {
            self.missing = true;
            return;
        };
        let hit = RankedHit { score, ord, doc };
        if self.hits.len() < self.limit {
            self.hits.push(hit);
        } else if self.hits.peek().is_some_and(|worst| hit < *worst) {
            self.hits.pop();
            self.hits.push(hit);
        }
    }

    fn harvest(self) -> Self::Fruit {
        (
            self.missing,
            self.hits
                .into_iter()
                .map(|hit| (hit.score, DocAddress::new(self.segment, hit.doc)))
                .collect(),
        )
    }
}

impl Collector for RidTopDocs {
    type Fruit = Vec<(f32, DocAddress)>;
    type Child = RidSegmentCollector;

    fn for_segment(
        &self,
        segment: u32,
        reader: &tantivy::SegmentReader,
    ) -> tantivy::Result<Self::Child> {
        let column = reader.fast_fields().str(F_RID)?.ok_or_else(|| {
            tantivy::TantivyError::InvalidArgument("rid fast column missing".into())
        })?;
        Ok(RidSegmentCollector {
            limit: self.limit,
            segment,
            column,
            hits: BinaryHeap::new(),
            missing: false,
        })
    }

    fn requires_scoring(&self) -> bool {
        true
    }

    fn merge_fruits(
        &self,
        fruits: Vec<<Self::Child as SegmentCollector>::Fruit>,
    ) -> tantivy::Result<Self::Fruit> {
        let mut hits = Vec::new();
        for (missing, segment_hits) in fruits {
            if missing {
                return Err(tantivy::TantivyError::InvalidArgument(
                    "document without rid".into(),
                ));
            }
            hits.extend(segment_hits);
        }
        Ok(hits)
    }
}

/// Borrow a doc as the evaluator's per-field view.
pub fn doc_view(doc: &FtsDoc) -> Vec<&[super::Lexeme]> {
    doc.view()
}

/// Maps hit addresses to row ids through the `rid` fast column.
struct RidResolver<'s> {
    searcher: &'s Searcher,
    field_name: String,
    columns: HashMap<u32, tantivy::columnar::StrColumn>,
    buf: String,
}

impl<'s> RidResolver<'s> {
    fn new(searcher: &'s Searcher, rid_field: Field) -> Self {
        let field_name = searcher.schema().get_field_name(rid_field).to_string();
        RidResolver {
            searcher,
            field_name,
            columns: HashMap::new(),
            buf: String::new(),
        }
    }

    fn resolve(&mut self, addr: DocAddress) -> Result<String> {
        if !self.columns.contains_key(&addr.segment_ord) {
            let col = self
                .searcher
                .segment_reader(addr.segment_ord)
                .fast_fields()
                .str(&self.field_name)?
                .ok_or_else(|| FtsError::Index("rid fast column missing".into()))?;
            self.columns.insert(addr.segment_ord, col);
        }
        let col = &self.columns[&addr.segment_ord];
        let ord = col
            .term_ords(addr.doc_id)
            .next()
            .ok_or_else(|| FtsError::Index("document without rid".into()))?;
        self.buf.clear();
        col.ord_to_str(ord, &mut self.buf)?;
        Ok(self.buf.clone())
    }
}

// ---------------------------------------------------------------------------
// Inner: open, schema, compile, commit.
// ---------------------------------------------------------------------------

fn build_schema(n_fields: usize, config: TsConfig) -> (Schema, Field, Field, Vec<Field>) {
    let mut b = Schema::builder();
    let rid = b.add_text_field(F_RID, STRING | FAST);
    let ver = b.add_u64_field(F_VER, FAST);
    let text_opts = TextOptions::default().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer(&tokenizer_name(config))
            .set_index_option(IndexRecordOption::WithFreqsAndPositions)
            .set_fieldnorms(true),
    );
    let fields = (0..n_fields)
        .map(|i| b.add_text_field(&text_field_name(i), text_opts.clone()))
        .collect();
    (b.build(), rid, ver, fields)
}

fn read_payload(index: &Index) -> Option<Payload> {
    let metas = index.load_metas().ok()?;
    serde_json::from_str(metas.payload.as_deref()?).ok()
}

/// Remove an index directory, falling back to moving it aside when the
/// platform refuses to delete open files (Windows).
fn wipe_dir(dir: &Path) -> Result<()> {
    if let Err(e) = std::fs::remove_dir_all(dir) {
        if !dir.exists() {
            return Ok(());
        }
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mut trash = dir.as_os_str().to_owned();
        trash.push(format!(".trash-{nanos}"));
        let trash = PathBuf::from(trash);
        std::fs::rename(dir, &trash).map_err(|_| {
            FtsError::Index(format!(
                "cannot remove stale full-text index {}: {e}",
                dir.display()
            ))
        })?;
        let _ = std::fs::remove_dir_all(&trash);
    }
    Ok(())
}

impl Inner {
    fn open(opts: FtsIndexOptions, key: Option<PathBuf>) -> Result<Inner> {
        let (schema, rid_field, ver_field, text_fields) =
            build_schema(opts.fields.len(), opts.config);
        let want = Payload {
            format: INDEX_FORMAT_VERSION,
            analyzer_version: ANALYZER_VERSION,
            spec_hash: opts.effective_spec(),
            fingerprint: None,
            rows: 0,
        };
        let (index, payload) = match &key {
            None => (Index::create_in_ram(schema.clone()), None),
            Some(dir) => Self::open_dir(dir, &schema, &want)?,
        };
        index.tokenizers().register(
            &tokenizer_name(opts.config),
            tantivy::tokenizer::TextAnalyzer::from(AnalyzerTokenizer::new(opts.config)),
        );
        let reader: IndexReader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()?;
        let searcher = reader.searcher();
        let known = load_known(&searcher, F_RID, F_VER)?;
        let doc_count = known.len() as u64;
        let fingerprint = payload.and_then(|p| p.fingerprint).map(|fp| (fp, 0));
        Ok(Inner {
            id: next_id(),
            opts,
            key,
            index,
            reader,
            rid_field,
            ver_field,
            text_fields: text_fields.into(),
            search: RwLock::new(SearchState {
                searcher,
                delta: Arc::new(HashMap::new()),
            }),
            reconcile: Mutex::new(ReconcileState { known, seq: 0 }),
            fingerprint: Mutex::new(fingerprint),
            pending: Mutex::new(Vec::new()),
            writer: Mutex::new(None),
            doc_count: AtomicU64::new(doc_count),
            applied_seq: AtomicU64::new(0),
            commit_queued: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            last_error: Mutex::new(None),
        })
    }

    /// Open an on-disk index, wiping it when its identity does not match.
    fn open_dir(dir: &Path, schema: &Schema, want: &Payload) -> Result<(Index, Option<Payload>)> {
        let mmap = MmapDirectory::open(dir).map_err(|e| FtsError::Index(e.to_string()))?;
        let exists = Index::exists(&mmap).unwrap_or(false);
        if exists {
            match Index::open(mmap) {
                Ok(index) => {
                    let payload = read_payload(&index);
                    let same_schema = index.schema() == *schema;
                    let matches = payload.as_ref().is_some_and(|p| {
                        p.format == want.format
                            && p.analyzer_version == want.analyzer_version
                            && p.spec_hash == want.spec_hash
                    });
                    if matches && same_schema {
                        return Ok((index, payload));
                    }
                    tracing::info!(
                        dir = %dir.display(),
                        "fts: index identity changed (format/analyzer/spec); rebuilding"
                    );
                    // Take the writer lock first: fails if another process
                    // owns the index, instead of deleting under it.
                    let writer: IndexWriter =
                        index.writer_with_options(writer_options(MIN_WRITER_MEMORY_BYTES))?;
                    writer.wait_merging_threads()?;
                    drop(index);
                }
                Err(e) => {
                    tracing::warn!(dir = %dir.display(), error = %e, "fts: unreadable index; rebuilding");
                }
            }
            wipe_dir(dir)?;
            std::fs::create_dir_all(dir)?;
        }
        let mmap = MmapDirectory::open(dir).map_err(|e| FtsError::Index(e.to_string()))?;
        let index = Index::create(mmap, schema.clone(), IndexSettings::default())?;
        Ok((index, None))
    }

    /// Fit a caller document to the schema (field count) and enforce the
    /// lexeme invariants.
    fn shape(&self, mut doc: FtsDoc) -> FtsDoc {
        doc.fields.resize_with(self.text_fields.len(), Vec::new);
        doc.normalize();
        doc
    }

    fn check_open(&self) -> Result<()> {
        if self.closed.load(Ordering::Acquire) {
            return Err(FtsError::Index("full-text index is closed".into()));
        }
        Ok(())
    }

    fn term(&self, field: u32, word: &str) -> Term {
        Term::from_field_text(self.text_fields[field as usize], word)
    }

    /// Compile a plan into a tantivy query (see the table on [`Plan`]).
    fn compile(&self, plan: &Plan) -> Box<dyn Query> {
        self.compile_in(plan, false)
    }

    /// `negated`: inside a `MustNot` subtree. tantivy 0.27's `Exclude`
    /// probes its exclusion scorer with `seek_danger(target)` for targets
    /// *below* the scorer's current doc, which `PhraseScorer` rejects with
    /// a `debug_assert!` (release builds answer correctly). A phrase there
    /// is therefore compiled as a two-arm union of itself: the union scorer
    /// uses the default, target-agnostic `seek_danger`, and scores are
    /// irrelevant under `MustNot`.
    fn compile_in(&self, plan: &Plan, negated: bool) -> Box<dyn Query> {
        match plan {
            Plan::Term { field, word } => Box::new(TermQuery::new(
                self.term(*field, word),
                IndexRecordOption::WithFreqs,
            )),
            Plan::Phrase { field, terms } if terms.len() >= 2 => {
                let phrase = || -> Box<dyn Query> {
                    Box::new(PhraseQuery::new_with_offset(
                        terms
                            .iter()
                            .map(|(off, w)| (*off, self.term(*field, w)))
                            .collect(),
                    ))
                };
                if negated {
                    Box::new(BooleanQuery::new(vec![
                        (Occur::Should, phrase()),
                        (Occur::Should, phrase()),
                    ]))
                } else {
                    phrase()
                }
            }
            Plan::Phrase { field, terms } => {
                // `new_with_offset` panics below two terms.
                let word = terms.first().map(|(_, w)| w.as_str()).unwrap_or("");
                Box::new(TermQuery::new(
                    self.term(*field, word),
                    IndexRecordOption::WithFreqs,
                ))
            }
            Plan::Prefix { field, prefix } => {
                let lower = Bound::Included(self.term(*field, prefix));
                let upper = match prefix_successor(prefix.as_bytes()) {
                    Some(succ) => {
                        let mut t = self.term(*field, "");
                        t.append_bytes(&succ);
                        Bound::Excluded(t)
                    }
                    None => Bound::Unbounded,
                };
                Box::new(InvertedIndexRangeQuery::new(lower, upper))
            }
            Plan::Fuzzy {
                field,
                word,
                distance,
            } => Box::new(FuzzyTermQuery::new(
                self.term(*field, word),
                *distance,
                true,
            )),
            Plan::All => Box::new(AllQuery),
            Plan::Bool {
                must,
                should,
                must_not,
            } => {
                let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();
                clauses.extend(
                    must.iter()
                        .map(|p| (Occur::Must, self.compile_in(p, negated))),
                );
                clauses.extend(
                    should
                        .iter()
                        .map(|p| (Occur::Should, self.compile_in(p, negated))),
                );
                clauses.extend(
                    must_not
                        .iter()
                        .map(|p| (Occur::MustNot, self.compile_in(p, true))),
                );
                Box::new(BooleanQuery::new(clauses))
            }
            Plan::Boost(child, b) => Box::new(BoostQuery::new(self.compile_in(child, negated), *b)),
        }
    }

    fn to_tantivy(&self, rid: &str, hash: u64, doc: &FtsDoc) -> TantivyDocument {
        let mut d = TantivyDocument::new();
        d.add_text(self.rid_field, rid);
        d.add_u64(self.ver_field, hash);
        for (ord, field) in self.text_fields.iter().enumerate() {
            let tokens = doc
                .fields
                .get(ord)
                .map(|l| tokens_for(l))
                .unwrap_or_default();
            if !tokens.is_empty() {
                d.add_pre_tokenized_text(
                    *field,
                    PreTokenizedString {
                        text: String::new(),
                        tokens,
                    },
                );
            }
        }
        d
    }

    fn payload_json(&self, fingerprint: Option<u64>) -> String {
        serde_json::to_string(&Payload {
            format: INDEX_FORMAT_VERSION,
            analyzer_version: ANALYZER_VERSION,
            spec_hash: self.opts.effective_spec(),
            fingerprint,
            rows: self.doc_count.load(Ordering::Relaxed),
        })
        .expect("payload serializes")
    }
}

/// One token per `(lexeme, position)` sorted by position; a positionless
/// lexeme is one token at position 0; oversized lexemes are skipped (tantivy
/// would drop them anyway, and the evaluator ignores them alike).
fn tokens_for(lexemes: &[super::Lexeme]) -> Vec<Token> {
    let mut pairs: Vec<(u16, &str)> = Vec::new();
    for lex in lexemes.iter().filter(|l| indexable(&l.word)) {
        if lex.positions.is_empty() {
            pairs.push((0, &lex.word));
        } else {
            pairs.extend(lex.positions.iter().map(|p| (*p, lex.word.as_str())));
        }
    }
    pairs.sort_unstable();
    pairs
        .into_iter()
        .map(|(p, w)| Token {
            offset_from: 0,
            offset_to: 0,
            position: usize::from(p),
            text: w.to_string(),
            position_length: 1,
        })
        .collect()
}

/// The smallest byte string greater than every string with this prefix
/// (`None`: no upper bound).
fn prefix_successor(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut v = prefix.to_vec();
    while let Some(last) = v.pop() {
        if last < u8::MAX {
            v.push(last + 1);
            return Some(v);
        }
    }
    None
}

/// `rid → Known::Doc(ver)` for every alive committed document.
fn load_known(searcher: &Searcher, rid: &str, ver: &str) -> Result<HashMap<String, Known>> {
    let mut known = HashMap::new();
    let mut buf = String::new();
    for reader in searcher.segment_readers() {
        let ff = reader.fast_fields();
        let Some(rids) = ff.str(rid)? else { continue };
        let vers = ff.u64(ver)?;
        let alive = reader.alive_bitset();
        for doc in 0..reader.max_doc() {
            if alive.is_some_and(|a| a.is_deleted(doc)) {
                continue;
            }
            let Some(ord) = rids.term_ords(doc).next() else {
                continue;
            };
            buf.clear();
            rids.ord_to_str(ord, &mut buf)?;
            let v = vers.first(doc).unwrap_or(0);
            known.insert(buf.clone(), Known::Doc(v));
        }
    }
    Ok(known)
}

fn writer_options(budget: usize) -> IndexWriterOptions {
    IndexWriterOptions::builder()
        .memory_budget_per_thread(budget.max(MIN_WRITER_MEMORY_BYTES))
        .num_worker_threads(1)
        .num_merge_threads(1)
        .build()
}

// ---------------------------------------------------------------------------
// Committer.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobKind {
    /// Apply pending ops to the writer without committing (bulk build).
    Apply,
    /// Apply pending ops and commit.
    Commit,
    /// Commit, then close the writer and mark the index closed.
    Close,
    /// No-op used to wait for earlier jobs.
    Barrier,
}

struct Job {
    inner: Option<Arc<Inner>>,
    kind: JobKind,
    reply: Option<mpsc::Sender<Result<()>>>,
}

fn committer() -> &'static Mutex<mpsc::Sender<Job>> {
    static TX: OnceLock<Mutex<mpsc::Sender<Job>>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("guardian-fts-committer".into())
            .spawn(move || Committer::default().run(rx))
            .expect("spawn full-text committer thread");
        Mutex::new(tx)
    })
}

fn submit(inner: &Arc<Inner>, kind: JobKind, reply: Option<mpsc::Sender<Result<()>>>) {
    let job = Job {
        inner: Some(inner.clone()),
        kind,
        reply,
    };
    if committer().lock().send(job).is_err() {
        tracing::error!("fts: committer thread is gone");
    }
}

fn submit_wait(inner: &Arc<Inner>, kind: JobKind) -> Result<()> {
    let (tx, rx) = mpsc::channel();
    submit(inner, kind, Some(tx));
    rx.recv()
        .map_err(|_| FtsError::Index("full-text committer thread is gone".into()))?
}

fn committer_barrier() {
    let (tx, rx) = mpsc::channel();
    let job = Job {
        inner: None,
        kind: JobKind::Barrier,
        reply: Some(tx),
    };
    if committer().lock().send(job).is_ok() {
        let _ = rx.recv();
    }
}

/// Process-wide maximum of simultaneously open writers.
static MAX_OPEN_WRITERS: AtomicU64 = AtomicU64::new(DEFAULT_MAX_OPEN_WRITERS as u64);

/// Set the process-wide cap on open tantivy writers (minimum 1).
pub fn set_max_open_writers(n: usize) {
    MAX_OPEN_WRITERS.store(n.max(1) as u64, Ordering::Relaxed);
}

#[derive(Default)]
struct Committer {
    /// `(index id, handle, last use tick)` of indexes with an open writer.
    open: Vec<(u64, Weak<Inner>, u64)>,
    tick: u64,
}

impl Committer {
    fn run(mut self, rx: mpsc::Receiver<Job>) {
        while let Ok(job) = rx.recv() {
            let result = match (&job.inner, job.kind) {
                (_, JobKind::Barrier) | (None, _) => Ok(()),
                (Some(inner), JobKind::Apply) => self.apply(inner),
                (Some(inner), JobKind::Commit) => self.commit(inner),
                (Some(inner), JobKind::Close) => self.close(inner),
            };
            if let (Err(e), Some(inner)) = (&result, &job.inner) {
                tracing::warn!(error = %e, kind = ?job.kind, "fts: background index job failed");
                *inner.last_error.lock() = Some(e.to_string());
            }
            if let Some(reply) = job.reply {
                let _ = reply.send(result);
            }
            self.open.retain(|(_, w, _)| w.strong_count() > 0);
        }
    }

    fn touch(&mut self, inner: &Arc<Inner>) {
        self.tick += 1;
        let tick = self.tick;
        if let Some(e) = self.open.iter_mut().find(|e| e.0 == inner.id) {
            e.2 = tick;
        } else {
            self.open.push((inner.id, Arc::downgrade(inner), tick));
        }
    }

    /// Ensure `inner` has an open writer, closing the coldest other writer
    /// when the cap is reached.
    fn ensure_writer(&mut self, inner: &Arc<Inner>) -> Result<()> {
        if inner.writer.lock().is_some() {
            self.touch(inner);
            return Ok(());
        }
        let cap = MAX_OPEN_WRITERS.load(Ordering::Relaxed) as usize;
        while self.open.iter().filter(|e| e.0 != inner.id).count() >= cap {
            let Some(pos) = self
                .open
                .iter()
                .enumerate()
                .filter(|(_, e)| e.0 != inner.id)
                .min_by_key(|(_, e)| e.2)
                .map(|(i, _)| i)
            else {
                break;
            };
            let (_, weak, _) = self.open.remove(pos);
            if let Some(cold) = weak.upgrade() {
                if let Err(e) = self.commit_inner(&cold) {
                    *cold.last_error.lock() = Some(e.to_string());
                }
                if let Some(w) = cold.writer.lock().take() {
                    w.wait_merging_threads()?;
                }
            }
        }
        let writer = inner
            .index
            .writer_with_options(writer_options(inner.opts.writer_memory_bytes))?;
        *inner.writer.lock() = Some(writer);
        self.touch(inner);
        Ok(())
    }

    /// Move pending ops into the writer (no commit).
    fn apply(&mut self, inner: &Arc<Inner>) -> Result<()> {
        let ops = std::mem::take(&mut *inner.pending.lock());
        if ops.is_empty() {
            return Ok(());
        }
        if let Err(e) = self.ensure_writer(inner) {
            inner.pending.lock().splice(0..0, ops);
            return Err(e);
        }
        let guard = inner.writer.lock();
        let writer = guard.as_ref().expect("writer ensured");
        let mut ops = ops.into_iter();
        while let Some((seq, op)) = ops.next() {
            writer.delete_term(Term::from_field_text(inner.rid_field, op.rid()));
            if let Op::Upsert { rid, hash, doc } = &op {
                if let Err(e) = writer.add_document(inner.to_tantivy(rid, *hash, doc)) {
                    let mut pending = inner.pending.lock();
                    pending.splice(0..0, std::iter::once((seq, op)).chain(ops));
                    return Err(e.into());
                }
            }
            inner.applied_seq.store(seq, Ordering::Release);
        }
        Ok(())
    }

    fn commit(&mut self, inner: &Arc<Inner>) -> Result<()> {
        inner.commit_queued.store(false, Ordering::Release);
        if inner.closed.load(Ordering::Acquire) {
            return Ok(());
        }
        self.commit_inner(inner)
    }

    fn commit_inner(&mut self, inner: &Arc<Inner>) -> Result<()> {
        self.apply(inner)?;
        let mut guard = inner.writer.lock();
        let Some(writer) = guard.as_mut() else {
            return Ok(()); // nothing was ever written
        };
        let applied = inner.applied_seq.load(Ordering::Acquire);
        // A stored `(fp, seq)` proves no op newer than `seq` was queued
        // (queueing clears it first), so it describes this commit exactly
        // when every op up to `seq` is applied.
        let fingerprint = inner
            .fingerprint
            .lock()
            .filter(|(_, seq)| *seq <= applied)
            .map(|(fp, _)| fp);
        let mut prepared = writer.prepare_commit()?;
        prepared.set_payload(&inner.payload_json(fingerprint));
        prepared.commit()?;
        drop(guard);
        inner.reader.reload()?;
        let searcher = inner.reader.searcher();
        let mut st = inner.search.write();
        st.searcher = searcher;
        if st.delta.values().any(|e| e.seq <= applied) {
            Arc::make_mut(&mut st.delta).retain(|_, e| e.seq > applied);
        }
        Ok(())
    }

    fn close(&mut self, inner: &Arc<Inner>) -> Result<()> {
        if inner.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        let committed = self.commit_inner(inner);
        let closed = match inner.writer.lock().take() {
            Some(w) => w.wait_merging_threads().map_err(FtsError::from),
            None => Ok(()),
        };
        self.open.retain(|e| e.0 != inner.id);
        committed.and(closed)
    }
}

#[cfg(test)]
mod correctness_tests {
    use super::*;

    fn index() -> Arc<FtsIndex> {
        FtsIndex::open(FtsIndexOptions::new(
            vec!["text".into()],
            TsConfig::Simple,
            1,
        ))
        .unwrap()
    }

    #[test]
    fn excluded_absent_row_does_not_publish_fingerprint() {
        let index = index();
        index
            .upsert("old", 1, Some(FtsDoc::single(vec![])))
            .unwrap();
        index
            .reconcile([], &|rid| rid == "old", Some(42), |_| unreachable!())
            .unwrap();
        let outcome = index
            .reconcile([], &|_| false, Some(42), |_| unreachable!())
            .unwrap();
        assert!(!outcome.fast_path);
        assert_eq!(outcome.removed, 1);
    }

    #[test]
    fn failed_writer_open_preserves_pending() {
        let index = index();
        let writer: IndexWriter = index
            .inner
            .index
            .writer_with_options(writer_options(MIN_WRITER_MEMORY_BYTES))
            .unwrap();
        index.upsert("a", 1, Some(FtsDoc::single(vec![]))).unwrap();
        assert!(index.flush().is_err());
        assert_eq!(index.inner.pending.lock().len(), 1);
        assert_eq!(index.inner.applied_seq.load(Ordering::Acquire), 0);
        writer.wait_merging_threads().unwrap();
        index.flush().unwrap();
        assert_eq!(index.stats().committed_docs, 1);
    }

    #[test]
    fn close_drains_and_rejects_later_mutations() {
        let index = index();
        index.upsert("a", 1, Some(FtsDoc::single(vec![]))).unwrap();
        index.close().unwrap();
        assert_eq!(index.stats().committed_docs, 1);
        assert!(index.upsert("b", 2, Some(FtsDoc::single(vec![]))).is_err());
        assert!(
            index
                .reconcile([], &|_| false, None, |_| unreachable!())
                .is_err()
        );
    }

    #[test]
    fn equal_score_order_and_document_counts() {
        let index = index();
        for rid in ["z", "a"] {
            index.upsert(rid, 1, Some(FtsDoc::single(vec![]))).unwrap();
        }
        for flushed in [false, true] {
            if flushed {
                index.flush().unwrap();
            }
            assert_eq!(index.top_k(&Plan::All, 1).unwrap()[0].0, "a");
            let hits = index.top_k(&Plan::All, 2).unwrap();
            assert_eq!(
                hits.iter().map(|h| h.0.as_str()).collect::<Vec<_>>(),
                ["a", "z"]
            );
            // SQL offset pages request offset + limit and discard the prefix.
            assert_eq!(
                hits.iter()
                    .skip(1)
                    .take(1)
                    .map(|h| h.0.as_str())
                    .collect::<Vec<_>>(),
                ["z"]
            );
        }
        assert_eq!(index.inner.doc_count.load(Ordering::Relaxed), 2);
        index.upsert("a", 2, None).unwrap();
        index.remove("z").unwrap();
        assert_eq!(index.inner.doc_count.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn repeated_updates_trigger_commit() {
        let mut opts = FtsIndexOptions::new(vec!["text".into()], TsConfig::Simple, 1);
        opts.delta_commit_rows = 4;
        let index = FtsIndex::open(opts).unwrap();
        for hash in 0..4 {
            index
                .upsert("a", hash, Some(FtsDoc::single(vec![])))
                .unwrap();
        }
        committer_barrier();
        assert!(index.inner.pending.lock().is_empty());
        assert_eq!(index.stats().committed_docs, 1);
    }
}
