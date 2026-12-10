//! The guardian full-text query language, its parser, and the canonical
//! boolean [`Plan`] shared by every evaluator.
//!
//! # Syntax
//!
//! ```text
//! query    := or
//! or       := and ( "OR" and )*
//! and      := unary ( ["AND"] unary )*          -- juxtaposition is AND
//! unary    := ("NOT" | "-") unary | "+" unary | primary
//! primary  := [field ":"] atom ["^" number]
//! atom     := "(" query ")"
//!           | '"' words '"'                     -- phrase ("…"~N: 0A000)
//!           | word "*"                          -- prefix (lowercased only)
//!           | word "~" [0|1|2]                  -- fuzzy (default 2; lowercased only)
//!           | word                              -- analyzed like to_tsvector
//! ```
//!
//! Operator keywords are upper-case only (`and`/`or`/`not` are ordinary
//! words, usually stop words). `field:` is accepted only when the caller
//! passes field names ([`ParseOptions::fields`]); otherwise `a:b` is an
//! ordinary word that the analyzer splits.
//!
//! Plain words and phrases are analyzed with the shared analyzer, so they
//! normalize exactly like indexed text: a word that analyzes to several
//! lexemes (`state-of-the-art`, `foo.bar`) becomes a phrase over its
//! lexeme positions, and words that analyze away (stop words) are dropped
//! with the tree rewritten around them, like `to_tsquery`. A query that
//! analyzes to nothing matches nothing.

use super::{FtsError, Result};
use crate::text::analyzer::{self, TsConfig};

/// Most edits a fuzzy term may allow (tantivy's `FuzzyTermQuery` limit).
pub const MAX_FUZZY_DISTANCE: u8 = 2;

/// Default edit distance for `term~` without a number (Lucene's default).
pub const DEFAULT_FUZZY_DISTANCE: u8 = 2;

/// An analyzed query leaf.
#[derive(Debug, Clone, PartialEq)]
pub enum Leaf {
    /// One normalized lexeme.
    Term(String),
    /// Two or more `(offset, lexeme)` pairs, offsets relative to the first
    /// lexeme's position (analyzer gaps from stop words are kept).
    Phrase(Vec<(usize, String)>),
    /// Lexemes starting with this (lower-cased, unstemmed) prefix.
    Prefix(String),
    /// Lexemes within this Levenshtein distance (transposition = 1 edit) of
    /// the lower-cased, unstemmed word.
    Fuzzy(String, u8),
}

/// The analyzed query AST.
#[derive(Debug, Clone, PartialEq)]
pub enum FtsQuery {
    /// A leaf on one field (`Some(ordinal)`) or on every default field.
    Leaf {
        field: Option<u32>,
        leaf: Leaf,
    },
    And(Vec<FtsQuery>),
    Or(Vec<FtsQuery>),
    Not(Box<FtsQuery>),
    Boost(Box<FtsQuery>, f32),
}

/// Parser configuration.
#[derive(Debug, Clone, Copy)]
pub struct ParseOptions<'a> {
    /// Text search configuration used to analyze words and phrases.
    pub config: TsConfig,
    /// Field names accepted in `field:` syntax (ordinal = index). `None`
    /// disables field syntax (the SQL case).
    pub fields: Option<&'a [String]>,
}

impl<'a> ParseOptions<'a> {
    pub fn new(config: TsConfig) -> Self {
        ParseOptions {
            config,
            fields: None,
        }
    }

    pub fn with_fields(mut self, fields: &'a [String]) -> Self {
        self.fields = Some(fields);
        self
    }
}

/// Parse and analyze guardian query text. `Ok(None)` is the empty query
/// (nothing left after analysis), which matches nothing.
pub fn parse_query(input: &str, opts: &ParseOptions<'_>) -> Result<Option<FtsQuery>> {
    let tokens = lex(input, opts)?;
    let mut p = Parser {
        tokens,
        pos: 0,
        opts,
        scope: None,
        depth: 0,
    };
    if p.tokens.is_empty() {
        return Ok(None);
    }
    let q = p.parse_or()?;
    if p.pos < p.tokens.len() {
        return Err(FtsError::Syntax(format!(
            "unexpected {} in \"{input}\"",
            p.tokens[p.pos].describe()
        )));
    }
    Ok(q)
}

// ---------------------------------------------------------------------------
// Lexer.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    LParen,
    RParen,
    And,
    Or,
    Not,
    Plus,
    Minus,
    /// `field:` prefix (resolved ordinal).
    Field(u32),
    Word(String),
    Prefix(String),
    Fuzzy(String, u8),
    Phrase(String),
    Boost(f32),
}

impl Tok {
    fn describe(&self) -> String {
        match self {
            Tok::LParen => "\"(\"".into(),
            Tok::RParen => "\")\"".into(),
            Tok::And => "AND".into(),
            Tok::Or => "OR".into(),
            Tok::Not => "NOT".into(),
            Tok::Plus => "\"+\"".into(),
            Tok::Minus => "\"-\"".into(),
            Tok::Field(_) => "field prefix".into(),
            Tok::Word(w) | Tok::Prefix(w) | Tok::Fuzzy(w, _) => format!("\"{w}\""),
            Tok::Phrase(p) => format!("\"\\\"{p}\\\"\""),
            Tok::Boost(b) => format!("\"^{b}\""),
        }
    }
}

fn is_delim(c: char) -> bool {
    c.is_whitespace() || matches!(c, '(' | ')' | '"' | '^')
}

fn lex(input: &str, opts: &ParseOptions<'_>) -> Result<Vec<Tok>> {
    let chars: Vec<char> = input.chars().collect();
    let n = chars.len();
    let mut out = Vec::new();
    let mut i = 0;
    // Whether the previous token ends an operand (so `^` may follow).
    let operand_end = |t: Option<&Tok>| {
        matches!(
            t,
            Some(Tok::RParen | Tok::Word(_) | Tok::Prefix(_) | Tok::Fuzzy(..) | Tok::Phrase(_))
        )
    };
    while i < n {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        match c {
            '(' => {
                out.push(Tok::LParen);
                i += 1;
            }
            ')' => {
                out.push(Tok::RParen);
                i += 1;
            }
            '"' => {
                let start = i + 1;
                let Some(len) = chars[start..].iter().position(|&c| c == '"') else {
                    return Err(FtsError::Syntax(format!(
                        "unterminated phrase in \"{input}\""
                    )));
                };
                let text: String = chars[start..start + len].iter().collect();
                i = start + len + 1;
                if i < n && chars[i] == '~' {
                    return Err(FtsError::NotSupported(
                        "phrase slop (\"…\"~N) is not supported in full-text queries".into(),
                    ));
                }
                out.push(Tok::Phrase(text));
            }
            '^' => {
                if !operand_end(out.last()) {
                    return Err(FtsError::Syntax(format!(
                        "boost \"^\" must follow a term, phrase or group in \"{input}\""
                    )));
                }
                let start = i + 1;
                let mut j = start;
                while j < n && (chars[j].is_ascii_digit() || chars[j] == '.') {
                    j += 1;
                }
                let num: String = chars[start..j].iter().collect();
                let boost: f32 = num.parse().map_err(|_| {
                    FtsError::Syntax(format!("invalid boost \"^{num}\" in \"{input}\""))
                })?;
                if !boost.is_finite() {
                    return Err(FtsError::Syntax(format!(
                        "invalid boost \"^{num}\" in \"{input}\""
                    )));
                }
                if j < n && !is_delim(chars[j]) {
                    return Err(FtsError::Syntax(format!(
                        "invalid boost \"^{num}{}\" in \"{input}\"",
                        chars[j]
                    )));
                }
                out.push(Tok::Boost(boost));
                i = j;
            }
            '+' | '-' => {
                if i + 1 >= n
                    || (is_delim(chars[i + 1]) && chars[i + 1] != '(' && chars[i + 1] != '"')
                {
                    return Err(FtsError::Syntax(format!("dangling \"{c}\" in \"{input}\"")));
                }
                out.push(if c == '+' { Tok::Plus } else { Tok::Minus });
                i += 1;
            }
            _ => {
                let start = i;
                while i < n && !is_delim(chars[i]) && chars[i] != '~' && chars[i] != '*' {
                    i += 1;
                }
                let word: String = chars[start..i].iter().collect();
                // `field:` prefix.
                if let Some(fields) = opts.fields
                    && let Some(colon) = word.find(':')
                {
                    let name = &word[..colon];
                    if is_identifier(name) {
                        let Some(ord) = fields.iter().position(|f| f == name) else {
                            return Err(FtsError::InvalidParameter(format!(
                                "unknown full-text field \"{name}\""
                            )));
                        };
                        out.push(Tok::Field(ord as u32));
                        // Re-lex the remainder (empty when a group or phrase
                        // follows: `title:(a b)`, `title:"a b"`).
                        i = start + name.chars().count() + 1;
                        continue;
                    }
                }
                if i < n && chars[i] == '*' {
                    i += 1;
                    if i < n && !is_delim(chars[i]) {
                        return Err(FtsError::Syntax(format!(
                            "\"*\" is only allowed at the end of a term in \"{input}\""
                        )));
                    }
                    if word.is_empty() {
                        return Err(FtsError::Syntax(format!(
                            "\"*\" needs a prefix in \"{input}\""
                        )));
                    }
                    out.push(Tok::Prefix(word));
                    continue;
                }
                if i < n && chars[i] == '~' {
                    i += 1;
                    let dstart = i;
                    while i < n && chars[i].is_ascii_digit() {
                        i += 1;
                    }
                    if i < n && !is_delim(chars[i]) {
                        return Err(FtsError::Syntax(format!(
                            "invalid fuzzy suffix after \"{word}\" in \"{input}\""
                        )));
                    }
                    if word.is_empty() {
                        return Err(FtsError::Syntax(format!(
                            "\"~\" needs a term in \"{input}\""
                        )));
                    }
                    let digits: String = chars[dstart..i].iter().collect();
                    let d = if digits.is_empty() {
                        DEFAULT_FUZZY_DISTANCE
                    } else {
                        match digits.parse::<u32>() {
                            Ok(d) if d <= MAX_FUZZY_DISTANCE as u32 => d as u8,
                            _ => {
                                return Err(FtsError::InvalidParameter(format!(
                                    "fuzzy distance {digits} is out of range (0..={MAX_FUZZY_DISTANCE})"
                                )));
                            }
                        }
                    };
                    out.push(Tok::Fuzzy(word, d));
                    continue;
                }
                if word.is_empty() {
                    // A lone `~` or `*` at token start.
                    return Err(FtsError::Syntax(format!(
                        "unexpected \"{c}\" in \"{input}\""
                    )));
                }
                out.push(match word.as_str() {
                    "AND" => Tok::And,
                    "OR" => Tok::Or,
                    "NOT" => Tok::Not,
                    _ => Tok::Word(word),
                });
            }
        }
    }
    Ok(out)
}

fn is_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
}

// ---------------------------------------------------------------------------
// Parser.
// ---------------------------------------------------------------------------

struct Parser<'o, 'a> {
    tokens: Vec<Tok>,
    pos: usize,
    opts: &'o ParseOptions<'a>,
    /// Field applied to leaves inside a `field:( … )` group.
    scope: Option<u32>,
    depth: usize,
}

impl Parser<'_, '_> {
    fn nested(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<Option<FtsQuery>>,
    ) -> Result<Option<FtsQuery>> {
        const MAX_DEPTH: usize = 64;
        if self.depth >= MAX_DEPTH {
            return Err(FtsError::Syntax("query nesting limit exceeded".into()));
        }
        self.depth += 1;
        let result = f(self);
        self.depth -= 1;
        result
    }
    fn peek(&self) -> Option<&Tok> {
        self.tokens.get(self.pos)
    }

    fn starts_operand(t: Option<&Tok>) -> bool {
        matches!(
            t,
            Some(
                Tok::LParen
                    | Tok::Not
                    | Tok::Plus
                    | Tok::Minus
                    | Tok::Field(_)
                    | Tok::Word(_)
                    | Tok::Prefix(_)
                    | Tok::Fuzzy(..)
                    | Tok::Phrase(_)
            )
        )
    }

    fn parse_or(&mut self) -> Result<Option<FtsQuery>> {
        let mut parts = vec![self.parse_and()?];
        while self.peek() == Some(&Tok::Or) {
            self.pos += 1;
            parts.push(self.parse_and()?);
        }
        let parts: Vec<FtsQuery> = parts.into_iter().flatten().collect();
        Ok(match parts.len() {
            0 => None,
            1 => parts.into_iter().next(),
            _ => Some(FtsQuery::Or(parts)),
        })
    }

    fn parse_and(&mut self) -> Result<Option<FtsQuery>> {
        let mut parts = vec![self.parse_unary()?];
        loop {
            if self.peek() == Some(&Tok::And) {
                self.pos += 1;
                parts.push(self.parse_unary()?);
            } else if Self::starts_operand(self.peek()) {
                parts.push(self.parse_unary()?);
            } else {
                break;
            }
        }
        let parts: Vec<FtsQuery> = parts.into_iter().flatten().collect();
        Ok(match parts.len() {
            0 => None,
            1 => parts.into_iter().next(),
            _ => Some(FtsQuery::And(parts)),
        })
    }

    fn parse_unary(&mut self) -> Result<Option<FtsQuery>> {
        match self.peek() {
            Some(Tok::Not) | Some(Tok::Minus) => {
                self.pos += 1;
                Ok(self
                    .nested(|p| p.parse_unary())?
                    .map(|q| FtsQuery::Not(Box::new(q))))
            }
            Some(Tok::Plus) => {
                self.pos += 1;
                self.nested(|p| p.parse_unary())
            }
            _ => self.parse_primary(None),
        }
    }

    fn parse_primary(&mut self, field: Option<u32>) -> Result<Option<FtsQuery>> {
        let Some(tok) = self.tokens.get(self.pos).cloned() else {
            return Err(FtsError::Syntax("unexpected end of query".into()));
        };
        self.pos += 1;
        let q = match tok {
            Tok::Field(f) => {
                if field.is_some() {
                    return Err(FtsError::Syntax("nested field prefixes".into()));
                }
                return self.parse_primary(Some(f));
            }
            Tok::LParen => {
                let inner = if self.peek() == Some(&Tok::RParen) {
                    None
                } else {
                    // `title:( … )` scopes every leaf inside the group.
                    let saved = self.scope;
                    if field.is_some() {
                        self.scope = field;
                    }
                    let r = self.nested(|p| p.parse_or());
                    self.scope = saved;
                    r?
                };
                if self.peek() != Some(&Tok::RParen) {
                    return Err(FtsError::Syntax("missing \")\"".into()));
                }
                self.pos += 1;
                inner
            }
            Tok::Word(w) => self.analyze_words(&w, field),
            Tok::Phrase(p) => self.analyze_words(&p, field),
            Tok::Prefix(p) => Some(FtsQuery::Leaf {
                field: field.or(self.scope),
                leaf: Leaf::Prefix(p.to_lowercase()),
            }),
            Tok::Fuzzy(w, d) => Some(FtsQuery::Leaf {
                field: field.or(self.scope),
                leaf: Leaf::Fuzzy(w.to_lowercase(), d),
            }),
            other => {
                return Err(FtsError::Syntax(format!("unexpected {}", other.describe())));
            }
        };
        if let Some(Tok::Boost(b)) = self.peek().cloned() {
            self.pos += 1;
            return Ok(q.map(|q| FtsQuery::Boost(Box::new(q), b)));
        }
        Ok(q)
    }

    fn analyze_words(&self, text: &str, field: Option<u32>) -> Option<FtsQuery> {
        let field = field.or(self.scope);
        analyze_leaf(self.opts.config, text).map(|leaf| FtsQuery::Leaf { field, leaf })
    }
}

/// Analyze free text into a leaf: nothing → `None`, one distinct lexeme at
/// one offset → [`Leaf::Term`], otherwise a [`Leaf::Phrase`] over the
/// analyzer positions.
pub fn analyze_leaf(config: TsConfig, text: &str) -> Option<Leaf> {
    let toks = analyzer::analyze(config, text);
    let first = toks.first()?.pos;
    let mut pairs: Vec<(usize, String)> = toks
        .into_iter()
        .map(|t| ((t.pos - first) as usize, t.lexeme))
        .collect();
    pairs.sort();
    pairs.dedup();
    if pairs.len() == 1 {
        return Some(Leaf::Term(pairs.pop().expect("one element").1));
    }
    Some(Leaf::Phrase(pairs))
}

/// Lower a (normalized) `tsquery` tree into the query AST. Lexemes are used
/// verbatim — they were normalized by `to_tsquery`/`plainto_tsquery`.
#[cfg(feature = "sql")]
pub fn from_tsquery(node: &crate::relational::fts::TsQueryNode) -> FtsQuery {
    use crate::relational::fts::TsQueryNode as N;
    match node {
        N::Lexeme(w) => FtsQuery::Leaf {
            field: None,
            leaf: Leaf::Term(w.clone()),
        },
        N::Not(c) => FtsQuery::Not(Box::new(from_tsquery(c))),
        N::And(a, b) => FtsQuery::And(vec![from_tsquery(a), from_tsquery(b)]),
        N::Or(a, b) => FtsQuery::Or(vec![from_tsquery(a), from_tsquery(b)]),
    }
}

// ---------------------------------------------------------------------------
// Canonical plan.
// ---------------------------------------------------------------------------

/// The canonical boolean plan. Both the tantivy compilation and the exact
/// per-document evaluator consume this one tree, so matching *and* scoring
/// agree node for node:
///
/// | node | tantivy | per-doc score |
/// |---|---|---|
/// | `Term` | `TermQuery(WithFreqs)` | BM25(tf) |
/// | `Phrase` (≥ 2 terms) | `PhraseQuery::new_with_offset` | BM25(phrase count) |
/// | `Prefix` | `InvertedIndexRangeQuery` | 1.0 |
/// | `Fuzzy` | `FuzzyTermQuery(d, transposition = 1)` | 1.0 |
/// | `All` | `AllQuery` | 1.0 |
/// | `Bool` | `BooleanQuery` | Σ matching must + should |
/// | `Boost` | `BoostQuery` | child × boost |
#[derive(Debug, Clone, PartialEq)]
pub enum Plan {
    Term {
        field: u32,
        word: String,
    },
    Phrase {
        field: u32,
        terms: Vec<(usize, String)>,
    },
    Prefix {
        field: u32,
        prefix: String,
    },
    Fuzzy {
        field: u32,
        word: String,
        distance: u8,
    },
    All,
    Bool {
        must: Vec<Plan>,
        should: Vec<Plan>,
        must_not: Vec<Plan>,
    },
    Boost(Box<Plan>, f32),
}

impl Plan {
    /// Lower a query AST. `default_fields` lists `(field ordinal, boost)`
    /// for leaves without a `field:` prefix; a multi-field leaf becomes a
    /// `Should` over the fields. `None` (empty query) matches nothing.
    pub fn lower(q: Option<&FtsQuery>, default_fields: &[(u32, f32)]) -> Option<Plan> {
        let q = q?;
        Some(lower(q, default_fields))
    }

    /// Lower for a single-field index (the SQL case).
    pub fn lower_single(q: Option<&FtsQuery>) -> Option<Plan> {
        Self::lower(q, &[(0, 1.0)])
    }

    /// Highest field ordinal referenced (for validation against a schema).
    pub fn max_field(&self) -> Option<u32> {
        match self {
            Plan::Term { field, .. }
            | Plan::Phrase { field, .. }
            | Plan::Prefix { field, .. }
            | Plan::Fuzzy { field, .. } => Some(*field),
            Plan::All => None,
            Plan::Bool {
                must,
                should,
                must_not,
            } => must
                .iter()
                .chain(should)
                .chain(must_not)
                .filter_map(Plan::max_field)
                .max(),
            Plan::Boost(c, _) => c.max_field(),
        }
    }
}

fn negate(inner: Plan) -> Plan {
    Plan::Bool {
        must: vec![Plan::All],
        should: vec![],
        must_not: vec![inner],
    }
}

fn leaf_plan(field: u32, leaf: &Leaf) -> Plan {
    match leaf {
        Leaf::Term(w) => Plan::Term {
            field,
            word: w.clone(),
        },
        Leaf::Phrase(terms) if terms.len() == 1 => Plan::Term {
            field,
            word: terms[0].1.clone(),
        },
        Leaf::Phrase(terms) => Plan::Phrase {
            field,
            terms: terms.clone(),
        },
        Leaf::Prefix(p) => Plan::Prefix {
            field,
            prefix: p.clone(),
        },
        Leaf::Fuzzy(w, d) => Plan::Fuzzy {
            field,
            word: w.clone(),
            distance: *d,
        },
    }
}

fn boosted(p: Plan, boost: f32) -> Plan {
    if boost == 1.0 {
        p
    } else {
        Plan::Boost(Box::new(p), boost)
    }
}

fn lower(q: &FtsQuery, default_fields: &[(u32, f32)]) -> Plan {
    match q {
        FtsQuery::Leaf {
            field: Some(f),
            leaf,
        } => leaf_plan(*f, leaf),
        FtsQuery::Leaf { field: None, leaf } => {
            if let [(f, b)] = default_fields {
                boosted(leaf_plan(*f, leaf), *b)
            } else {
                Plan::Bool {
                    must: vec![],
                    should: default_fields
                        .iter()
                        .map(|(f, b)| boosted(leaf_plan(*f, leaf), *b))
                        .collect(),
                    must_not: vec![],
                }
            }
        }
        FtsQuery::And(children) => {
            let mut must = Vec::new();
            let mut must_not = Vec::new();
            for c in children {
                match c {
                    FtsQuery::Not(inner) => must_not.push(lower(inner, default_fields)),
                    other => must.push(lower(other, default_fields)),
                }
            }
            if must.is_empty() {
                must.push(Plan::All);
            }
            Plan::Bool {
                must,
                should: vec![],
                must_not,
            }
        }
        FtsQuery::Or(children) => Plan::Bool {
            must: vec![],
            should: children.iter().map(|c| lower(c, default_fields)).collect(),
            must_not: vec![],
        },
        FtsQuery::Not(inner) => negate(lower(inner, default_fields)),
        FtsQuery::Boost(inner, b) => Plan::Boost(Box::new(lower(inner, default_fields)), *b),
    }
}

#[cfg(test)]
mod depth_tests {
    use super::*;

    #[test]
    fn nesting_limit_covers_unary_groups_and_mixed_input() {
        let opts = ParseOptions::new(TsConfig::Simple);
        for input in [
            format!("{}word", "NOT ".repeat(1000)),
            format!("{}word", "+".repeat(1000)),
            format!("{}word{}", "(".repeat(1000), ")".repeat(1000)),
            format!(
                "{}{}word{}",
                "NOT ".repeat(40),
                "(".repeat(40),
                ")".repeat(40)
            ),
        ] {
            assert_eq!(parse_query(&input, &opts).unwrap_err().sqlstate(), "42601");
        }
    }
}
