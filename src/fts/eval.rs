//! The exact per-document evaluator (evaluator (a)).
//!
//! [`Prepared`] compiles a [`Plan`] once (fuzzy DFAs, and — with statistics —
//! the per-node BM25 weights) and then evaluates documents given as one
//! sorted lexeme slice per field. Matching is exact and agrees with the
//! tantivy compilation node for node; with statistics, the score equals the
//! score tantivy computes for the same document under the same
//! [`FtsStats`] snapshot:
//!
//! | node | match | score |
//! |---|---|---|
//! | Term | lexeme present | `w.score(fieldnorm_id, tf)`, tf = #positions (≥ 1) |
//! | Phrase | ∩ᵢ (pos(tᵢ) − offᵢ) ≠ ∅ | `w.score(fieldnorm_id, \|∩\|)` |
//! | Prefix | some lexeme starts with it | 1.0 |
//! | Fuzzy | some lexeme within distance | 1.0 |
//! | All | always | 1.0 |
//! | Bool | must ∧ ¬must_not ∧ (must ≠ ∅ ∨ some should) | Σ matching must + should |
//! | Boost | child | child × boost |
//!
//! A positionless lexeme is indexed as one token at position 0, so here it
//! has the single position 0.

use super::query::Plan;
use super::score::{FtsStats, fieldnorm, find, indexable};
use super::{LexemeRef, Result};
use levenshtein_automata::{DFA, Distance, LevenshteinAutomatonBuilder};
use std::sync::OnceLock;
use tantivy::fieldnorm::FieldNormReader;
use tantivy::query::Bm25Weight;

/// A plan compiled for per-document evaluation.
pub struct Prepared {
    root: Node,
}

enum Node {
    Term {
        field: usize,
        word: String,
        weight: Option<Bm25Weight>,
    },
    Phrase {
        field: usize,
        terms: Vec<(usize, String)>,
        max_offset: usize,
        weight: Option<Bm25Weight>,
    },
    Prefix {
        field: usize,
        prefix: String,
    },
    Fuzzy {
        field: usize,
        dfa: DFA,
    },
    All,
    Bool {
        must: Vec<Node>,
        should: Vec<Node>,
        must_not: Vec<Node>,
    },
    Boost(Box<Node>, f32),
}

/// One `LevenshteinAutomatonBuilder` per distance, transposition cost one
/// (what tantivy's `FuzzyTermQuery::new(term, d, true)` uses).
fn lev_builder(distance: u8) -> &'static LevenshteinAutomatonBuilder {
    static BUILDERS: [OnceLock<LevenshteinAutomatonBuilder>; 3] =
        [OnceLock::new(), OnceLock::new(), OnceLock::new()];
    let d = distance.min(2);
    BUILDERS[d as usize].get_or_init(|| LevenshteinAutomatonBuilder::new(d, true))
}

impl Prepared {
    /// Compile for matching only (scores are 1.0 per scoring leaf).
    pub fn new(plan: &Plan) -> Prepared {
        Prepared {
            root: compile(plan, None).expect("compiling without statistics cannot fail"),
        }
    }

    /// Compile with BM25 weights from `stats`.
    pub fn with_stats(plan: &Plan, stats: &FtsStats) -> Result<Prepared> {
        Ok(Prepared {
            root: compile(plan, Some(stats))?,
        })
    }

    /// Whether the document matches. `doc[field]` is that field's sorted
    /// lexeme list; missing fields are empty.
    pub fn matches<L: LexemeRef>(&self, doc: &[&[L]]) -> bool {
        eval(&self.root, doc).is_some()
    }

    /// The document's score, or `None` if it does not match.
    pub fn score<L: LexemeRef>(&self, doc: &[&[L]]) -> Option<f32> {
        eval(&self.root, doc)
    }
}

fn compile(plan: &Plan, stats: Option<&FtsStats>) -> Result<Node> {
    Ok(match plan {
        Plan::Term { field, word } => Node::Term {
            field: *field as usize,
            word: word.clone(),
            weight: stats.map(|s| s.term_weight(*field, word)).transpose()?,
        },
        Plan::Phrase { field, terms } => {
            let words: Vec<&str> = terms.iter().map(|(_, w)| w.as_str()).collect();
            Node::Phrase {
                field: *field as usize,
                terms: terms.clone(),
                max_offset: terms.iter().map(|(o, _)| *o).max().unwrap_or(0),
                weight: stats.map(|s| s.phrase_weight(*field, &words)).transpose()?,
            }
        }
        Plan::Prefix { field, prefix } => Node::Prefix {
            field: *field as usize,
            prefix: prefix.clone(),
        },
        Plan::Fuzzy {
            field,
            word,
            distance,
        } => Node::Fuzzy {
            field: *field as usize,
            dfa: lev_builder(*distance).build_dfa(word),
        },
        Plan::All => Node::All,
        Plan::Bool {
            must,
            should,
            must_not,
        } => Node::Bool {
            must: must
                .iter()
                .map(|p| compile(p, stats))
                .collect::<Result<_>>()?,
            should: should
                .iter()
                .map(|p| compile(p, stats))
                .collect::<Result<_>>()?,
            must_not: must_not
                .iter()
                .map(|p| compile(p, stats))
                .collect::<Result<_>>()?,
        },
        Plan::Boost(child, b) => Node::Boost(Box::new(compile(child, stats)?), *b),
    })
}

fn field_of<'a, L>(doc: &[&'a [L]], field: usize) -> &'a [L] {
    doc.get(field).copied().unwrap_or(&[])
}

fn fieldnorm_id<L: LexemeRef>(lexemes: &[L]) -> u8 {
    FieldNormReader::fieldnorm_to_id(fieldnorm(lexemes))
}

/// Positions as indexed: a positionless lexeme is one token at 0.
fn indexed_positions<L: LexemeRef>(lex: &L) -> &[u16] {
    let p = lex.positions();
    if p.is_empty() { &[0] } else { p }
}

fn eval<L: LexemeRef>(node: &Node, doc: &[&[L]]) -> Option<f32> {
    match node {
        Node::Term {
            field,
            word,
            weight,
        } => {
            let lexemes = field_of(doc, *field);
            let lex = find(lexemes, word)?;
            Some(match weight {
                Some(w) => w.score(fieldnorm_id(lexemes), lex.positions().len().max(1) as u32),
                None => 1.0,
            })
        }
        Node::Phrase {
            field,
            terms,
            max_offset,
            weight,
        } => {
            let lexemes = field_of(doc, *field);
            // Shift every term's positions by (max_offset - offset), as
            // tantivy's PhraseScorer does, and intersect.
            let mut acc: Option<Vec<u32>> = None;
            for (off, word) in terms {
                let lex = find(lexemes, word)?;
                let shift = (*max_offset - *off) as u32;
                let shifted: Vec<u32> = indexed_positions(lex)
                    .iter()
                    .map(|p| u32::from(*p) + shift)
                    .collect();
                acc = Some(match acc {
                    None => shifted,
                    Some(prev) => intersect_sorted(&prev, &shifted),
                });
                if acc.as_ref().is_some_and(Vec::is_empty) {
                    return None;
                }
            }
            let count = acc.map_or(0, |v| v.len()) as u32;
            if count == 0 {
                return None;
            }
            Some(match weight {
                Some(w) => w.score(fieldnorm_id(lexemes), count),
                None => 1.0,
            })
        }
        Node::Prefix { field, prefix } => {
            let lexemes = field_of(doc, *field);
            let start = lexemes.partition_point(|l| l.word() < prefix.as_str());
            lexemes[start..]
                .iter()
                .take_while(|l| l.word().starts_with(prefix.as_str()))
                .any(|l| indexable(l.word()))
                .then_some(1.0)
        }
        Node::Fuzzy { field, dfa } => field_of(doc, *field)
            .iter()
            .any(|l| indexable(l.word()) && matches!(dfa.eval(l.word()), Distance::Exact(_)))
            .then_some(1.0),
        Node::All => Some(1.0),
        Node::Bool {
            must,
            should,
            must_not,
        } => {
            if must.is_empty() && should.is_empty() {
                return None;
            }
            let mut score = 0.0f32;
            for m in must {
                score += eval(m, doc)?;
            }
            if must_not.iter().any(|n| eval(n, doc).is_some()) {
                return None;
            }
            let mut any_should = false;
            for s in should {
                if let Some(v) = eval(s, doc) {
                    score += v;
                    any_should = true;
                }
            }
            if must.is_empty() && !any_should {
                return None;
            }
            Some(score)
        }
        Node::Boost(child, b) => eval(child, doc).map(|s| s * b),
    }
}

fn intersect_sorted(a: &[u32], b: &[u32]) -> Vec<u32> {
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::new();
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                out.push(a[i]);
                i += 1;
                j += 1;
            }
        }
    }
    out
}
