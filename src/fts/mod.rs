//! Tantivy-backed full-text index core (RFC 0006, feature `fts-index`).
//!
//! This module is storage- and SQL-agnostic: it compiles without the `sql`
//! feature so native document stores can use it directly. The SQL layer
//! (`crate::sql::fts_index`, M4) and the store indexer (M5) sit on top.
//!
//! Layers:
//! * [`query`] — the guardian query language ([`FtsQuery`]: terms, phrases,
//!   prefix, fuzzy, boolean operators, boosts, `field:`), its parser, the
//!   `tsquery` lowering, and the canonical boolean [`Plan`] every evaluator
//!   shares.
//! * [`eval`] — the exact per-document evaluator over lexeme lists
//!   (evaluator (a)); with a statistics snapshot it also produces the BM25
//!   score tantivy would produce for the same document.
//! * [`score`] — BM25 statistics ([`FtsStats`]) mirroring tantivy's
//!   `Bm25StatisticsProvider` semantics (committed searcher + in-memory delta).
//! * [`engine`] — [`FtsIndex`]: the persistent per-node index with commit
//!   payload identity, reconcile-by-content-hash, the in-memory delta, a
//!   process-wide registry and the background committer.
//!
//! The index is local derived state, never replicated: rebuilding from rows
//! is always correct, and every result the index produces equals what the
//! exact evaluator produces over the same rows.

pub mod engine;
pub mod eval;
pub mod query;
pub mod score;
pub mod tokenizer;

pub use engine::{
    DEFAULT_DELTA_COMMIT_ROWS, DEFAULT_MAX_OPEN_WRITERS, DEFAULT_WRITER_MEMORY_BYTES, FtsIndex,
    FtsIndexOptions, FtsIndexStats, FtsSnapshot, INDEX_FORMAT_VERSION, ReconcileOutcome, ViewRow,
};
pub use eval::Prepared;
pub use query::{FtsQuery, Leaf, ParseOptions, Plan, parse_query};
pub use score::FtsStats;

use crate::text::analyzer::{self, MAX_POS, TsConfig};

/// One lexeme with its positions. Invariants (the `tsvector` ones): positions
/// sorted, unique, in `1..=MAX_POS`; an empty list means "positionless".
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Lexeme {
    pub word: String,
    pub positions: Vec<u16>,
}

/// Read access to a lexeme, so the evaluator runs directly over the SQL
/// layer's `TsLexeme` without converting each row.
pub trait LexemeRef {
    fn word(&self) -> &str;
    fn positions(&self) -> &[u16];
}

impl LexemeRef for Lexeme {
    fn word(&self) -> &str {
        &self.word
    }
    fn positions(&self) -> &[u16] {
        &self.positions
    }
}

#[cfg(feature = "sql")]
impl LexemeRef for crate::relational::fts::TsLexeme {
    fn word(&self) -> &str {
        &self.word
    }
    fn positions(&self) -> &[u16] {
        &self.positions
    }
}

#[cfg(feature = "sql")]
impl From<&crate::relational::fts::TsLexeme> for Lexeme {
    fn from(l: &crate::relational::fts::TsLexeme) -> Self {
        Lexeme {
            word: l.word.clone(),
            positions: l.positions.clone(),
        }
    }
}

#[cfg(feature = "sql")]
impl From<crate::relational::fts::TsLexeme> for Lexeme {
    fn from(l: crate::relational::fts::TsLexeme) -> Self {
        Lexeme {
            word: l.word,
            positions: l.positions,
        }
    }
}

/// The indexed content of one row/document: one sorted lexeme list per
/// index field (field ordinal = position in [`FtsIndexOptions::fields`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FtsDoc {
    pub fields: Vec<Vec<Lexeme>>,
}

impl FtsDoc {
    /// A single-field document (the SQL case).
    pub fn single(lexemes: Vec<Lexeme>) -> Self {
        FtsDoc {
            fields: vec![lexemes],
        }
    }

    /// Analyze raw text per field with the shared analyzer.
    pub fn from_texts<S: AsRef<str>>(config: TsConfig, texts: &[S]) -> Self {
        FtsDoc {
            fields: texts
                .iter()
                .map(|t| analyze_lexemes(config, t.as_ref()))
                .collect(),
        }
    }

    /// The evaluator's per-field view (`Prepared::matches(&doc.view())`).
    pub fn view(&self) -> Vec<&[Lexeme]> {
        self.fields.iter().map(Vec::as_slice).collect()
    }

    /// Stable 64-bit content hash (BLAKE3 over words and positions per
    /// field), usable as the reconcile hash for documents without a better
    /// source-level hash.
    pub fn content_hash(&self) -> u64 {
        let mut h = blake3::Hasher::new();
        h.update(&(self.fields.len() as u64).to_le_bytes());
        for field in &self.fields {
            h.update(&(field.len() as u64).to_le_bytes());
            for lex in field {
                h.update(&(lex.word.len() as u64).to_le_bytes());
                h.update(lex.word.as_bytes());
                h.update(&(lex.positions.len() as u64).to_le_bytes());
                for p in &lex.positions {
                    h.update(&p.to_le_bytes());
                }
            }
        }
        hash64(h.finalize().as_bytes())
    }

    fn normalize(&mut self) {
        for field in &mut self.fields {
            field.sort_by(|a, b| a.word.cmp(&b.word));
            field.dedup_by(|b, a| {
                if a.word == b.word {
                    a.positions.append(&mut b.positions);
                    true
                } else {
                    false
                }
            });
            for lex in field.iter_mut() {
                lex.positions
                    .iter_mut()
                    .for_each(|p| *p = (*p).clamp(1, MAX_POS));
                lex.positions.sort_unstable();
                lex.positions.dedup();
                lex.positions.truncate(analyzer::MAX_NUM_POS);
            }
        }
    }
}

/// Analyze `text` into `tsvector`-shaped lexemes (sorted, merged positions).
pub fn analyze_lexemes(config: TsConfig, text: &str) -> Vec<Lexeme> {
    analyzer::lexemes(config, text)
        .into_iter()
        .map(|(word, positions)| Lexeme { word, positions })
        .collect()
}

/// BLAKE3 digest bytes truncated to a little-endian u64.
pub fn hash64(digest: &[u8; 32]) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&digest[..8]);
    u64::from_le_bytes(b)
}

/// Errors from the full-text core. Every variant maps to a SQLSTATE the SQL
/// layer can surface; none of them is a sidecar-routable code.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum FtsError {
    /// Malformed guardian query text — `42601`.
    #[error("syntax error in full-text query: {0}")]
    Syntax(String),
    /// A recognised but unsupported construct (phrase slop, …) — `0A000`.
    #[error("{0}")]
    NotSupported(String),
    /// A bad parameter value (fuzzy distance > 2, unknown field, …) — `22023`.
    #[error("{0}")]
    InvalidParameter(String),
    /// An index/storage failure (tantivy, I/O, lock held by another
    /// process). Callers fail open (full scan) — `XX000` if surfaced.
    #[error("full-text index error: {0}")]
    Index(String),
}

impl FtsError {
    /// The PostgreSQL SQLSTATE for this error.
    pub fn sqlstate(&self) -> &'static str {
        match self {
            FtsError::Syntax(_) => "42601",
            FtsError::NotSupported(_) => "0A000",
            FtsError::InvalidParameter(_) => "22023",
            FtsError::Index(_) => "XX000",
        }
    }
}

impl From<tantivy::TantivyError> for FtsError {
    fn from(e: tantivy::TantivyError) -> Self {
        FtsError::Index(e.to_string())
    }
}

impl From<std::io::Error> for FtsError {
    fn from(e: std::io::Error) -> Self {
        FtsError::Index(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, FtsError>;

#[cfg(test)]
mod tests;
