//! Native full-text indexes over a document store (RFC 0006 §5, feature
//! `fts-index`).
//!
//! [`StoreTextIndexer`] owns one [`FtsIndex`] per [`TextIndexSpec`] and keeps
//! it in line with the store's in-memory mirror ([`DocumentStoreIndex`]):
//!
//! * **Incremental path.** Every change to the mirror — local writes through
//!   any write method, and peer replication through the incremental refresh —
//!   is followed by [`StoreTextIndexer::sync_keys`] with the touched keys.
//!   Each index re-reads the *current* mirror entry of every key under its
//!   apply lock, so concurrent writers converge on the mirror's final state
//!   whatever order their notifications land in.
//! * **Catch-up path.** [`StoreTextIndexer::ensure`] reconciles the index
//!   against the mirror's `key → content hash` map (the same BLAKE3 hash
//!   iroh-docs addresses content by), so only documents whose stored bytes
//!   changed since the index last saw them are re-analyzed. On a clean
//!   restart the persisted fingerprint skips even the diff.
//!
//! The row version fed to the engine is the content hash truncated to 64
//! bits. Documents are decoded with the store's payload codec and parsed as
//! JSON; a document that cannot be decoded or parsed is indexed as an empty
//! document (it matches only pure negations), so reconcile does not churn on
//! it.
//!
//! # Location
//!
//! `<instance dir>/fts/<namespace id hex>/<index name>/`. The instance
//! directory is shared by every store, hence the namespace component. Stores
//! with a payload codec keep their indexes in RAM unless the spec sets
//! `store_on_disk = Some(true)`: an inverted index on disk is plaintext.
//!
//! # Commits
//!
//! Changes are searchable immediately (the engine's in-memory delta). A
//! debounce task flushes dirty indexes every [`COMMIT_DEBOUNCE`]; `close()`
//! flushes synchronously and `drop()` deletes the files.

use super::DocumentStoreIndex;
use crate::fts::query::Leaf;
use crate::fts::tokenizer::AnalyzerTokenizer;
use crate::fts::{
    FtsDoc, FtsError, FtsIndex, FtsIndexOptions, FtsIndexStats, FtsQuery, Lexeme, ParseOptions,
    Plan, Prepared, ReconcileOutcome, ViewRow, hash64, parse_query,
};
use crate::guardian::error::{GuardianError, Result};
use crate::stores::payload_codec::{RecordCtx, SharedPayloadCodec, is_identity};
use crate::text::analyzer::{self, TsConfig, resolve_config};
use crate::traits::{SearchHit, SearchOptions, TextIndexSpec};
use parking_lot::{Mutex, RwLock};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;
use tracing::{debug, warn};

/// How often dirty indexes are committed in the background.
pub const COMMIT_DEBOUNCE: Duration = Duration::from_millis(500);

/// Longest snippet fragment, in characters.
const SNIPPET_MAX_CHARS: usize = 160;

/// Instance directories that mean "no persistent storage".
const IN_MEMORY_DIR: &str = "./GuardianDB/in-memory";

/// Counters for one native index (diagnostics and tests).
#[derive(Debug, Clone)]
pub struct TextIndexStats {
    /// Engine counters.
    pub engine: FtsIndexStats,
    /// What the last open-time reconcile did (`added + updated` is the
    /// number of documents re-analyzed; `fast_path` means the persisted
    /// fingerprint matched and nothing was examined).
    pub last_reconcile: ReconcileOutcome,
    /// Documents analyzed by this index handle since it was opened, on
    /// every path (reconcile and incremental).
    pub docs_analyzed: u64,
    /// The index directory, `None` for a RAM index.
    pub dir: Option<PathBuf>,
}

/// The engine handle of one index, shared across spec updates that keep its
/// identity (boost changes swap the [`TextIndex`] but keep the engine).
struct Engine {
    fts: Arc<FtsIndex>,
    dir: Option<PathBuf>,
    spec_hash: u64,
    /// Serializes "read mirror entry → apply to the engine".
    apply: Mutex<()>,
    analyzed: AtomicU64,
    last_reconcile: Mutex<ReconcileOutcome>,
}

/// One active index: its definition, the query-name tables and the engine.
struct TextIndex {
    spec: TextIndexSpec,
    config: TsConfig,
    /// JSON pointer per field ordinal.
    pointers: Vec<String>,
    /// Names accepted by `field:` (full dotted path and unique last segment).
    names: Vec<String>,
    /// Field ordinal of each entry in `names`.
    name_field: Vec<u32>,
    /// `(field ordinal, boost)` for unscoped query leaves.
    defaults: Vec<(u32, f32)>,
    engine: Arc<Engine>,
}

/// Shared decoding context: the mirror plus how to recover plaintext.
struct Source {
    mirror: Arc<DocumentStoreIndex>,
    codec: SharedPayloadCodec,
    address: String,
}

impl Source {
    /// Decode and parse the stored bytes of `key` (`None`: undecodable or
    /// not JSON).
    fn decode(&self, key: &str, stored: &[u8]) -> Option<Value> {
        let ctx = RecordCtx::new(&self.address, key);
        let plain = self.codec.decode(&ctx, stored).ok()?;
        serde_json::from_slice(&plain).ok()
    }

    /// The current decoded document of `key`.
    fn document(&self, key: &str) -> Option<Value> {
        let stored = self.mirror.get_value(key)?;
        self.decode(key, &stored)
    }
}

/// A one-shot flush result or panic injected inside the blocking task.
#[cfg(test)]
type DebounceTestHook = Box<dyn FnOnce() -> std::result::Result<(), FtsError> + Send>;

/// Owns the native full-text indexes of one document store.
pub struct StoreTextIndexer {
    src: Source,
    /// Whether the store encodes payloads (RAM-by-default policy).
    encoded: bool,
    /// `<instance dir>/fts/<namespace hex>`, `None` without a directory.
    base_dir: Option<PathBuf>,
    indexes: RwLock<BTreeMap<String, Arc<TextIndex>>>,
    /// Serializes ensure / drop / close.
    admin: tokio::sync::Mutex<()>,
    dirty: AtomicBool,
    debounce_started: AtomicBool,
    closed: AtomicBool,
    /// One-shot failure injection at the blocking flush boundary.
    #[cfg(test)]
    debounce_test_hook: Mutex<Option<DebounceTestHook>>,
}

impl std::fmt::Debug for StoreTextIndexer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreTextIndexer")
            .field("base_dir", &self.base_dir)
            .field("indexes", &self.indexes.read().keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

fn fts_err(e: FtsError) -> GuardianError {
    match e {
        FtsError::Syntax(m) => GuardianError::InvalidArgument(format!("full-text query: {m}")),
        FtsError::NotSupported(m) | FtsError::InvalidParameter(m) => {
            GuardianError::InvalidArgument(m)
        }
        FtsError::Index(m) => GuardianError::Index(m),
    }
}

fn join_err(e: tokio::task::JoinError) -> GuardianError {
    GuardianError::Index(format!("full-text index task failed: {e}"))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// The JSON pointer segments of `path`, unescaped (`~1` → `/`, `~0` → `~`).
fn pointer_segments(path: &str) -> Vec<String> {
    path.split('/')
        .skip(1)
        .map(|s| s.replace("~1", "/").replace("~0", "~"))
        .collect()
}

/// Whether `s` is accepted as a `field:` name by the query lexer.
fn is_field_name(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
}

/// Index identity: config and field paths, in order. Boosts and the storage
/// location are deliberately excluded.
fn spec_hash(config: TsConfig, pointers: &[String]) -> u64 {
    let mut h = blake3::Hasher::new();
    h.update(b"guardian-docstore-fts/1");
    h.update(config.name().as_bytes());
    h.update(&(pointers.len() as u64).to_le_bytes());
    for p in pointers {
        h.update(&(p.len() as u64).to_le_bytes());
        h.update(p.as_bytes());
    }
    hash64(h.finalize().as_bytes())
}

/// Order-independent fingerprint of a `key → content hash` view.
fn view_fingerprint(rows: &[(String, u64)]) -> u64 {
    let mut sorted: Vec<&(String, u64)> = rows.iter().collect();
    sorted.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let mut h = blake3::Hasher::new();
    h.update(&(rows.len() as u64).to_le_bytes());
    for (k, v) in sorted {
        h.update(&(k.len() as u64).to_le_bytes());
        h.update(k.as_bytes());
        h.update(&v.to_le_bytes());
    }
    hash64(h.finalize().as_bytes())
}

/// The texts of each field of `doc`: strings verbatim, arrays of strings
/// joined with spaces, anything else empty.
fn field_texts(pointers: &[String], doc: Option<&Value>) -> Vec<String> {
    pointers
        .iter()
        .map(|p| match doc.and_then(|d| d.pointer(p)) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" "),
            _ => String::new(),
        })
        .collect()
}

/// Rewrite `field:` ordinals from name-table positions to field ordinals.
fn remap_fields(q: FtsQuery, name_field: &[u32]) -> FtsQuery {
    match q {
        FtsQuery::Leaf { field, leaf } => FtsQuery::Leaf {
            field: field.map(|n| name_field[n as usize]),
            leaf,
        },
        FtsQuery::And(c) => {
            FtsQuery::And(c.into_iter().map(|q| remap_fields(q, name_field)).collect())
        }
        FtsQuery::Or(c) => {
            FtsQuery::Or(c.into_iter().map(|q| remap_fields(q, name_field)).collect())
        }
        FtsQuery::Not(c) => FtsQuery::Not(Box::new(remap_fields(*c, name_field))),
        FtsQuery::Boost(c, b) => FtsQuery::Boost(Box::new(remap_fields(*c, name_field)), b),
    }
}

/// Positive (not negated) leaves of a plan, with their field.
fn positive_leaves(plan: &Plan, out: &mut Vec<(u32, Leaf)>) {
    match plan {
        Plan::Term { field, word } => out.push((*field, Leaf::Term(word.clone()))),
        Plan::Phrase { field, terms } => out.push((*field, Leaf::Phrase(terms.clone()))),
        Plan::Prefix { field, prefix } => out.push((*field, Leaf::Prefix(prefix.clone()))),
        Plan::Fuzzy {
            field,
            word,
            distance,
        } => out.push((*field, Leaf::Fuzzy(word.clone(), *distance))),
        Plan::All => {}
        Plan::Bool { must, should, .. } => {
            for p in must.iter().chain(should) {
                positive_leaves(p, out);
            }
        }
        Plan::Boost(c, _) => positive_leaves(c, out),
    }
}

/// Matches lexemes of one field against the positive query leaves, for
/// snippet highlighting.
struct Highlighter {
    exact: HashSet<String>,
    prefixes: Vec<String>,
    fuzzy: Vec<Prepared>,
}

impl Highlighter {
    fn new(leaves: &[(u32, Leaf)], field: u32) -> Option<Highlighter> {
        let mut h = Highlighter {
            exact: HashSet::new(),
            prefixes: Vec::new(),
            fuzzy: Vec::new(),
        };
        for (_, leaf) in leaves.iter().filter(|(f, _)| *f == field) {
            match leaf {
                Leaf::Term(w) => {
                    h.exact.insert(w.clone());
                }
                Leaf::Phrase(terms) => h.exact.extend(terms.iter().map(|(_, w)| w.clone())),
                Leaf::Prefix(p) => h.prefixes.push(p.clone()),
                Leaf::Fuzzy(w, d) => h.fuzzy.push(Prepared::new(&Plan::Fuzzy {
                    field: 0,
                    word: w.clone(),
                    distance: *d,
                })),
            }
        }
        (!h.exact.is_empty() || !h.prefixes.is_empty() || !h.fuzzy.is_empty()).then_some(h)
    }

    fn matches(&self, lexeme: &str) -> bool {
        if self.exact.contains(lexeme)
            || self.prefixes.iter().any(|p| lexeme.starts_with(p.as_str()))
        {
            return true;
        }
        if self.fuzzy.is_empty() {
            return false;
        }
        let lex = [Lexeme {
            word: lexeme.to_string(),
            positions: Vec::new(),
        }];
        let view: [&[Lexeme]; 1] = [&lex];
        self.fuzzy.iter().any(|p| p.matches(&view))
    }
}

impl TextIndex {
    /// Validate a spec and build the name tables (the engine is attached by
    /// the caller).
    fn plan_spec(spec: &TextIndexSpec) -> Result<(TsConfig, Vec<String>, u64)> {
        let name_ok = !spec.name.is_empty()
            && spec.name.len() <= 64
            && spec
                .name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        if !name_ok {
            return Err(GuardianError::InvalidArgument(format!(
                "invalid full-text index name \"{}\": use 1-64 characters of [A-Za-z0-9_-]",
                spec.name
            )));
        }
        let config = resolve_config(&spec.config)
            .map_err(|e| GuardianError::InvalidArgument(e.to_string()))?;
        if spec.fields.is_empty() {
            return Err(GuardianError::InvalidArgument(format!(
                "full-text index \"{}\" needs at least one field",
                spec.name
            )));
        }
        let mut pointers = Vec::with_capacity(spec.fields.len());
        for f in &spec.fields {
            if !f.path.starts_with('/') || f.path.len() < 2 {
                return Err(GuardianError::InvalidArgument(format!(
                    "full-text field path \"{}\" must be a JSON pointer such as \"/title\"",
                    f.path
                )));
            }
            if !f.boost.is_finite() || f.boost < 0.0 {
                return Err(GuardianError::InvalidArgument(format!(
                    "full-text field \"{}\" has an invalid boost {}",
                    f.path, f.boost
                )));
            }
            if pointers.contains(&f.path) {
                return Err(GuardianError::InvalidArgument(format!(
                    "full-text field \"{}\" is listed twice",
                    f.path
                )));
            }
            pointers.push(f.path.clone());
        }
        let hash = spec_hash(config, &pointers);
        Ok((config, pointers, hash))
    }

    fn new(
        spec: TextIndexSpec,
        config: TsConfig,
        pointers: Vec<String>,
        engine: Arc<Engine>,
    ) -> Self {
        let dotted: Vec<String> = pointers
            .iter()
            .map(|p| pointer_segments(p).join("."))
            .collect();
        let last: Vec<String> = pointers
            .iter()
            .map(|p| pointer_segments(p).pop().unwrap_or_default())
            .collect();
        let mut names = Vec::new();
        let mut name_field = Vec::new();
        for (i, d) in dotted.iter().enumerate() {
            if is_field_name(d) {
                names.push(d.clone());
                name_field.push(i as u32);
            }
        }
        for (i, l) in last.iter().enumerate() {
            let unique = last.iter().filter(|o| *o == l).count() == 1;
            if unique && is_field_name(l) && !names.contains(l) {
                names.push(l.clone());
                name_field.push(i as u32);
            }
        }
        let defaults = spec
            .fields
            .iter()
            .enumerate()
            .map(|(i, f)| (i as u32, f.boost))
            .collect();
        TextIndex {
            spec,
            config,
            pointers,
            names,
            name_field,
            defaults,
            engine,
        }
    }

    /// Analyze one stored document.
    fn doc_of(&self, src: &Source, key: &str, stored: &[u8]) -> FtsDoc {
        self.engine.analyzed.fetch_add(1, Ordering::Relaxed);
        let doc = src.decode(key, stored);
        FtsDoc::from_texts(self.config, &field_texts(&self.pointers, doc.as_ref()))
    }

    /// Re-read the mirror entries of `keys` and apply them.
    fn sync_keys(&self, src: &Source, keys: &[String]) -> bool {
        let _guard = self.engine.apply.lock();
        let mut changed = false;
        for key in keys {
            let r = match src.mirror.entry(key) {
                Some((stored, hash)) => {
                    let ver = hash64(&hash);
                    let doc = self.doc_of(src, key, &stored);
                    self.engine.fts.upsert(key, ver, Some(doc))
                }
                None => self.engine.fts.remove(key),
            };
            match r {
                Ok(()) => changed = true,
                Err(e) => {
                    warn!(index = %self.spec.name, key, error = %e, "fts: failed to index document")
                }
            }
        }
        changed
    }

    /// Diff the whole mirror against the index (open-time catch-up, and on
    /// close to persist the fingerprint).
    fn reconcile(&self, src: &Source) -> Result<ReconcileOutcome> {
        let _guard = self.engine.apply.lock();
        let rows: Vec<(String, u64)> = src
            .mirror
            .hashes()
            .into_iter()
            .map(|(k, h)| (k, hash64(&h)))
            .collect();
        let fp = view_fingerprint(&rows);
        let view = rows.iter().map(|(k, h)| ViewRow {
            rid: k.as_str(),
            hash: Some(*h),
        });
        self.engine
            .fts
            .reconcile(view, &|_| false, Some(fp), |rid| {
                match src.mirror.get_value(rid) {
                    Some(stored) => self.doc_of(src, rid, &stored),
                    None => FtsDoc::default(),
                }
            })
            .map_err(fts_err)
    }

    fn parse(&self, query: &str) -> Result<Option<Plan>> {
        let q = parse_query(
            query,
            &ParseOptions::new(self.config).with_fields(&self.names),
        )
        .map_err(fts_err)?
        .map(|q| remap_fields(q, &self.name_field));
        Ok(Plan::lower(q.as_ref(), &self.defaults))
    }

    fn search(&self, src: &Source, query: &str, opts: &SearchOptions) -> Result<Vec<SearchHit>> {
        let Some(plan) = self.parse(query)? else {
            return Ok(Vec::new());
        };
        let want = opts.offset.saturating_add(opts.limit);
        if opts.limit == 0 {
            return Ok(Vec::new());
        }
        let top = self.engine.fts.top_k(&plan, want).map_err(fts_err)?;
        let mut leaves = Vec::new();
        if opts.snippets {
            positive_leaves(&plan, &mut leaves);
        }
        let highlighters: Vec<Option<Highlighter>> = if opts.snippets {
            (0..self.pointers.len())
                .map(|f| Highlighter::new(&leaves, f as u32))
                .collect()
        } else {
            Vec::new()
        };
        let mut hits = Vec::with_capacity(opts.limit.min(top.len()));
        for (key, score) in top.into_iter().skip(opts.offset) {
            let need_doc = opts.with_documents || opts.snippets;
            let doc = if need_doc { src.document(&key) } else { None };
            let mut snippets = HashMap::new();
            if opts.snippets {
                let texts = field_texts(&self.pointers, doc.as_ref());
                for (f, text) in texts.iter().enumerate() {
                    if let Some(Some(h)) = highlighters.get(f)
                        && let Some(html) = snippet(self.config, h, text)
                    {
                        snippets.insert(self.pointers[f].clone(), html);
                    }
                }
            }
            hits.push(SearchHit {
                key,
                score,
                document: if opts.with_documents { doc } else { None },
                snippets,
            });
        }
        Ok(hits)
    }
}

/// Highlight `text` with tantivy's `SnippetGenerator` over the analyzer
/// tokenizer; `None` when nothing in the text matches.
fn snippet(config: TsConfig, h: &Highlighter, text: &str) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    let terms: BTreeMap<String, f32> = analyzer::analyze(config, text)
        .into_iter()
        .filter(|t| h.matches(&t.lexeme))
        .map(|t| (t.lexeme, 1.0))
        .collect();
    if terms.is_empty() {
        return None;
    }
    let generator = tantivy::snippet::SnippetGenerator::new(
        terms,
        tantivy::tokenizer::TextAnalyzer::from(AnalyzerTokenizer::new(config)),
        tantivy::schema::Field::from_field_id(0),
        SNIPPET_MAX_CHARS,
    );
    let snip = generator.snippet(text);
    (!snip.highlighted().is_empty()).then(|| snip.to_html())
}

impl StoreTextIndexer {
    /// `instance_dir` is the GuardianDB instance directory (shared by every
    /// store); `namespace` the store's iroh-docs namespace id.
    pub(crate) fn new(
        mirror: Arc<DocumentStoreIndex>,
        codec: SharedPayloadCodec,
        address: String,
        instance_dir: &str,
        namespace: &[u8; 32],
    ) -> Self {
        let base_dir = (!instance_dir.is_empty() && instance_dir != IN_MEMORY_DIR)
            .then(|| PathBuf::from(instance_dir).join("fts").join(hex(namespace)));
        StoreTextIndexer {
            encoded: !is_identity(&codec),
            src: Source {
                mirror,
                codec,
                address,
            },
            base_dir,
            indexes: RwLock::new(BTreeMap::new()),
            admin: tokio::sync::Mutex::new(()),
            dirty: AtomicBool::new(false),
            debounce_started: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            #[cfg(test)]
            debounce_test_hook: Mutex::new(None),
        }
    }

    fn snapshot(&self) -> Vec<Arc<TextIndex>> {
        self.indexes.read().values().cloned().collect()
    }

    fn get(&self, name: &str) -> Result<Arc<TextIndex>> {
        self.indexes.read().get(name).cloned().ok_or_else(|| {
            GuardianError::NotFound(format!("full-text index \"{name}\" does not exist"))
        })
    }

    /// Where an index with this spec lives (`None` = RAM).
    fn dir_for(&self, spec: &TextIndexSpec) -> Option<PathBuf> {
        let on_disk = spec.store_on_disk.unwrap_or(!self.encoded);
        if !on_disk {
            return None;
        }
        match &self.base_dir {
            Some(base) => Some(base.join(&spec.name)),
            None => {
                if spec.store_on_disk == Some(true) {
                    warn!(index = %spec.name, "fts: store has no directory; index kept in RAM");
                }
                None
            }
        }
    }

    /// Apply the current mirror state of `keys` to every index.
    pub(crate) async fn sync_keys(self: &Arc<Self>, keys: Vec<String>) {
        if keys.is_empty() || self.indexes.read().is_empty() {
            return;
        }
        let me = self.clone();
        if let Err(e) = tokio::task::spawn_blocking(move || me.sync_keys_blocking(&keys)).await {
            warn!(error = %e, "fts: background indexing task failed");
        }
    }

    fn sync_keys_blocking(&self, keys: &[String]) {
        let mut changed = false;
        for idx in self.snapshot() {
            changed |= idx.sync_keys(&self.src, keys);
        }
        if changed {
            self.dirty.store(true, Ordering::Release);
        }
    }

    /// Start the commit debounce task once (holds only a weak reference).
    fn start_debounce(self: &Arc<Self>) {
        if self.debounce_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let weak: Weak<Self> = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(COMMIT_DEBOUNCE).await;
                let Some(me) = weak.upgrade() else { break };
                if me.closed.load(Ordering::Acquire) {
                    break;
                }
                if !me.dirty.swap(false, Ordering::AcqRel) {
                    continue;
                }
                let engines: Vec<Arc<FtsIndex>> =
                    me.snapshot().iter().map(|i| i.engine.fts.clone()).collect();
                #[cfg(test)]
                let mut hook = me.debounce_test_hook.lock().take();
                let r = tokio::task::spawn_blocking(move || {
                    let mut failed = false;
                    for fts in engines {
                        #[cfg(not(test))]
                        let result = fts.flush();
                        #[cfg(test)]
                        let result = match hook.take() {
                            Some(hook) => hook().and_then(|()| fts.flush()),
                            None => fts.flush(),
                        };
                        if let Err(e) = result {
                            debug!(error = %e, "fts: debounced commit failed");
                            failed = true;
                        }
                    }
                    failed
                })
                .await;
                match r {
                    Ok(false) => {}
                    Ok(true) => me.dirty.store(true, Ordering::Release),
                    Err(e) => {
                        warn!(error = %e, "fts: debounced commit task failed");
                        me.dirty.store(true, Ordering::Release);
                    }
                }
            }
        });
    }

    /// Create or reopen an index (idempotent; a changed identity rebuilds).
    pub(crate) async fn ensure(self: &Arc<Self>, spec: TextIndexSpec) -> Result<()> {
        if self.closed.load(Ordering::Acquire) {
            return Err(GuardianError::Store("store is closed".into()));
        }
        let (config, pointers, hash) = TextIndex::plan_spec(&spec)?;
        let dir = self.dir_for(&spec);
        let _admin = self.admin.lock().await;
        if self.closed.load(Ordering::Acquire) {
            return Err(GuardianError::Store("store is closed".into()));
        }
        let existing = self.indexes.read().get(&spec.name).cloned();
        if let Some(old) = existing {
            if old.engine.spec_hash == hash && old.engine.dir == dir {
                if old.spec != spec {
                    // Boosts (or a no-op location flag) changed: same engine.
                    let idx = TextIndex::new(spec.clone(), config, pointers, old.engine.clone());
                    self.indexes
                        .write()
                        .insert(spec.name.clone(), Arc::new(idx));
                }
                return Ok(());
            }
            // Identity or location changed: close the old engine; a moved
            // index leaves its old files behind otherwise.
            self.indexes.write().remove(&spec.name);
            let engine = old.engine.clone();
            drop(old);
            let moved = engine.dir != dir;
            tokio::task::spawn_blocking(move || {
                if let Err(e) = engine.fts.close() {
                    warn!(error = %e, "fts: closing replaced index failed");
                }
                if moved && let Some(d) = &engine.dir {
                    let _ = std::fs::remove_dir_all(d);
                }
            })
            .await
            .map_err(join_err)?;
        }

        let fields: Vec<String> = (0..pointers.len()).map(|i| format!("f{i}")).collect();
        let mut opts = FtsIndexOptions::new(fields, config, hash);
        if let Some(d) = &dir {
            opts = opts.with_dir(d);
        }
        let fts = tokio::task::spawn_blocking(move || FtsIndex::open(opts))
            .await
            .map_err(join_err)?
            .map_err(fts_err)?;
        let engine = Arc::new(Engine {
            fts,
            dir,
            spec_hash: hash,
            apply: Mutex::new(()),
            analyzed: AtomicU64::new(0),
            last_reconcile: Mutex::new(ReconcileOutcome::default()),
        });
        let idx = Arc::new(TextIndex::new(spec.clone(), config, pointers, engine));
        // Publish before catching up so concurrent writes are not lost:
        // they apply under the same per-engine lock as the reconcile.
        self.indexes.write().insert(spec.name.clone(), idx.clone());
        let me = self.clone();
        let rec = idx.clone();
        let outcome = tokio::task::spawn_blocking(move || rec.reconcile(&me.src))
            .await
            .map_err(join_err)?;
        match outcome {
            Ok(out) => {
                debug!(index = %spec.name, ?out, "fts: native index reconciled");
                if out.changed() > 0 {
                    self.dirty.store(true, Ordering::Release);
                }
                *idx.engine.last_reconcile.lock() = out;
            }
            Err(e) => {
                self.indexes.write().remove(&spec.name);
                return Err(e);
            }
        }
        self.start_debounce();
        Ok(())
    }

    /// Drop an index and delete its files.
    pub(crate) async fn drop_index(&self, name: &str) -> Result<()> {
        let _admin = self.admin.lock().await;
        let Some(old) = self.indexes.write().remove(name) else {
            return Ok(());
        };
        let engine = old.engine.clone();
        drop(old);
        tokio::task::spawn_blocking(move || {
            let r = engine.fts.close();
            if let Some(d) = &engine.dir
                && let Err(e) = std::fs::remove_dir_all(d)
                && d.exists()
            {
                warn!(dir = %d.display(), error = %e, "fts: failed to delete index directory");
            }
            r
        })
        .await
        .map_err(join_err)?
        .map_err(fts_err)
    }

    /// The active definitions.
    pub(crate) fn specs(&self) -> Vec<TextIndexSpec> {
        self.snapshot().iter().map(|i| i.spec.clone()).collect()
    }

    /// Search one index.
    pub(crate) async fn search(
        self: &Arc<Self>,
        index: &str,
        query: &str,
        opts: SearchOptions,
    ) -> Result<Vec<SearchHit>> {
        let idx = self.get(index)?;
        let me = self.clone();
        let query = query.to_string();
        tokio::task::spawn_blocking(move || idx.search(&me.src, &query, &opts))
            .await
            .map_err(join_err)?
    }

    /// Counters of one index.
    pub fn stats(&self, index: &str) -> Option<TextIndexStats> {
        let idx = self.indexes.read().get(index).cloned()?;
        Some(TextIndexStats {
            engine: idx.engine.fts.stats(),
            last_reconcile: idx.engine.last_reconcile.lock().clone(),
            docs_analyzed: idx.engine.analyzed.load(Ordering::Relaxed),
            dir: idx.engine.dir.clone(),
        })
    }

    /// Persist and close every index (the store is closing).
    pub(crate) async fn close(self: &Arc<Self>) {
        let _admin = self.admin.lock().await;
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let me = self.clone();
        let r = tokio::task::spawn_blocking(move || {
            for idx in me.snapshot() {
                // A final diff stores the view fingerprint in the commit, so a
                // clean restart skips reconcile entirely.
                if let Err(e) = idx.reconcile(&me.src) {
                    warn!(index = %idx.spec.name, error = %e, "fts: final reconcile failed");
                }
                if let Err(e) = idx.engine.fts.close() {
                    warn!(index = %idx.spec.name, error = %e, "fts: close failed");
                }
            }
        })
        .await;
        if let Err(e) = r {
            warn!(error = %e, "fts: close task failed");
        }
        self.indexes.write().clear();
    }

    /// Close every index and delete all index files of this store.
    pub(crate) async fn destroy(self: &Arc<Self>) {
        let _admin = self.admin.lock().await;
        self.closed.store(true, Ordering::Release);
        let indexes: Vec<Arc<TextIndex>> = std::mem::take(&mut *self.indexes.write())
            .into_values()
            .collect();
        let base = self.base_dir.clone();
        let r = tokio::task::spawn_blocking(move || {
            for idx in indexes {
                let _ = idx.engine.fts.close();
                if let Some(d) = &idx.engine.dir {
                    let _ = std::fs::remove_dir_all(d);
                }
            }
            if let Some(b) = base
                && b.exists()
                && let Err(e) = std::fs::remove_dir_all(&b)
            {
                warn!(dir = %b.display(), error = %e, "fts: failed to delete index directory");
            }
        })
        .await;
        if let Err(e) = r {
            warn!(error = %e, "fts: drop task failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traits::TextField;
    use serde_json::json;

    fn spec() -> TextIndexSpec {
        TextIndexSpec::new("articles", "english")
            .field(TextField::new("/title").boost(2.0))
            .field(TextField::new("/body"))
            .field(TextField::new("/meta/tags"))
    }

    fn indexer() -> Arc<StoreTextIndexer> {
        Arc::new(StoreTextIndexer::new(
            Arc::new(DocumentStoreIndex::new()),
            Arc::new(crate::stores::payload_codec::IdentityCodec),
            "test-store".into(),
            IN_MEMORY_DIR,
            &[0; 32],
        ))
    }

    async fn debounce_failure_retries(panic_in_task: bool) {
        let me = indexer();
        me.ensure(spec()).await.unwrap();
        let (attempted, attempt) = tokio::sync::oneshot::channel();
        *me.debounce_test_hook.lock() = Some(Box::new(move || {
            attempted.send(()).unwrap();
            assert!(!panic_in_task, "injected blocking flush panic");
            Err(FtsError::Index("injected flush failure".into()))
        }));
        me.src
            .mirror
            .insert("one".into(), br#"{"title":"retry"}"#.to_vec());
        me.sync_keys(vec!["one".into()]).await;
        assert_eq!(me.stats("articles").unwrap().engine.delta_entries, 1);

        tokio::time::timeout(Duration::from_secs(10), attempt)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_millis(400), async {
            while !me.dirty.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("failed debounce must restore dirty before the next interval");
        assert_eq!(me.stats("articles").unwrap().engine.delta_entries, 1);

        // No new writes: only a later debounce interval can commit this delta.
        // The commit queues behind every other index's commits on the shared
        // committer thread, which took up to 18 s in a loaded full test run.
        tokio::time::timeout(Duration::from_secs(120), async {
            loop {
                let stats = me.stats("articles").unwrap().engine;
                if stats.delta_entries == 0 && stats.committed_docs == 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("later interval must retry successfully");
        assert!(!me.dirty.load(Ordering::Acquire));
        me.close().await;
    }

    #[tokio::test]
    async fn debounced_flush_error_restores_dirty_and_retries() {
        debounce_failure_retries(false).await;
    }

    #[tokio::test]
    async fn debounced_blocking_task_panic_restores_dirty_and_retries() {
        debounce_failure_retries(true).await;
    }

    #[tokio::test]
    async fn ensure_waiting_on_admin_rechecks_closed_before_publishing() {
        use std::future::{Future, poll_fn};
        use std::task::Poll;

        let me = indexer();
        let admin = me.admin.lock().await;
        let mut close = Box::pin(me.close());
        // Queue close first: Tokio's mutex admits waiters in FIFO order.
        poll_fn(|cx| {
            assert!(close.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        let mut ensure = Box::pin(me.ensure(spec()));
        poll_fn(|cx| {
            // Its only await so far is admin: the first closed check passed.
            assert!(ensure.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        assert!(!me.closed.load(Ordering::Acquire));
        drop(admin);
        close.await;
        let err = ensure.await.unwrap_err();
        assert!(matches!(err, GuardianError::Store(ref message) if message == "store is closed"));
        assert!(
            me.indexes.read().is_empty(),
            "ensure must not publish an engine after close"
        );
        assert!(!me.debounce_started.load(Ordering::Acquire));
    }

    #[test]
    fn spec_hash_ignores_boosts_but_not_paths_or_config() {
        let (c, p, h) = TextIndex::plan_spec(&spec()).unwrap();
        let mut boosted = spec();
        boosted.fields[0].boost = 9.0;
        assert_eq!(TextIndex::plan_spec(&boosted).unwrap().2, h);
        let mut moved = spec();
        moved.fields[1].path = "/text".into();
        assert_ne!(TextIndex::plan_spec(&moved).unwrap().2, h);
        let mut german = spec();
        german.config = "german".into();
        assert_ne!(TextIndex::plan_spec(&german).unwrap().2, h);
        assert_eq!(c, TsConfig::English);
        assert_eq!(p, vec!["/title", "/body", "/meta/tags"]);
    }

    #[test]
    fn spec_validation() {
        for bad in [
            TextIndexSpec::new("", "english").field(TextField::new("/a")),
            TextIndexSpec::new("a/b", "english").field(TextField::new("/a")),
            TextIndexSpec::new("ok", "klingon").field(TextField::new("/a")),
            TextIndexSpec::new("ok", "english"),
            TextIndexSpec::new("ok", "english").field(TextField::new("title")),
            TextIndexSpec::new("ok", "english").field(TextField::new("/a").boost(f32::NAN)),
            TextIndexSpec::new("ok", "english")
                .field(TextField::new("/a"))
                .field(TextField::new("/a")),
        ] {
            assert!(
                matches!(
                    TextIndex::plan_spec(&bad),
                    Err(GuardianError::InvalidArgument(_))
                ),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn field_extraction() {
        let doc = json!({
            "title": "Hello",
            "body": 42,
            "meta": {"tags": ["rust", 7, "search"]},
        });
        let p = vec![
            "/title".to_string(),
            "/body".into(),
            "/meta/tags".into(),
            "/nope".into(),
        ];
        assert_eq!(
            field_texts(&p, Some(&doc)),
            vec!["Hello", "", "rust search", ""]
        );
        assert_eq!(field_texts(&p, None), vec!["", "", "", ""]);
    }

    #[test]
    fn field_names_and_aliases() {
        let engine_less = |spec: TextIndexSpec| {
            let (c, p, _) = TextIndex::plan_spec(&spec).unwrap();
            let fts = FtsIndex::open(FtsIndexOptions::new(
                (0..p.len()).map(|i| format!("f{i}")).collect(),
                c,
                0,
            ))
            .unwrap();
            TextIndex::new(
                spec,
                c,
                p,
                Arc::new(Engine {
                    fts,
                    dir: None,
                    spec_hash: 0,
                    apply: Mutex::new(()),
                    analyzed: AtomicU64::new(0),
                    last_reconcile: Mutex::new(ReconcileOutcome::default()),
                }),
            )
        };
        let idx = engine_less(spec());
        assert_eq!(idx.names, vec!["title", "body", "meta.tags", "tags"]);
        assert_eq!(idx.name_field, vec![0, 1, 2, 2]);
        // Ambiguous last segments get no alias; non-identifier paths no name.
        let idx = engine_less(
            TextIndexSpec::new("x", "simple")
                .field(TextField::new("/a/name"))
                .field(TextField::new("/b/name"))
                .field(TextField::new("/with space")),
        );
        assert_eq!(idx.names, vec!["a.name", "b.name"]);
        // Field-scoped queries resolve through aliases.
        let idx = engine_less(spec());
        let plan = idx.parse("tags:rust").unwrap().unwrap();
        assert_eq!(
            plan,
            Plan::Term {
                field: 2,
                word: "rust".into()
            }
        );
        assert_eq!(idx.parse("meta.tags:rust").unwrap().unwrap(), plan);
        assert!(matches!(
            idx.parse("nope:rust"),
            Err(GuardianError::InvalidArgument(_))
        ));
    }

    #[test]
    fn highlighter_and_snippets() {
        let leaves = vec![
            (0, Leaf::Term("search".into())),
            (0, Leaf::Prefix("tant".into())),
            (0, Leaf::Fuzzy("rusty".into(), 1)),
            (1, Leaf::Term("other".into())),
        ];
        let h = Highlighter::new(&leaves, 0).unwrap();
        assert!(h.matches("search") && h.matches("tantivy") && h.matches("rust"));
        assert!(!h.matches("other"));
        assert!(Highlighter::new(&leaves, 5).is_none());
        let html = snippet(
            TsConfig::English,
            &h,
            "Searching <fast> with tantivy in Rust",
        )
        .unwrap();
        assert!(html.contains("<b>Searching</b>"), "{html}");
        assert!(html.contains("<b>tantivy</b>"), "{html}");
        assert!(html.contains("&lt;fast&gt;"), "{html}");
        assert!(snippet(TsConfig::English, &h, "nothing relevant").is_none());
    }

    #[test]
    fn fingerprint_is_order_independent() {
        let a = vec![("a".to_string(), 1u64), ("b".into(), 2)];
        let b = vec![("b".to_string(), 2u64), ("a".into(), 1)];
        assert_eq!(view_fingerprint(&a), view_fingerprint(&b));
        assert_ne!(
            view_fingerprint(&a),
            view_fingerprint(&[("a".to_string(), 1u64), ("b".into(), 3)])
        );
    }
}
