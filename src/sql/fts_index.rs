//! SQL integration of the tantivy full-text index (RFC 0006 M4).
//!
//! A `CREATE INDEX … USING gin` over a `tsvector` column, or over
//! `to_tsvector('<config>', <text column>)`, is a *full-text index*: local,
//! derived state that lives in [`FtsRuntime`] on the
//! [`Database`](crate::sql::engine::Database), beside the ANN runtime, and is
//! never replicated. Whether a catalog `gin` index is a full-text index is
//! decided at run time ([`is_fts_index`]), so catalogs written before this
//! module existed upgrade without a migration.
//!
//! # Reconcile
//!
//! Every use reconciles the shared [`FtsIndex`] against the statement's
//! freshly loaded table view, diffing `(row id, BLAKE3(indexed source))`
//! ([`crate::fts::FtsIndex::reconcile`]). Local writes, peer replication,
//! TRUNCATE and catalog changes are all picked up without event wiring.
//! Rows the statement's transaction changed (the session overlay plus the
//! statement's own earlier writes) are *private*: they are excluded from the
//! reconcile, never reach the shared index, and are always returned as
//! candidates so the exact WHERE re-check decides them. A transaction or
//! statement that truncated the table makes the hooks decline.
//!
//! # Planner hooks
//!
//! [`Exec::try_fts_scan`] runs between the ANN hook and the btree hook. It
//! only ever returns a *superset* of the answer — the full WHERE clause is
//! re-applied afterwards — so results equal a sequential scan:
//!
//! * `target @@ q` / `guardian_fts_match(target, q[, cfg])` conjuncts, with
//!   `target` the indexed column or the index's canonical expression and
//!   `q` row-constant, select the matching rows (intersected with each other
//!   and with a btree equality);
//! * `ORDER BY guardian_fts_score(target, q) DESC LIMIT k` fetches tantivy's
//!   BM25 top-k, doubling the fetch size until `k` rows survive the WHERE
//!   clause with a score strictly above anything left behind.
//!
//! `guardian_fts_score` is a special form: a pre-pass
//! ([`Exec::fts_bind_scores`]) binds each call to one statistics snapshot,
//! the same one the top-k path searches with, so scores are identical with
//! and without the index.

use crate::fts::{
    self, FtsDoc, FtsError, FtsIndex, FtsIndexOptions, FtsSnapshot, Lexeme, ParseOptions, Plan,
    Prepared, ReconcileOutcome, ViewRow,
};
use crate::relational::catalog::{Catalog, Index, Table, TsDictionaryDef};
use crate::relational::fts::{TsLexeme, TsQueryNode};
use crate::relational::{SqlType, SqlValue};
use crate::sql::error::{Result, SqlError};
use crate::sql::exec::{Exec, Frame};
use crate::sql::fts::TsConfig;
use crate::sql::names::{
    function_dispatch_name, ident_name, object_name_parts, split_schema_table,
};
use crate::sql::row::{FieldRef, RowSchema, RowSet, Tuple};
use crate::sql::store::{LoadedTable, Mutation};
use parking_lot::{Mutex, RwLock};
use sqlparser::ast::{
    BinaryOperator, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, GroupByExpr, OrderBy,
    OrderByKind, Select, SelectItem, TableFactor, Value,
};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};

/// The single tantivy field of a SQL full-text index.
const FIELD: &str = "lex";

/// Bumped when the SQL-side document model (what is hashed or indexed per
/// row) changes; part of every spec hash.
const SQL_FTS_MODEL: &[u8] = b"guardian-sql-fts-v1";

// ---------------------------------------------------------------------------
// Expressions: `to_tsvector(<const config>, <column>)`.
// ---------------------------------------------------------------------------

/// A parsed `to_tsvector('<config>', <column>)` expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TsvExpr {
    pub config: TsConfig,
    /// Table qualifier (`d.body`), if any.
    pub qualifier: Option<String>,
    pub column: String,
}

/// Parse `expr` as `to_tsvector(<constant config>, <column>)`.
///
/// `None`: not a `to_tsvector` call at all. `Some(Err)`: a `to_tsvector`
/// call that cannot be an index expression — one argument (`42P17`, the
/// configuration must be explicit, as PostgreSQL requires an IMMUTABLE
/// expression), a non-constant configuration or a non-column argument
/// (`0A000`), or an unknown configuration (`42704`).
pub(crate) fn parse_tsvector_expr(expr: &Expr) -> Option<Result<TsvExpr>> {
    let expr = strip_nested(expr);
    let Expr::Function(f) = expr else {
        return None;
    };
    if function_dispatch_name(&f.name) != "to_tsvector" || f.over.is_some() {
        return None;
    }
    let args = match plain_args(&f.args) {
        Some(a) => a,
        None => {
            return Some(Err(SqlError::FeatureNotSupported(format!(
                "index expression {expr} is not supported"
            ))));
        }
    };
    Some(match args.as_slice() {
        [_] => Err(SqlError::InvalidObjectDefinition(
            "functions in index expression must be marked IMMUTABLE: one-argument \
             to_tsvector depends on default_text_search_config; name the configuration \
             explicitly, e.g. to_tsvector('english', col)"
                .into(),
        )),
        [cfg, col] => {
            let config = match const_config(cfg) {
                Some(Ok(c)) => c,
                Some(Err(e)) => return Some(Err(e)),
                None => {
                    return Some(Err(SqlError::FeatureNotSupported(format!(
                        "full-text index expressions need a constant text search \
                         configuration: {expr}"
                    ))));
                }
            };
            match column_ref(col) {
                Some((qualifier, column)) => Ok(TsvExpr {
                    config,
                    qualifier,
                    column,
                }),
                None => Err(SqlError::FeatureNotSupported(format!(
                    "full-text index expressions support to_tsvector('<config>', <column>) \
                     only: {expr}"
                ))),
            }
        }
        _ => Err(SqlError::FeatureNotSupported(format!(
            "index expression {expr} is not supported"
        ))),
    })
}

fn strip_nested(mut e: &Expr) -> &Expr {
    while let Expr::Nested(inner) = e {
        e = inner;
    }
    e
}

/// Positional expression arguments of a call (`None` for wildcards,
/// subquery arguments, `DISTINCT`, `ORDER BY` inside the call, …).
fn plain_args(args: &FunctionArguments) -> Option<Vec<&Expr>> {
    match args {
        FunctionArguments::None => Some(Vec::new()),
        FunctionArguments::List(list) => {
            if list.duplicate_treatment.is_some() || !list.clauses.is_empty() {
                return None;
            }
            list.args
                .iter()
                .map(|a| match a {
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => Some(e),
                    _ => None,
                })
                .collect()
        }
        FunctionArguments::Subquery(_) => None,
    }
}

/// A constant configuration argument: `'english'`, `'english'::regconfig`.
fn const_config(e: &Expr) -> Option<Result<TsConfig>> {
    match strip_nested(e) {
        Expr::Value(v) => match &v.value {
            Value::SingleQuotedString(s) => Some(crate::sql::fts::resolve_config(s)),
            _ => None,
        },
        Expr::Cast {
            expr, data_type, ..
        } => {
            let ty = data_type.to_string().to_ascii_lowercase();
            if matches!(ty.as_str(), "regconfig" | "text" | "pg_catalog.regconfig") {
                const_config(expr)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// `col` / `t.col` (case-folded).
fn column_ref(e: &Expr) -> Option<(Option<String>, String)> {
    match strip_nested(e) {
        Expr::Identifier(i) => Some((None, ident_name(i))),
        Expr::CompoundIdentifier(parts) if parts.len() == 2 => {
            Some((Some(ident_name(&parts[0])), ident_name(&parts[1])))
        }
        _ => None,
    }
}

/// Quote identifiers when needed to round-trip through SQL.
fn quote_ident(name: &str) -> String {
    let mut chars = name.chars();
    let plain = matches!(chars.next(), Some(c) if c.is_ascii_lowercase() || c == '_')
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if plain && !sqlparser::keywords::ALL_KEYWORDS.contains(&name.to_ascii_uppercase().as_str()) {
        name.to_string()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

/// The canonical stored form of an expression index key (also what
/// `pg_indexes.indexdef` shows, matching PostgreSQL's deparse).
pub(crate) fn canonical_expression(config: TsConfig, column: &str) -> String {
    format!(
        "to_tsvector('{}'::regconfig, {})",
        config.name(),
        quote_ident(column)
    )
}

// ---------------------------------------------------------------------------
// DDL.
// ---------------------------------------------------------------------------

/// What a validated full-text `gin` index records in the catalog.
pub(crate) struct FtsGinDef {
    pub column: String,
    pub expression: Option<String>,
}

fn text_like(ty: &SqlType) -> bool {
    matches!(
        ty,
        SqlType::Text | SqlType::Varchar(_) | SqlType::Char(_) | SqlType::Citext
    )
}

/// Validate `CREATE INDEX … USING gin` as a full-text index. `Ok(None)`: the
/// index is not full-text (gin over another type keeps the engine's ordered
/// btree semantics, and other expressions keep their `0A000`).
pub(crate) fn validate_gin(
    ci: &sqlparser::ast::CreateIndex,
    table: &Table,
) -> Result<Option<FtsGinDef>> {
    // Is any key a tsvector column or a to_tsvector expression?
    let mut fts_keys = 0usize;
    for ic in &ci.columns {
        let e = &ic.column.expr;
        if parse_tsvector_expr(e).is_some() {
            fts_keys += 1;
        } else if let Some((_, col)) = column_ref(e)
            && table
                .column(&col)
                .is_some_and(|c| matches!(c.ty, SqlType::TsVector))
        {
            fts_keys += 1;
        }
    }
    if fts_keys == 0 {
        return Ok(None);
    }
    if ci.unique {
        return Err(SqlError::FeatureNotSupported(
            "access method \"gin\" does not support unique indexes".into(),
        ));
    }
    if !ci.include.is_empty() {
        return Err(SqlError::FeatureNotSupported(
            "access method \"gin\" does not support included columns".into(),
        ));
    }
    if ci.predicate.is_some() {
        return Err(SqlError::FeatureNotSupported(
            "partial full-text (gin) indexes are not supported".into(),
        ));
    }
    if ci.columns.len() != 1 {
        return Err(SqlError::FeatureNotSupported(
            "full-text (gin) indexes support exactly one key".into(),
        ));
    }
    let ic = &ci.columns[0];
    if let Some(op) = &ic.operator_class {
        let n = op.to_string().to_ascii_lowercase();
        if !matches!(n.as_str(), "tsvector_ops" | "pg_catalog.tsvector_ops") {
            return Err(SqlError::UndefinedObject(format!(
                "operator class \"{n}\" for access method \"gin\" and type tsvector"
            )));
        }
    }
    for opt in &ci.with {
        let key = match opt {
            Expr::BinaryOp {
                left,
                op: BinaryOperator::Eq,
                ..
            } => match left.as_ref() {
                Expr::Identifier(k) => ident_name(k).to_ascii_lowercase(),
                _ => String::new(),
            },
            _ => String::new(),
        };
        // PostgreSQL's gin storage parameters: accepted, meaningless here
        // (the index has its own write path).
        if !matches!(key.as_str(), "fastupdate" | "gin_pending_list_limit") {
            return Err(SqlError::InvalidParameter(format!(
                "unrecognized parameter \"{}\"",
                if key.is_empty() { opt.to_string() } else { key }
            )));
        }
    }
    let e = &ic.column.expr;
    if let Some(parsed) = parse_tsvector_expr(e) {
        let tsv = parsed?;
        let col = table
            .column(&tsv.column)
            .ok_or_else(|| SqlError::UndefinedColumn(tsv.column.clone()))?;
        if !text_like(&col.ty) {
            return Err(SqlError::DatatypeMismatch {
                column: tsv.column.clone(),
                expected: "text".into(),
                actual: col.ty.name(),
            });
        }
        return Ok(Some(FtsGinDef {
            expression: Some(canonical_expression(tsv.config, &tsv.column)),
            column: tsv.column,
        }));
    }
    let (_, column) = column_ref(e).expect("counted as a full-text key above");
    Ok(Some(FtsGinDef {
        column,
        expression: None,
    }))
}

// ---------------------------------------------------------------------------
// Index identity.
// ---------------------------------------------------------------------------

/// Whether a catalog index is a full-text index (decided at run time).
pub(crate) fn is_fts_index(idx: &Index, table: &Table) -> bool {
    idx.method == "gin"
        && (idx.expression.is_some()
            || (idx.columns.len() == 1
                && table
                    .column(&idx.columns[0])
                    .is_some_and(|c| matches!(c.ty, SqlType::TsVector))))
}

/// A resolved full-text index definition.
#[derive(Debug, Clone)]
pub(crate) struct FtsSpec {
    pub oid: u32,
    pub name: String,
    /// The indexed column (the expression's argument for expression indexes).
    pub column: String,
    /// `Some(config)` for an expression index.
    pub expr_config: Option<TsConfig>,
    /// Identity of the definition: a change wipes and rebuilds the index.
    pub spec_hash: u64,
}

impl FtsSpec {
    /// The configuration guardian queries default to on this target.
    fn default_config(&self, exec: &Exec) -> Result<TsConfig> {
        match self.expr_config {
            Some(c) => Ok(c),
            None => crate::sql::fts::default_config(exec),
        }
    }
}

/// Resolve the full-text spec of `idx`, or `None` if it is not a (valid)
/// full-text index.
pub(crate) fn spec_for(catalog: &Catalog, table: &Table, idx: &Index) -> Option<FtsSpec> {
    if !is_fts_index(idx, table) {
        return None;
    }
    let column = idx.columns.first()?.clone();
    let col = table.column(&column)?;
    let mut h = blake3::Hasher::new();
    h.update(SQL_FTS_MODEL);
    h.update(table.storage_collection.as_bytes());
    h.update(&[0x1f]);
    h.update(&(col.ordinal as u64).to_le_bytes());
    h.update(col.ty.name().as_bytes());
    h.update(&[0x1f]);
    let expr_config = match &idx.expression {
        Some(text) => {
            let expr = crate::sql::parser::parse_expr(text).ok()?;
            let tsv = parse_tsvector_expr(&expr)?.ok()?;
            if tsv.column != column || !text_like(&col.ty) {
                return None;
            }
            h.update(b"expr");
            // Canonical expression with the column replaced by its ordinal.
            h.update(format!("to_tsvector('{}', ${})", tsv.config.name(), col.ordinal).as_bytes());
            // Dictionary evaluation is order-sensitive; hash in that same order.
            let dicts: Vec<String> = catalog
                .ts_dictionaries()
                .map(|d| {
                    serde_json::to_string(&(&d.synonyms, &d.thesaurus_entries)).unwrap_or_default()
                })
                .collect();
            for d in dicts {
                h.update(&(d.len() as u64).to_le_bytes());
                h.update(d.as_bytes());
            }
            Some(tsv.config)
        }
        None => {
            if !matches!(col.ty, SqlType::TsVector) {
                return None;
            }
            h.update(b"column");
            None
        }
    };
    Some(FtsSpec {
        oid: idx.oid,
        name: idx.name.clone(),
        column,
        expr_config,
        spec_hash: fts::hash64(h.finalize().as_bytes()),
    })
}

/// Every full-text index spec of a table.
pub(crate) fn table_specs(catalog: &Catalog, table: &Table) -> Vec<FtsSpec> {
    catalog
        .indexes_for_table(&table.schema, &table.name)
        .into_iter()
        .filter_map(|i| spec_for(catalog, table, i))
        .collect()
}

/// `(oid, spec hash)` of every full-text index in the catalog.
pub(crate) fn catalog_keys(catalog: &Catalog) -> HashSet<(u32, u64)> {
    catalog
        .indexes()
        .filter(|i| i.method == "gin")
        .filter_map(|i| {
            let table = catalog.get_table(&crate::relational::catalog::QualifiedName::new(
                i.schema.clone(),
                i.table.clone(),
            ))?;
            spec_for(catalog, table, i).map(|s| (s.oid, s.spec_hash))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Per-row source: hash and lexemes.
// ---------------------------------------------------------------------------

fn source_text(v: &SqlValue) -> Option<String> {
    match v {
        SqlValue::Null => None,
        SqlValue::Text(s) | SqlValue::Citext(s) => Some(s.clone()),
        other => other.to_text(),
    }
}

/// BLAKE3 of the indexed source, truncated to a u64; `None` for SQL NULL.
fn source_hash(spec: &FtsSpec, v: Option<&SqlValue>) -> Option<u64> {
    let v = v?;
    let mut h = blake3::Hasher::new();
    match (spec.expr_config, v) {
        (_, SqlValue::Null) => return None,
        (None, SqlValue::TsVector(lexemes)) => {
            h.update(b"v");
            for l in lexemes {
                h.update(&(l.word.len() as u64).to_le_bytes());
                h.update(l.word.as_bytes());
                h.update(&(l.positions.len() as u64).to_le_bytes());
                for p in &l.positions {
                    h.update(&p.to_le_bytes());
                }
            }
        }
        (None, _) => return None,
        (Some(_), v) => {
            let text = source_text(v)?;
            h.update(b"t");
            h.update(text.as_bytes());
        }
    }
    Some(fts::hash64(h.finalize().as_bytes()))
}

fn lexemes_of(spec: &FtsSpec, v: Option<&SqlValue>, dicts: &[&TsDictionaryDef]) -> Vec<Lexeme> {
    match (spec.expr_config, v) {
        (None, Some(SqlValue::TsVector(lexemes))) => lexemes.iter().map(Lexeme::from).collect(),
        (Some(cfg), Some(v)) => match source_text(v) {
            Some(text) => tsvector_of(cfg, &text, dicts)
                .into_iter()
                .map(Lexeme::from)
                .collect(),
            None => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// `to_tsvector(cfg, text)` exactly as the SQL function computes it.
fn tsvector_of(cfg: TsConfig, text: &str, dicts: &[&TsDictionaryDef]) -> Vec<TsLexeme> {
    crate::sql::fts::apply_synonyms(dicts, cfg, crate::sql::fts::to_tsvector(cfg, text))
}

// ---------------------------------------------------------------------------
// Runtime.
// ---------------------------------------------------------------------------

/// Process-wide per-directory locks, shared by every `Database` that opens
/// the same on-disk index (the [`FtsIndex`] registry shares the handle; this
/// shares the reconcile+snapshot critical section). A live entry also marks
/// the directory as in use, so catalog sweeps never delete it.
fn dir_locks() -> &'static Mutex<HashMap<PathBuf, Weak<Mutex<()>>>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>> = OnceLock::new();
    LOCKS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn dir_in_use(dir: &Path) -> bool {
    dir_locks()
        .lock()
        .get(dir)
        .is_some_and(|w| w.strong_count() > 0)
}

struct Slot {
    index: Arc<FtsIndex>,
    /// Serializes reconcile + snapshot, so a snapshot always reflects
    /// exactly the view it was reconciled against.
    lock: Arc<Mutex<()>>,
}

/// Engine-level full-text index runtime (one per `Database`).
pub struct FtsRuntime {
    /// Base directory of on-disk indexes (`<index dir>/<db>/fts`); `None` =
    /// RAM indexes rebuilt per process.
    dir: RwLock<Option<PathBuf>>,
    slots: Mutex<HashMap<(u32, u64), Arc<Slot>>>,
    /// Full-text index keys of the last committed catalog seen.
    observed: Mutex<Option<HashSet<(u32, u64)>>>,
}

impl Default for FtsRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for FtsRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FtsRuntime")
            .field("dir", &*self.dir.read())
            .field("slots", &self.slots.lock().len())
            .finish()
    }
}

/// What one reconcile did, for EXPLAIN.
#[derive(Clone)]
pub(crate) struct Synced {
    pub snap: Arc<FtsSnapshot>,
    pub outcome: Option<ReconcileOutcome>,
}

impl Synced {
    fn describe(&self) -> String {
        match &self.outcome {
            None => "reconcile skipped".into(),
            Some(o) if o.fast_path => "reconcile fast".into(),
            Some(o) if o.bulk => format!("bulk build {}", o.added),
            Some(o) if o.changed() == 0 => "reconcile unchanged".into(),
            Some(o) => format!("reconcile +{} ~{} -{}", o.added, o.updated, o.removed),
        }
    }
}

impl FtsRuntime {
    pub fn new() -> Self {
        FtsRuntime {
            dir: RwLock::new(None),
            slots: Mutex::new(HashMap::new()),
            observed: Mutex::new(None),
        }
    }

    /// Set (or clear) the on-disk base directory. Open indexes are closed;
    /// the next use reopens them under the new directory.
    pub fn set_dir(&self, dir: Option<PathBuf>) {
        self.close_all();
        *self.dir.write() = dir;
        *self.observed.lock() = None;
    }

    /// The on-disk base directory, if any.
    pub fn dir(&self) -> Option<PathBuf> {
        self.dir.read().clone()
    }

    fn dir_name(oid: u32, spec_hash: u64) -> String {
        format!("idx-{oid}-{spec_hash:016x}")
    }

    fn slot_dir(&self, oid: u32, spec_hash: u64) -> Option<PathBuf> {
        self.dir
            .read()
            .as_ref()
            .map(|d| d.join(Self::dir_name(oid, spec_hash)))
    }

    fn slot(&self, spec: &FtsSpec) -> fts::Result<Arc<Slot>> {
        let key = (spec.oid, spec.spec_hash);
        if let Some(s) = self.slots.lock().get(&key) {
            return Ok(s.clone());
        }
        let dir = self.slot_dir(spec.oid, spec.spec_hash);
        let config = spec.expr_config.unwrap_or(TsConfig::Simple);
        let mut opts = FtsIndexOptions::new(vec![FIELD.to_string()], config, spec.spec_hash);
        if let Some(d) = &dir {
            opts = opts.with_dir(d.clone());
        }
        let index = FtsIndex::open(opts)?;
        let lock = match &dir {
            None => Arc::new(Mutex::new(())),
            Some(d) => {
                let mut locks = dir_locks().lock();
                locks.retain(|_, w| w.strong_count() > 0);
                match locks.get(d).and_then(Weak::upgrade) {
                    Some(l) => l,
                    None => {
                        let l = Arc::new(Mutex::new(()));
                        locks.insert(d.clone(), Arc::downgrade(&l));
                        l
                    }
                }
            }
        };
        let slot = Arc::new(Slot { index, lock });
        let mut slots = self.slots.lock();
        Ok(slots.entry(key).or_insert(slot).clone())
    }

    fn evict(&self, key: (u32, u64)) -> Option<Arc<Slot>> {
        self.slots.lock().remove(&key)
    }

    /// Close a slot's index when this is its last user (another `Database`
    /// sharing the directory keeps it open).
    fn release(slot: Arc<Slot>) {
        if Arc::strong_count(&slot.index) == 1
            && let Err(e) = slot.index.close()
        {
            tracing::warn!(error = %e, "fts: closing index failed");
        }
    }

    /// Drop the state of a full-text index that no longer exists (or must be
    /// rebuilt: REINDEX). The on-disk directory is removed unless another
    /// `Database` in this process still uses it.
    pub fn forget(&self, oid: u32, spec_hash: u64) {
        let dir = self.slot_dir(oid, spec_hash);
        if let Some(slot) = self.evict((oid, spec_hash)) {
            Self::release(slot);
        }
        if let Some(d) = dir
            && !dir_in_use(&d)
            && d.exists()
            && let Err(e) = std::fs::remove_dir_all(&d)
        {
            tracing::warn!(dir = %d.display(), error = %e, "fts: removing index directory failed");
        }
    }

    /// Commit every index's in-memory delta (VACUUM).
    pub fn flush_all(&self) {
        let slots: Vec<Arc<Slot>> = self.slots.lock().values().cloned().collect();
        for s in slots {
            if let Err(e) = s.index.flush() {
                tracing::warn!(error = %e, "fts: flush failed");
            }
        }
    }

    /// Flush and close every index this runtime holds.
    pub fn close_all(&self) {
        let slots: Vec<Arc<Slot>> = self.slots.lock().drain().map(|(_, s)| s).collect();
        for s in slots {
            if Arc::strong_count(&s.index) == 1 {
                Self::release(s);
            } else if let Err(e) = s.index.flush() {
                tracing::warn!(error = %e, "fts: flush failed");
            }
        }
    }

    /// Number of open index slots (diagnostics / tests).
    pub fn open_indexes(&self) -> usize {
        self.slots.lock().len()
    }

    /// Observe a committed catalog: forget indexes a peer dropped since the
    /// last observation, and on the first observation sweep on-disk
    /// directories the catalog no longer has.
    pub fn observe_catalog(&self, catalog: &Catalog) {
        let keys = catalog_keys(catalog);
        let prev = self.observed.lock().replace(keys.clone());
        match prev {
            Some(prev) => {
                if prev == keys {
                    return;
                }
                for (oid, spec) in prev.difference(&keys) {
                    self.forget(*oid, *spec);
                }
            }
            None => self.sweep(&keys),
        }
    }

    /// Remove index directories whose `(oid, spec)` is not in `keep`.
    fn sweep(&self, keep: &HashSet<(u32, u64)>) {
        let Some(base) = self.dir() else {
            return;
        };
        let Ok(entries) = std::fs::read_dir(&base) else {
            return;
        };
        let open: HashSet<(u32, u64)> = self.slots.lock().keys().copied().collect();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let Some(key) = parse_dir_name(&name) else {
                continue;
            };
            if keep.contains(&key) || open.contains(&key) {
                continue;
            }
            let path = entry.path();
            if dir_in_use(&path) {
                continue;
            }
            tracing::info!(dir = %path.display(), "fts: sweeping index of a dropped definition");
            if let Err(e) = std::fs::remove_dir_all(&path) {
                tracing::warn!(dir = %path.display(), error = %e, "fts: sweep failed");
            }
        }
    }

    /// Reconcile `spec`'s index against `loaded` (rows in `private`
    /// excluded) and take a snapshot under the same lock. `private = None`
    /// (the table was truncated in this transaction) skips the reconcile.
    pub(crate) fn sync(
        &self,
        spec: &FtsSpec,
        catalog: &Catalog,
        loaded: &LoadedTable,
        private: Option<&HashSet<String>>,
    ) -> fts::Result<Synced> {
        let key = (spec.oid, spec.spec_hash);
        let slot = self.slot(spec)?;
        match Self::sync_slot(&slot, spec, catalog, loaded, private) {
            Err(FtsError::Index(msg)) if msg.contains("closed") => {
                // Another runtime sharing the directory closed the handle;
                // reopen once.
                self.evict(key);
                let slot = self.slot(spec)?;
                Self::sync_slot(&slot, spec, catalog, loaded, private)
            }
            other => other,
        }
    }

    fn sync_slot(
        slot: &Slot,
        spec: &FtsSpec,
        catalog: &Catalog,
        loaded: &LoadedTable,
        private: Option<&HashSet<String>>,
    ) -> fts::Result<Synced> {
        let _guard = slot.lock.lock();
        let Some(private) = private else {
            return Ok(Synced {
                snap: Arc::new(slot.index.snapshot()),
                outcome: None,
            });
        };
        let dicts: Vec<&TsDictionaryDef> = if spec.expr_config.is_some() {
            catalog.ts_dictionaries().collect()
        } else {
            Vec::new()
        };
        let rows = loaded.rows.iter().map(|(rid, values)| ViewRow {
            rid: rid.as_str(),
            hash: source_hash(spec, values.get(&spec.column)),
        });
        let exclude = |rid: &str| private.contains(rid);
        let outcome = slot.index.reconcile(
            rows,
            &exclude,
            Some(loaded.fingerprint() ^ spec.spec_hash),
            |rid| {
                FtsDoc::single(lexemes_of(
                    spec,
                    loaded.rows.get(rid).and_then(|v| v.get(&spec.column)),
                    &dicts,
                ))
            },
        )?;
        Ok(Synced {
            snap: Arc::new(slot.index.snapshot()),
            outcome: Some(outcome),
        })
    }
}

impl Drop for FtsRuntime {
    fn drop(&mut self) {
        self.close_all();
    }
}

fn parse_dir_name(name: &str) -> Option<(u32, u64)> {
    let rest = name.strip_prefix("idx-")?;
    let (oid, spec) = rest.split_once('-')?;
    Some((oid.parse().ok()?, u64::from_str_radix(spec, 16).ok()?))
}

// ---------------------------------------------------------------------------
// Transaction-private rows.
// ---------------------------------------------------------------------------

/// The transaction's staged writes, per storage collection: rids written
/// (upserted or deleted) and collections truncated. Built by the engine for
/// each statement.
#[derive(Debug, Default, Clone)]
pub struct FtsTxnState {
    pub rids: HashMap<String, HashSet<String>>,
    pub truncated: HashSet<String>,
}

impl FtsTxnState {
    /// From a transaction's staged overlay (`collection → rid → doc|None`)
    /// and truncated collections.
    pub fn from_overlay<V>(
        overlay: &HashMap<String, HashMap<String, V>>,
        truncated: &HashSet<String>,
    ) -> Self {
        FtsTxnState {
            rids: overlay
                .iter()
                .map(|(c, rows)| (c.clone(), rows.keys().cloned().collect()))
                .collect(),
            truncated: truncated.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// Errors.
// ---------------------------------------------------------------------------

/// Map a core error to its SQL error (never a sidecar-routable code).
pub(crate) fn sql_err(e: FtsError) -> SqlError {
    match e {
        FtsError::Syntax(_) => SqlError::Syntax(e.to_string()),
        FtsError::NotSupported(m) => SqlError::FeatureNotSupported(m),
        FtsError::InvalidParameter(m) => SqlError::InvalidParameter(m),
        FtsError::Index(m) => SqlError::Internal(format!("full-text index error: {m}")),
    }
}

// ---------------------------------------------------------------------------
// Query plans.
// ---------------------------------------------------------------------------

/// Plan of a `tsquery` (`None`: matches nothing). `Err(())`: not
/// representable exactly by the index (a lexeme tantivy drops).
fn tsquery_plan(node: Option<&TsQueryNode>) -> std::result::Result<Option<Plan>, ()> {
    let Some(node) = node else {
        return Ok(None);
    };
    let mut words = Vec::new();
    node.lexemes(&mut words);
    if words
        .iter()
        .any(|w| w.len() > tantivy::tokenizer::MAX_TOKEN_LEN)
    {
        return Err(());
    }
    let q = fts::query::from_tsquery(node);
    Ok(Plan::lower_single(Some(&q)))
}

/// Plan of a guardian query (`None`: matches nothing).
fn guardian_plan(text: &str, config: TsConfig) -> Result<Option<Plan>> {
    let q = fts::parse_query(text, &ParseOptions::new(config)).map_err(sql_err)?;
    Ok(Plan::lower_single(q.as_ref()))
}

fn text_arg(v: &SqlValue, func: &str, idx: usize) -> Result<String> {
    match v {
        SqlValue::Text(s) | SqlValue::Citext(s) => Ok(s.clone()),
        other => Err(crate::sql::ext::bad_arg(func, idx, "text", other)),
    }
}

fn tsvector_arg(v: &SqlValue, func: &str) -> Result<Vec<TsLexeme>> {
    match v {
        SqlValue::TsVector(l) => Ok(l.clone()),
        SqlValue::Text(s) | SqlValue::Citext(s) => {
            match SqlValue::from_text(s, &SqlType::TsVector)? {
                SqlValue::TsVector(l) => Ok(l),
                _ => unreachable!("from_text(tsvector) yields TsVector"),
            }
        }
        other => Err(crate::sql::ext::bad_arg(func, 0, "tsvector", other)),
    }
}

/// `guardian_fts_match` / `guardian_fts_score` argument count check.
fn check_arity(func: &str, n: usize) -> Result<()> {
    if (2..=3).contains(&n) {
        Ok(())
    } else {
        Err(SqlError::FeatureNotSupported(format!(
            "{func} takes (tsvector, text [, regconfig]); got {n} arguments"
        )))
    }
}

/// The configuration a guardian query on `target` defaults to: an explicit
/// third argument, else the expression's own configuration
/// (`to_tsvector('english', col)`), else `default_text_search_config`.
fn query_config(exec: &Exec, target: Option<&Expr>, cfg: Option<&SqlValue>) -> Result<TsConfig> {
    if let Some(v) = cfg {
        return crate::sql::fts::resolve_config(&text_arg(v, "guardian_fts_match", 2)?);
    }
    if let Some(t) = target
        && let Some(Ok(tsv)) = parse_tsvector_expr(t)
    {
        return Ok(tsv.config);
    }
    crate::sql::fts::default_config(exec)
}

/// `guardian_fts_match(tsvector, text[, regconfig])` without call-site AST
/// (e.g. a FROM-clause call): the configuration defaults to the session's.
pub(crate) fn fn_guardian_fts_match(exec: &Exec, args: &[SqlValue]) -> Result<SqlValue> {
    exec.fts_match_values(None, args)
}

/// Rows of a tsvector as the evaluator's single-field document.
fn single_view(lexemes: &[TsLexeme]) -> [&[TsLexeme]; 1] {
    [lexemes]
}

/// A `guardian_fts_score` call bound to one statistics snapshot.
pub(crate) struct ScoreBinding {
    snap: Arc<FtsSnapshot>,
    default_config: TsConfig,
    /// `(query text, config) → prepared plan` (`None` = empty query).
    prepared: Mutex<HashMap<(String, &'static str), PreparedQuery>>,
}

/// A compiled guardian query (`None` = the empty query, matches nothing).
type PreparedQuery = Option<Arc<Prepared>>;

/// Restores the score bindings a query block replaced, on drop.
pub(crate) struct ScoreScope<'a> {
    exec: &'a Exec,
    saved: Vec<(String, Option<Arc<ScoreBinding>>)>,
}

impl Drop for ScoreScope<'_> {
    fn drop(&mut self) {
        let mut map = self.exec.fts_scores.borrow_mut();
        for (key, prev) in self.saved.drain(..).rev() {
            match prev {
                Some(b) => {
                    map.insert(key, b);
                }
                None => {
                    map.remove(&key);
                }
            }
        }
    }
}

/// A matched `@@` / `guardian_fts_match` conjunct.
struct MatchConj<'s> {
    spec: &'s FtsSpec,
    /// `None`: matches nothing (empty or NULL query).
    plan: Option<Plan>,
}

/// The single base table a query block scans, when the hooks can use it.
struct BaseTable<'e> {
    q: crate::relational::catalog::QualifiedName,
    alias: String,
    loaded: &'e Arc<LoadedTable>,
}

/// Is `e` row-constant on its AST (no column reference, no subquery, no
/// aggregate or window call anywhere)? Unknown node kinds count as not
/// constant. A row-constant query cannot capture outer-frame columns.
fn row_constant(e: &Expr) -> bool {
    match e {
        Expr::Value(_) | Expr::TypedString { .. } => true,
        Expr::Nested(inner) | Expr::UnaryOp { expr: inner, .. } => row_constant(inner),
        Expr::Cast { expr, .. } => row_constant(expr),
        Expr::BinaryOp { left, right, .. } => row_constant(left) && row_constant(right),
        Expr::Function(f) => {
            if f.over.is_some() || f.filter.is_some() || !statement_stable_call(f) {
                return false;
            }
            match plain_args(&f.args) {
                Some(args) => args.into_iter().all(row_constant),
                None => false,
            }
        }
        _ => false,
    }
}

/// Whether a call returns the same value throughout one statement. Fails closed
/// for UDFs and unclassified functions. One-argument `to_tsquery` and friends
/// qualify: the default configuration is fixed while a statement runs (they
/// are STABLE in PostgreSQL, which also index-scans them).
fn statement_stable_call(f: &sqlparser::ast::Function) -> bool {
    plain_args(&f.args).is_some()
        && crate::sql::generated::immutable_builtin(&function_dispatch_name(&f.name))
}

fn safe_topk_filter(e: &Expr) -> bool {
    let mut safe = true;
    crate::sql::select::walk_expr(e, &mut |node| {
        match node {
            Expr::Function(f) => {
                let name = function_dispatch_name(&f.name);
                if f.over.is_some()
                    || f.filter.is_some()
                    || plain_args(&f.args).is_none()
                    || !(statement_stable_call(f)
                        || matches!(name.as_str(), "guardian_fts_match" | "guardian_fts_score"))
                {
                    safe = false;
                }
            }
            // Only admit leaves and nodes whose children walk_expr visits. New
            // expression variants must fail closed until explicitly handled.
            Expr::Value(_)
            | Expr::TypedString { .. }
            | Expr::Identifier(_)
            | Expr::CompoundIdentifier(_)
            | Expr::BinaryOp { .. }
            | Expr::UnaryOp { .. }
            | Expr::Nested(_)
            | Expr::IsNull(_)
            | Expr::IsNotNull(_)
            | Expr::IsTrue(_)
            | Expr::IsNotTrue(_)
            | Expr::IsFalse(_)
            | Expr::IsNotFalse(_)
            | Expr::IsUnknown(_)
            | Expr::IsNotUnknown(_)
            | Expr::Collate { .. }
            | Expr::Cast { .. }
            | Expr::IsDistinctFrom(_, _)
            | Expr::IsNotDistinctFrom(_, _)
            | Expr::Between { .. }
            | Expr::InList { .. }
            | Expr::Like { .. }
            | Expr::ILike { .. }
            | Expr::SimilarTo { .. }
            | Expr::Case { .. } => {}
            _ => safe = false,
        }
    });
    safe
}

fn conjuncts<'a>(e: &'a Expr, out: &mut Vec<&'a Expr>) {
    match e {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => {
            conjuncts(left, out);
            conjuncts(right, out);
        }
        Expr::Nested(inner) => conjuncts(inner, out),
        other => out.push(other),
    }
}

fn is_call(e: &Expr, name: &str) -> bool {
    matches!(strip_nested(e), Expr::Function(f) if function_dispatch_name(&f.name) == name)
}

impl Exec {
    fn plan_note(&self, note: String) {
        self.plan_notes.borrow_mut().push(note);
    }

    /// Rows of `collection` private to this statement's transaction, or
    /// `None` when the transaction/statement truncated it (hooks decline).
    pub(crate) fn fts_private(&self, collection: &str) -> Option<HashSet<String>> {
        if self.fts_txn.truncated.contains(collection) {
            return None;
        }
        let mut set = self
            .fts_txn
            .rids
            .get(collection)
            .cloned()
            .unwrap_or_default();
        for m in self.mutations.lock().unwrap().iter() {
            match m {
                Mutation::Put {
                    collection: c,
                    row_id,
                    ..
                }
                | Mutation::Delete {
                    collection: c,
                    row_id,
                } if c == collection => {
                    set.insert(row_id.clone());
                }
                Mutation::Truncate { collection: c } if c == collection => return None,
                _ => {}
            }
        }
        Some(set)
    }

    /// Reconciled snapshot of `spec` for `loaded`, cached per statement view.
    fn fts_sync(
        &self,
        spec: &FtsSpec,
        loaded: &LoadedTable,
        private: Option<&HashSet<String>>,
    ) -> fts::Result<Synced> {
        let rt = self
            .fts
            .as_ref()
            .ok_or_else(|| FtsError::Index("no full-text runtime".into()))?;
        let key = (
            spec.oid,
            spec.spec_hash,
            loaded.fingerprint(),
            private.map(|p| p.len() as u64).unwrap_or(u64::MAX),
        );
        if let Some(s) = self.fts_synced.borrow().get(&key) {
            return Ok(s.clone());
        }
        let synced = rt.sync(spec, &self.catalog, loaded, private)?;
        self.fts_synced.borrow_mut().insert(key, synced.clone());
        Ok(synced)
    }

    /// The query block's single base table (plain `FROM t [alias]`).
    fn fts_base_table(&self, select: &Select) -> Option<BaseTable<'_>> {
        if select.from.len() != 1 || !select.from[0].joins.is_empty() {
            return None;
        }
        let TableFactor::Table {
            name,
            alias,
            args: None,
            ..
        } = &select.from[0].relation
        else {
            return None;
        };
        if alias.as_ref().is_some_and(|a| !a.columns.is_empty()) {
            return None;
        }
        let parts = object_name_parts(name);
        if parts.len() == 1 && self.cte.contains_key(&parts[0]) {
            return None;
        }
        let (schema, tname) = split_schema_table(name);
        let q = self.catalog.resolve_table_name(schema.as_deref(), &tname)?;
        let loaded = self.tables.get(&q)?;
        let alias = alias
            .as_ref()
            .map(|a| ident_name(&a.name))
            .unwrap_or_else(|| tname.clone());
        Some(BaseTable { q, alias, loaded })
    }

    /// The spec whose indexed target `target` names.
    fn fts_target<'s>(
        &self,
        target: &Expr,
        alias: &str,
        specs: &'s [FtsSpec],
    ) -> Option<&'s FtsSpec> {
        let qual_ok = |q: &Option<String>| q.as_deref().is_none_or(|q| q == alias);
        if let Some(Ok(tsv)) = parse_tsvector_expr(target) {
            if !qual_ok(&tsv.qualifier) {
                return None;
            }
            return specs
                .iter()
                .find(|s| s.expr_config == Some(tsv.config) && s.column == tsv.column);
        }
        let (qual, col) = column_ref(target)?;
        if !qual_ok(&qual) {
            return None;
        }
        specs
            .iter()
            .find(|s| s.expr_config.is_none() && s.column == col)
    }

    /// Recognize one WHERE conjunct as an indexable match. `Ok(None)`: not
    /// a match conjunct (or not usable); errors are evaluation errors the
    /// exact path would raise too, so the caller declines instead.
    fn fts_match_conj<'s>(
        &self,
        e: &Expr,
        alias: &str,
        specs: &'s [FtsSpec],
        outer: &[Frame],
    ) -> Option<MatchConj<'s>> {
        match strip_nested(e) {
            Expr::BinaryOp {
                left,
                op: BinaryOperator::AtAt,
                right,
            } => {
                let (spec, q) = match (
                    self.fts_target(left, alias, specs),
                    self.fts_target(right, alias, specs),
                ) {
                    (Some(s), _) if row_constant(right) => (s, right.as_ref()),
                    (_, Some(s)) if row_constant(left) => (s, left.as_ref()),
                    _ => return None,
                };
                let plan = match self.eval(q, outer).ok()? {
                    SqlValue::Null => None,
                    SqlValue::TsQuery(node) => tsquery_plan(node.as_ref()).ok()?,
                    SqlValue::Text(s) | SqlValue::Citext(s) => {
                        let node = crate::relational::fts::parse_tsquery(&s).ok()?;
                        tsquery_plan(node.as_ref()).ok()?
                    }
                    _ => return None,
                };
                Some(MatchConj { spec, plan })
            }
            Expr::Function(f) if function_dispatch_name(&f.name) == "guardian_fts_match" => {
                let args = plain_args(&f.args)?;
                if !(2..=3).contains(&args.len()) {
                    return None;
                }
                let spec = self.fts_target(args[0], alias, specs)?;
                if !args[1..].iter().all(|a| row_constant(a)) {
                    return None;
                }
                let cfg = match args.get(2) {
                    Some(c) => match self.eval(c, outer).ok()? {
                        SqlValue::Null => return Some(MatchConj { spec, plan: None }),
                        v => Some(v),
                    },
                    None => None,
                };
                let config = match &cfg {
                    Some(v) => query_config(self, None, Some(v)).ok()?,
                    None => spec.default_config(self).ok()?,
                };
                let plan = match self.eval(args[1], outer).ok()? {
                    SqlValue::Null => None,
                    SqlValue::Text(s) | SqlValue::Citext(s) => guardian_plan(&s, config).ok()?,
                    _ => return None,
                };
                Some(MatchConj { spec, plan })
            }
            _ => None,
        }
    }

    /// The `guardian_fts_score(target, q[, cfg])` call an ORDER BY key sorts
    /// by (directly or through a projection alias).
    fn fts_score_key<'a>(&self, key: &'a Expr, select: &'a Select) -> Option<&'a Expr> {
        let key = strip_nested(key);
        if is_call(key, "guardian_fts_score") {
            return Some(key);
        }
        if let Expr::Identifier(id) = key {
            let name = ident_name(id);
            for item in &select.projection {
                if let SelectItem::ExprWithAlias { expr, alias } = item
                    && ident_name(alias) == name
                    && is_call(expr, "guardian_fts_score")
                {
                    return Some(strip_nested(expr));
                }
            }
        }
        None
    }

    /// The full-text planner hook (see the module docs). Returns a candidate
    /// superset, or `None` to let the next hook / the full scan run.
    pub(crate) fn try_fts_scan(
        &self,
        select: &Select,
        outer: &[Frame],
        order_by: Option<&OrderBy>,
        limit_hint: Option<usize>,
    ) -> Result<Option<RowSet>> {
        if self.fts.is_none() {
            return Ok(None);
        }
        {
            let vars = self.vars.borrow();
            let off = |name: &str| {
                vars.get(name)
                    .is_some_and(|v| matches!(v.trim(), "off" | "false" | "0" | "no"))
            };
            if off("enable_indexscan") || off("guardian.enable_fts_index") {
                return Ok(None);
            }
        }
        let Some(base) = self.fts_base_table(select) else {
            return Ok(None);
        };
        if self
            .for_update_filter
            .as_ref()
            .is_some_and(|(fq, _)| fq == &base.q)
        {
            return Ok(None);
        }
        let loaded: &LoadedTable = base.loaded;
        let specs = table_specs(&self.catalog, &loaded.meta);
        if specs.is_empty() {
            return Ok(None);
        }

        // WHERE: indexable match conjuncts.
        let mut matches: Vec<MatchConj<'_>> = Vec::new();
        if let Some(selection) = &select.selection {
            let mut cs = Vec::new();
            conjuncts(selection, &mut cs);
            for c in cs {
                if let Some(m) = self.fts_match_conj(c, &base.alias, &specs, outer) {
                    matches.push(m);
                }
            }
        }

        // ORDER BY guardian_fts_score(...) DESC LIMIT k.
        let topk = self.fts_topk_request(select, order_by, limit_hint, &base, &specs, &matches);
        if matches.is_empty() && topk.is_none() {
            return Ok(None);
        }

        let collection = loaded.meta.storage_collection.clone();
        let Some(private) = self.fts_private(&collection) else {
            self.plan_note(format!(
                "Seq Scan on {} (fts abandoned: table truncated in this transaction)",
                base.q.name
            ));
            return Ok(None);
        };
        let private_live: BTreeSet<String> = private
            .iter()
            .filter(|r| loaded.rows.contains_key(*r))
            .cloned()
            .collect();

        // Candidate superset of the WHERE clause.
        let mut where_set: Option<BTreeSet<String>> = None;
        let mut used: Vec<(&FtsSpec, Synced)> = Vec::new();
        for m in &matches {
            let synced = match self.fts_sync(m.spec, loaded, Some(&private)) {
                Ok(s) => s,
                Err(e) => {
                    self.plan_note(format!("Seq Scan on {} (fts abandoned: {e})", base.q.name));
                    return Ok(None);
                }
            };
            let mut set: BTreeSet<String> = private_live.clone();
            if let Some(plan) = &m.plan {
                match synced.snap.candidates(plan) {
                    Ok(hits) => set.extend(
                        hits.into_iter()
                            .filter(|r| !private.contains(r) && loaded.rows.contains_key(r)),
                    ),
                    Err(e) => {
                        self.plan_note(format!("Seq Scan on {} (fts abandoned: {e})", base.q.name));
                        return Ok(None);
                    }
                }
            }
            where_set = Some(match where_set {
                None => set,
                Some(prev) => prev.intersection(&set).cloned().collect(),
            });
            used.push((m.spec, synced));
        }
        // Intersect with a btree equality, when there is one.
        if let (Some(ws), Some(selection)) = (&mut where_set, &select.selection)
            && let Some((col, value_expr)) =
                crate::sql::select::find_indexed_equality(selection, loaded)
            && let Ok(value) = self.eval(value_expr, outer)
            && let Some(col_def) = loaded.meta.column(&col)
            && let Ok(coerced) = value.cast(&col_def.ty)
            && let Some(ids) = loaded.index_lookup_eq(&col, &coerced)
        {
            let ids: HashSet<String> = ids.into_iter().collect();
            ws.retain(|r| ids.contains(r));
        }

        let rls_hidden = self.rls_select_hidden(&base.q);
        let visible = |rid: &str| rls_hidden.is_none_or(|h| !h.contains(rid));
        let schema = RowSchema::new(
            loaded
                .meta
                .columns
                .iter()
                .map(|c| FieldRef {
                    table: Some(base.alias.clone()),
                    name: c.name.clone(),
                    ty: c.ty.clone(),
                })
                .collect(),
        );
        let rowset_of = |rids: &BTreeSet<String>| -> RowSet {
            let rows: Vec<Tuple> = rids
                .iter()
                .filter(|r| visible(r))
                .filter_map(|r| loaded.rows.get(r))
                .map(|values| {
                    loaded
                        .meta
                        .columns
                        .iter()
                        .map(|c| values.get(&c.name).cloned().unwrap_or(SqlValue::Null))
                        .collect()
                })
                .collect();
            RowSet {
                schema: schema.clone(),
                rows,
            }
        };

        if let Some(req) = topk {
            match self.fts_topk(
                &req,
                select,
                outer,
                &base,
                &private,
                &private_live,
                where_set.as_ref(),
                &rowset_of,
            )? {
                Some(rs) => return Ok(Some(rs)),
                None if where_set.is_none() => return Ok(None),
                None => {}
            }
        }

        let ws = where_set.expect("a match conjunct exists when top-k is not used");
        let rs = rowset_of(&ws);
        let delta: usize = used.iter().map(|(_, s)| s.snap.delta_len()).sum();
        let names: Vec<&str> = used.iter().map(|(s, _)| s.name.as_str()).collect();
        let sync_desc: Vec<String> = used.iter().map(|(_, s)| s.describe()).collect();
        self.plan_note(format!(
            "Fts Index Scan using {} on {} (candidates {}, delta {}, {})",
            dedup_join(&names),
            base.q.name,
            rs.rows.len(),
            delta,
            dedup_join(&sync_desc.iter().map(String::as_str).collect::<Vec<_>>()),
        ));
        Ok(Some(rs))
    }

    /// Recognize `ORDER BY guardian_fts_score(target, q[, cfg]) DESC … LIMIT
    /// k` that the top-k path may serve.
    fn fts_topk_request<'s, 'q>(
        &self,
        select: &'q Select,
        order_by: Option<&'q OrderBy>,
        limit_hint: Option<usize>,
        base: &BaseTable<'_>,
        specs: &'s [FtsSpec],
        matches: &[MatchConj<'_>],
    ) -> Option<TopKReq<'s, 'q>> {
        let k = limit_hint.filter(|k| *k > 0)?;
        if crate::sql::select::select_has_aggregate(select)
            || select.distinct.is_some()
            || select.having.is_some()
            || select
                .selection
                .as_ref()
                .is_some_and(|e| !safe_topk_filter(e))
            || select.projection.iter().any(|item| match item {
                SelectItem::UnnamedExpr(e)
                | SelectItem::ExprWithAlias { expr: e, .. }
                | SelectItem::ExprWithAliases { expr: e, .. } => {
                    crate::sql::select::expr_has_window(e)
                }
                _ => false,
            })
            || !matches!(&select.group_by, GroupByExpr::Expressions(e, _) if e.is_empty())
        {
            return None;
        }
        let exprs = match order_by.map(|ob| &ob.kind) {
            Some(OrderByKind::Expressions(exprs)) if !exprs.is_empty() => exprs,
            _ => return None,
        };
        if exprs
            .iter()
            .any(|e| crate::sql::select::expr_has_window(&e.expr))
        {
            return None;
        }
        let first = &exprs[0];
        if first.options.asc.unwrap_or(true) {
            return None;
        }
        let call = self.fts_score_key(&first.expr, select)?;
        let Expr::Function(f) = call else {
            return None;
        };
        let args = plain_args(&f.args)?;
        if !(2..=3).contains(&args.len()) || !args[1..].iter().all(|a| row_constant(a)) {
            return None;
        }
        let spec = self.fts_target(args[0], &base.alias, specs)?;
        // NULL targets sort first under DESC unless NULLS LAST; a match
        // conjunct on the same target filters them out instead.
        let nulls_last = first.options.nulls_first == Some(false);
        let where_on_target = matches.iter().any(|m| std::ptr::eq(m.spec, spec));
        if !nulls_last && !where_on_target {
            return None;
        }
        Some(TopKReq {
            k,
            spec,
            key: &first.expr,
            q: args[1],
            cfg: args.get(2).copied(),
        })
    }

    /// The adaptive top-k loop. `Ok(None)`: decline (the caller falls back
    /// to the match candidates or the full scan).
    #[allow(clippy::too_many_arguments)]
    fn fts_topk(
        &self,
        req: &TopKReq<'_, '_>,
        select: &Select,
        outer: &[Frame],
        base: &BaseTable<'_>,
        private: &HashSet<String>,
        private_live: &BTreeSet<String>,
        where_set: Option<&BTreeSet<String>>,
        rowset_of: &dyn Fn(&BTreeSet<String>) -> RowSet,
    ) -> Result<Option<RowSet>> {
        let loaded: &LoadedTable = base.loaded;
        let abandon = |why: String| {
            self.plan_note(format!(
                "Seq Scan on {} (fts abandoned: {why})",
                base.q.name
            ));
        };
        let config = match req.cfg {
            Some(c) => match self.eval(c, outer) {
                Ok(SqlValue::Null) | Err(_) => return Ok(None),
                Ok(v) => match query_config(self, None, Some(&v)) {
                    Ok(c) => c,
                    Err(_) => return Ok(None),
                },
            },
            None => match req.spec.default_config(self) {
                Ok(c) => c,
                Err(_) => return Ok(None),
            },
        };
        let plan = match self.eval(req.q, outer) {
            Ok(SqlValue::Text(s)) | Ok(SqlValue::Citext(s)) => match guardian_plan(&s, config) {
                Ok(Some(p)) => p,
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        let synced = match self.fts_sync(req.spec, loaded, Some(private)) {
            Ok(s) => s,
            Err(e) => {
                abandon(e.to_string());
                return Ok(None);
            }
        };
        let schema_rs = rowset_of(&BTreeSet::new());
        let mut fetch = req.k.saturating_mul(2).max(16);
        loop {
            let top = match synced.snap.top_k(&plan, fetch) {
                Ok(t) => t,
                Err(e) => {
                    abandon(e.to_string());
                    return Ok(None);
                }
            };
            let exhausted = top.len() < fetch;
            let s_min = top.last().map(|(_, s)| *s);
            let mut cand: BTreeSet<String> = private_live.clone();
            cand.extend(
                top.iter()
                    .filter(|(r, _)| !private.contains(r) && loaded.rows.contains_key(r))
                    .map(|(r, _)| r.clone()),
            );
            if let Some(ws) = where_set {
                cand.retain(|r| ws.contains(r));
            }
            let rs = rowset_of(&cand);
            let survivors = match &select.selection {
                Some(sel) => self.apply_where(rs.clone(), Some(sel), outer)?,
                None => rs.clone(),
            };
            // Exact scores of the survivors, as the pipeline will sort them.
            let mut scores: Vec<f64> = Vec::with_capacity(survivors.rows.len());
            for row in &survivors.rows {
                let mut frames: Vec<Frame> = outer
                    .iter()
                    .map(|f| Frame {
                        schema: f.schema,
                        row: f.row,
                    })
                    .collect();
                frames.push(Frame {
                    schema: &schema_rs.schema,
                    row,
                });
                let key = self.fts_sort_value(req.key, select, &frames)?;
                if let Some(s) = key {
                    scores.push(s);
                }
            }
            scores.sort_by(|a, b| b.total_cmp(a));
            // Anything outside the candidates scores at most `bound`
            // (tantivy's k-th score, with a float margin), or is a non-match
            // (score 0) once every match was fetched.
            let bound = if exhausted {
                0.0
            } else {
                let s = f64::from(s_min.unwrap_or(0.0));
                s + s.abs() * 1e-3 + 1e-6
            };
            if scores.len() >= req.k && scores[req.k - 1] > bound {
                self.plan_note(format!(
                    "Fts Top-K Scan using {} on {} (k {}, fetched {}, candidates {}, delta {}, {})",
                    req.spec.name,
                    base.q.name,
                    req.k,
                    top.len(),
                    rs.rows.len(),
                    synced.snap.delta_len(),
                    synced.describe()
                ));
                return Ok(Some(rs));
            }
            if exhausted {
                if where_set.is_none() {
                    abandon(format!(
                        "fewer than {} rows score above non-matching rows",
                        req.k
                    ));
                }
                return Ok(None);
            }
            fetch = fetch.saturating_mul(2);
        }
    }

    /// Evaluate the ORDER BY key (a score call, or an alias of one).
    fn fts_sort_value(&self, key: &Expr, select: &Select, frames: &[Frame]) -> Result<Option<f64>> {
        let call = self.fts_score_key(key, select).unwrap_or(key);
        Ok(self.eval(call, frames)?.as_f64())
    }

    // ---- functions ------------------------------------------------------

    /// `guardian_fts_match(tsvector, text[, regconfig])` with the call-site
    /// target expression (for the configuration default).
    pub(crate) fn fts_match_values(
        &self,
        target: Option<&Expr>,
        args: &[SqlValue],
    ) -> Result<SqlValue> {
        check_arity("guardian_fts_match", args.len())?;
        if args.iter().any(SqlValue::is_null) {
            return Ok(SqlValue::Null);
        }
        let lexemes = tsvector_arg(&args[0], "guardian_fts_match")?;
        let query = text_arg(&args[1], "guardian_fts_match", 1)?;
        let config = query_config(self, target, args.get(2))?;
        let matched = match guardian_plan(&query, config)? {
            Some(plan) => Prepared::new(&plan).matches(&single_view(&lexemes)),
            None => false,
        };
        Ok(SqlValue::Bool(matched))
    }

    /// `guardian_fts_match` from the evaluator (AST available).
    pub(crate) fn fts_match_call(
        &self,
        func: &sqlparser::ast::Function,
        args: &[SqlValue],
    ) -> Result<SqlValue> {
        let target = plain_args(&func.args).and_then(|a| a.first().copied());
        self.fts_match_values(target, args)
    }

    /// `guardian_fts_score(tsvector, text[, regconfig])` from the evaluator:
    /// BM25 under the statistics snapshot the call was bound to.
    pub(crate) fn fts_score_call(
        &self,
        func: &sqlparser::ast::Function,
        args: &[SqlValue],
    ) -> Result<SqlValue> {
        check_arity("guardian_fts_score", args.len())?;
        let key = func.to_string();
        let Some(binding) = self.fts_scores.borrow().get(&key).cloned() else {
            return Err(unbound_score(&key));
        };
        if args.iter().any(SqlValue::is_null) {
            return Ok(SqlValue::Null);
        }
        let lexemes = tsvector_arg(&args[0], "guardian_fts_score")?;
        let query = text_arg(&args[1], "guardian_fts_score", 1)?;
        let config = match args.get(2) {
            Some(v) => query_config(self, None, Some(v))?,
            None => binding.default_config,
        };
        let cache_key = (query, config.name());
        let cached = binding.prepared.lock().get(&cache_key).cloned();
        let prepared = match cached {
            Some(p) => p,
            None => {
                let p = match guardian_plan(&cache_key.0, config)? {
                    Some(plan) => Some(Arc::new(binding.snap.prepare(&plan).map_err(sql_err)?)),
                    None => None,
                };
                binding.prepared.lock().insert(cache_key, p.clone());
                p
            }
        };
        let score = prepared
            .and_then(|p| p.score(&single_view(&lexemes)))
            .unwrap_or(0.0);
        Ok(SqlValue::Float8(f64::from(score)))
    }

    /// The score pre-pass: bind every `guardian_fts_score` call of this query
    /// block to a statistics snapshot. The returned scope restores the
    /// enclosing block's bindings when the block finishes.
    pub(crate) fn fts_bind_scores(
        &self,
        select: &Select,
        order_by: Option<&OrderBy>,
    ) -> Result<ScoreScope<'_>> {
        let mut scope = ScoreScope {
            exec: self,
            saved: Vec::new(),
        };
        let mut calls: Vec<sqlparser::ast::Function> = Vec::new();
        let mut collect = |e: &Expr| {
            crate::sql::select::walk_expr(e, &mut |n| {
                if let Expr::Function(f) = n
                    && function_dispatch_name(&f.name) == "guardian_fts_score"
                {
                    calls.push(f.clone());
                }
            })
        };
        for item in &select.projection {
            if let SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. } = item {
                collect(e);
            }
        }
        if let Some(w) = &select.selection {
            collect(w);
        }
        if let Some(h) = &select.having {
            collect(h);
        }
        if let Some(OrderByKind::Expressions(exprs)) = order_by.map(|o| &o.kind) {
            for e in exprs {
                collect(&e.expr);
            }
        }
        if calls.is_empty() {
            return Ok(scope);
        }
        let base = self.fts_base_table(select);
        for f in &calls {
            let key = f.to_string();
            if scope.saved.iter().any(|(k, _)| k == &key) {
                continue;
            }
            let binding = self.bind_one_score(f, base.as_ref())?;
            let prev = self
                .fts_scores
                .borrow_mut()
                .insert(key.clone(), Arc::new(binding));
            scope.saved.push((key, prev));
        }
        Ok(scope)
    }

    fn bind_one_score(
        &self,
        f: &sqlparser::ast::Function,
        base: Option<&BaseTable<'_>>,
    ) -> Result<ScoreBinding> {
        let text = f.to_string();
        let base = base.ok_or_else(|| unbound_score(&text))?;
        let args = plain_args(&f.args).ok_or_else(|| unbound_score(&text))?;
        check_arity("guardian_fts_score", args.len())?;
        let loaded: &LoadedTable = base.loaded;
        let specs = table_specs(&self.catalog, &loaded.meta);
        let spec = self
            .fts_target(args[0], &base.alias, &specs)
            .ok_or_else(|| unbound_score(&text))?;
        if self.fts.is_none() {
            return Err(unbound_score(&text));
        }
        let private = self.fts_private(&loaded.meta.storage_collection);
        let synced = self
            .fts_sync(spec, loaded, private.as_ref())
            .map_err(sql_err)?;
        Ok(ScoreBinding {
            snap: synced.snap,
            default_config: spec.default_config(self)?,
            prepared: Mutex::new(HashMap::new()),
        })
    }
}

fn unbound_score(call: &str) -> SqlError {
    SqlError::FeatureNotSupported(format!(
        "{call}: guardian_fts_score needs a single-table query whose table has a full-text \
         (gin) index on the first argument (a tsvector column or the index expression)"
    ))
}

fn dedup_join(items: &[&str]) -> String {
    let mut seen: Vec<&str> = Vec::new();
    for i in items {
        if !seen.contains(i) {
            seen.push(i);
        }
    }
    seen.join(", ")
}

/// A recognized top-k request.
struct TopKReq<'s, 'q> {
    k: usize,
    spec: &'s FtsSpec,
    /// The ORDER BY key expression (a score call or its alias).
    key: &'q Expr,
    q: &'q Expr,
    cfg: Option<&'q Expr>,
}
