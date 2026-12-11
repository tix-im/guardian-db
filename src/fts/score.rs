//! BM25 statistics shared by the index path and the per-document path.
//!
//! [`FtsStats`] is a [`Bm25StatisticsProvider`] over one consistent snapshot:
//! the committed searcher's statistics plus the in-memory delta's documents.
//! It follows tantivy's semantics exactly — deleted-but-unmerged committed
//! documents keep counting until a merge drops them, so a delta document
//! that shadows a committed one is counted twice, in both paths alike — and
//! adds two guards tantivy does not need:
//!
//! * `df ≤ N` (tantivy's `idf` asserts it; delta + committed sums could
//!   otherwise exceed it transiently);
//! * `N = 0` reports one document and one token (avgdl = 1) instead of the
//!   NaN avgdl `0 / 0` would give — no document matches an empty index, so
//!   only transaction-private rows scored against it observe the guard, and
//!   they do so identically with and without the index.
//!
//! The per-document BM25 table lives in [`super::eval`]; it calls
//! [`Bm25Weight::for_terms`] with these statistics, so both paths share
//! tantivy's exact float pipeline.

use super::engine::DeltaMap;
use super::{LexemeRef, Result};
use std::sync::Arc;
use tantivy::query::{Bm25StatisticsProvider, Bm25Weight};
use tantivy::schema::Field;
use tantivy::tokenizer::MAX_TOKEN_LEN;
use tantivy::{Searcher, Term};

/// Statistics snapshot: committed searcher + delta documents.
#[derive(Clone)]
pub struct FtsStats {
    searcher: Option<Searcher>,
    delta: Arc<DeltaMap>,
    fields: Arc<[Field]>,
    delta_docs: u64,
    delta_tokens: Vec<u64>,
}

impl FtsStats {
    pub(crate) fn new(
        searcher: Option<Searcher>,
        delta: Arc<DeltaMap>,
        fields: Arc<[Field]>,
    ) -> Self {
        let mut delta_docs = 0u64;
        let mut delta_tokens = vec![0u64; fields.len()];
        for entry in delta.values() {
            if let Some(doc) = &entry.doc {
                delta_docs += 1;
                for (ord, slot) in delta_tokens.iter_mut().enumerate() {
                    if let Some(lexemes) = doc.fields.get(ord) {
                        *slot += u64::from(fieldnorm(lexemes));
                    }
                }
            }
        }
        FtsStats {
            searcher,
            delta,
            fields,
            delta_docs,
            delta_tokens,
        }
    }

    /// The tantivy field for an index field ordinal.
    pub fn field(&self, ord: u32) -> Option<Field> {
        self.fields.get(ord as usize).copied()
    }

    pub fn num_fields(&self) -> usize {
        self.fields.len()
    }

    /// The BM25 weight for a term on field `ord` (what `TermQuery` uses).
    pub fn term_weight(&self, ord: u32, word: &str) -> Result<Bm25Weight> {
        let term = self.term(ord, word)?;
        Ok(Bm25Weight::for_terms(self, &[term])?)
    }

    /// The BM25 weight for a phrase (what `PhraseQuery` uses: idf summed
    /// over every phrase term, duplicates included).
    pub fn phrase_weight(&self, ord: u32, words: &[&str]) -> Result<Bm25Weight> {
        let terms = words
            .iter()
            .map(|w| self.term(ord, w))
            .collect::<Result<Vec<_>>>()?;
        Ok(Bm25Weight::for_terms(self, &terms)?)
    }

    fn term(&self, ord: u32, word: &str) -> Result<Term> {
        let field = self.field(ord).ok_or_else(|| {
            super::FtsError::InvalidParameter(format!("full-text field ordinal {ord} out of range"))
        })?;
        Ok(Term::from_field_text(field, word))
    }

    fn ord_of(&self, field: Field) -> Option<usize> {
        self.fields.iter().position(|f| *f == field)
    }

    fn raw_num_docs(&self) -> u64 {
        let committed: u64 = self
            .searcher
            .as_ref()
            .map(|s| {
                s.segment_readers()
                    .iter()
                    .map(|r| u64::from(r.max_doc()))
                    .sum()
            })
            .unwrap_or(0);
        committed + self.delta_docs
    }
}

impl Bm25StatisticsProvider for FtsStats {
    fn total_num_tokens(&self, field: Field) -> tantivy::Result<u64> {
        if self.raw_num_docs() == 0 {
            return Ok(1);
        }
        let mut total = 0u64;
        if let Some(searcher) = &self.searcher {
            for reader in searcher.segment_readers() {
                total += reader.inverted_index(field)?.total_num_tokens();
            }
        }
        if let Some(ord) = self.ord_of(field) {
            total += self.delta_tokens[ord];
        }
        Ok(total)
    }

    fn total_num_docs(&self) -> tantivy::Result<u64> {
        Ok(self.raw_num_docs().max(1))
    }

    fn doc_freq(&self, term: &Term) -> tantivy::Result<u64> {
        let mut df = match &self.searcher {
            Some(s) => s.doc_freq(term)?,
            None => 0,
        };
        if let (Some(ord), Some(word)) = (self.ord_of(term.field()), term.value().as_str()) {
            for entry in self.delta.values() {
                if let Some(doc) = &entry.doc
                    && let Some(lexemes) = doc.fields.get(ord)
                    && find(lexemes, word).is_some()
                {
                    df += 1;
                }
            }
        }
        Ok(df.min(self.total_num_docs()?))
    }
}

/// Whether tantivy indexes this lexeme (it silently drops tokens longer than
/// `MAX_TOKEN_LEN`; both evaluators mirror that).
#[inline]
pub(crate) fn indexable(word: &str) -> bool {
    word.len() <= MAX_TOKEN_LEN
}

/// Token count tantivy records as the field norm: one token per position,
/// one for a positionless lexeme.
pub(crate) fn fieldnorm<L: LexemeRef>(lexemes: &[L]) -> u32 {
    lexemes
        .iter()
        .filter(|l| indexable(l.word()))
        .map(|l| l.positions().len().max(1) as u32)
        .sum()
}

/// Binary-search a sorted lexeme list.
pub(crate) fn find<'a, L: LexemeRef>(lexemes: &'a [L], word: &str) -> Option<&'a L> {
    if !indexable(word) {
        return None;
    }
    lexemes
        .binary_search_by(|l| l.word().cmp(word))
        .ok()
        .map(|i| &lexemes[i])
}
