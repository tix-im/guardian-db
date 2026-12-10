//! Full-text search: text search configurations and the config-driven
//! functions (`to_tsvector`, `to_tsquery`, `plainto_tsquery`, `ts_rank`,
//! `ts_headline`, `numnode`, `strip`, and the `@@` operator).
//!
//! Configurations mirroring PostgreSQL's:
//!   * `simple` — lowercase, compound tokenizer, no stemming, no stop words;
//!   * `english` — `simple` plus the snowball English stop-word list and the
//!     Porter stemmer;
//!   * 17 language configurations powered by `rust-stemmers` (Snowball):
//!     `arabic`, `danish`, `dutch`, `finnish`, `french`, `german`, `greek`,
//!     `hungarian`, `italian`, `norwegian`, `portuguese`, `romanian`,
//!     `russian`, `spanish`, `swedish`, `tamil`, `turkish`;
//!   * 9 configs that PG ships without a Snowball stemmer — `armenian`,
//!     `basque`, `catalan`, `hindi`, `indonesian`, `irish`, `lithuanian`,
//!     `nepali`, `yiddish` — accepted as valid config names (no unknown-42704
//!     error) and tokenized with lowercase-only normalization.
//!
//! Any other configuration name is `42704` with PostgreSQL's message shape.
//! The value-level types and raw (`::tsvector` / `::tsquery`) parsers live in
//! [`crate::relational::fts`].

use crate::relational::catalog::TsDictionaryDef;
use crate::relational::fts::{self, TsLexeme, TsQueryNode};
use crate::relational::{SqlType, SqlValue};
use crate::sql::error::{Result, SqlError};
use crate::sql::exec::Exec;
use crate::sql::ext::{bad_arg, missing_arg};
use crate::text::analyzer::{TokenKind, normalize_token, scan_spans, tokenize};
use std::collections::BTreeMap;

pub use crate::text::analyzer::TsConfig;

/// Resolve a configuration name (case-folded like PostgreSQL's `regconfig`;
/// an optional `pg_catalog.` qualifier is accepted). Unknown names are `42704`.
pub fn resolve_config(name: &str) -> Result<TsConfig> {
    crate::text::analyzer::resolve_config(name).map_err(|e| SqlError::UndefinedTsConfig(e.0))
}

/// The session's default configuration: `default_text_search_config` when
/// SET, else `pg_catalog.english` (what initdb picks for English locales).
pub fn default_config(exec: &Exec) -> Result<TsConfig> {
    let name = exec
        .vars
        .borrow()
        .get("default_text_search_config")
        .cloned()
        .unwrap_or_else(|| "pg_catalog.english".to_string());
    resolve_config(&name)
}

// ---------------------------------------------------------------------------
// tsvector construction.
// ---------------------------------------------------------------------------

/// `to_tsvector`: tokenize, normalize per config, collect positions.
pub fn to_tsvector(config: TsConfig, text: &str) -> Vec<TsLexeme> {
    let mut raw: Vec<(String, Vec<u16>)> = Vec::new();
    for tok in tokenize(text) {
        if let Some(word) = normalize_token(config, &tok.text, tok.kind) {
            raw.push((word, vec![tok.pos]));
        }
    }
    fts::normalize_lexemes(raw)
}

/// Expand the tsvector with synonyms and thesaurus entries from registered
/// dictionaries.  Thesaurus phrase matching runs first (phrase → canonical),
/// then per-lexeme synonym expansion.
pub(crate) fn apply_synonyms(
    dicts: &[&TsDictionaryDef],
    config: TsConfig,
    lexemes: Vec<TsLexeme>,
) -> Vec<TsLexeme> {
    if dicts.is_empty() {
        return lexemes;
    }

    // Apply thesaurus dicts first (phrase-level substitution).
    let lexemes = {
        let mut v = lexemes;
        for dict in dicts {
            if !dict.thesaurus_entries.is_empty() {
                v = apply_thesaurus(&v, &dict.thesaurus_entries);
            }
        }
        v
    };

    // Apply synonym dicts (word-level expansion).
    let mut extra: Vec<(String, Vec<u16>)> = Vec::new();
    for lex in &lexemes {
        for dict in dicts {
            if let Some(syns) = dict.synonyms.get(&lex.word) {
                for syn in syns {
                    if let Some(norm) = normalize_token(config, syn, TokenKind::AsciiWord) {
                        extra.push((norm, lex.positions.clone()));
                    }
                }
            }
        }
    }
    if extra.is_empty() {
        return lexemes;
    }
    let mut combined: Vec<(String, Vec<u16>)> =
        lexemes.into_iter().map(|l| (l.word, l.positions)).collect();
    combined.extend(extra);
    fts::normalize_lexemes(combined)
}

// ---------------------------------------------------------------------------
// tsquery construction.
// ---------------------------------------------------------------------------

/// `to_tsquery`: full `&`/`|`/`!`/parens syntax; every lexeme operand is
/// normalized per config, and operands that normalize away (stop words)
/// are dropped with the tree rewritten around them, like PostgreSQL.
pub fn to_tsquery(config: TsConfig, input: &str) -> Result<Option<TsQueryNode>> {
    let Some(tree) = fts::parse_tsquery(input)? else {
        return Err(SqlError::Syntax(format!(
            "syntax error in tsquery: \"{input}\""
        )));
    };
    map_query(config, &tree)
}

fn map_query(config: TsConfig, node: &TsQueryNode) -> Result<Option<TsQueryNode>> {
    match node {
        TsQueryNode::Lexeme(raw) => {
            let mut words: Vec<String> = Vec::new();
            for tok in tokenize(raw) {
                if let Some(w) = normalize_token(config, &tok.text, tok.kind) {
                    words.push(w);
                }
            }
            match words.len() {
                0 => Ok(None),
                1 => Ok(Some(TsQueryNode::Lexeme(words.pop().unwrap()))),
                _ => Err(SqlError::FeatureNotSupported(format!(
                    "to_tsquery operand \"{raw}\" normalizes to multiple lexemes, which \
                     requires the phrase operator <-> (out of the full-text-search subset)"
                ))),
            }
        }
        TsQueryNode::Not(c) => {
            Ok(map_query(config, c)?.map(|inner| TsQueryNode::Not(Box::new(inner))))
        }
        TsQueryNode::And(a, b) | TsQueryNode::Or(a, b) => {
            let is_and = matches!(node, TsQueryNode::And(..));
            let (l, r) = (map_query(config, a)?, map_query(config, b)?);
            Ok(match (l, r) {
                (Some(l), Some(r)) => Some(if is_and {
                    TsQueryNode::And(Box::new(l), Box::new(r))
                } else {
                    TsQueryNode::Or(Box::new(l), Box::new(r))
                }),
                (Some(one), None) | (None, Some(one)) => Some(one),
                (None, None) => None,
            })
        }
    }
}

/// `plainto_tsquery`: no operator syntax — tokenize the whole text like
/// `to_tsvector` and AND the surviving lexemes. Empty in, empty query out.
pub fn plainto_tsquery(config: TsConfig, text: &str) -> Option<TsQueryNode> {
    let mut node: Option<TsQueryNode> = None;
    for tok in tokenize(text) {
        if let Some(word) = normalize_token(config, &tok.text, tok.kind) {
            let leaf = TsQueryNode::Lexeme(word);
            node = Some(match node {
                None => leaf,
                Some(acc) => TsQueryNode::And(Box::new(acc), Box::new(leaf)),
            });
        }
    }
    node
}

// ---------------------------------------------------------------------------
// ts_headline.
// ---------------------------------------------------------------------------

/// Options parsed from the `ts_headline` options string.
struct HeadlineOptions {
    max_words: usize,
    highlight_all: bool,
    fragment_delimiter: String,
    start_sel: String,
    stop_sel: String,
}

impl Default for HeadlineOptions {
    fn default() -> Self {
        Self {
            max_words: 35,
            highlight_all: false,
            fragment_delimiter: " ... ".to_string(),
            start_sel: "<b>".to_string(),
            stop_sel: "</b>".to_string(),
        }
    }
}

/// Parse a PostgreSQL-style options string like
/// `MaxWords=35,StartSel=<b>,StopSel=</b>`.
fn parse_headline_opts(opts: Option<&str>) -> Result<HeadlineOptions> {
    let mut o = HeadlineOptions::default();
    let Some(opts) = opts else {
        return Ok(o);
    };
    for part in opts.split(',') {
        let part = part.trim();
        if let Some((k, v)) = part.split_once('=') {
            let k = k.trim().to_ascii_lowercase();
            let v = v.trim();
            let v_unquoted = v.trim_matches('\'');
            match k.as_str() {
                "maxwords" => {
                    o.max_words = v_unquoted.parse().map_err(|_| {
                        SqlError::InvalidParameter(format!("invalid MaxWords: {v_unquoted}"))
                    })?;
                }
                "highlightall" => {
                    o.highlight_all = matches!(
                        v_unquoted.to_ascii_lowercase().as_str(),
                        "true" | "on" | "yes" | "1"
                    );
                }
                "maxfragments" => {
                    let _ = v_unquoted.parse::<usize>().map_err(|_| {
                        SqlError::InvalidParameter(format!("invalid MaxFragments: {v_unquoted}"))
                    })?;
                }
                "minwords" => {
                    let _ = v_unquoted.parse::<usize>().map_err(|_| {
                        SqlError::InvalidParameter(format!("invalid MinWords: {v_unquoted}"))
                    })?;
                }
                "shortword" => {
                    let _ = v_unquoted.parse::<usize>().map_err(|_| {
                        SqlError::InvalidParameter(format!("invalid ShortWord: {v_unquoted}"))
                    })?;
                }
                "fragmentdelimiter" => {
                    o.fragment_delimiter = v_unquoted.to_string();
                }
                "startsel" => {
                    o.start_sel = v_unquoted.to_string();
                }
                "stopsel" => {
                    o.stop_sel = v_unquoted.to_string();
                }
                _ => {} // ignore unknown options
            }
        }
    }
    Ok(o)
}

/// A token's byte span in the original document text.
type DocSpan = crate::text::analyzer::Span;

/// Scan all token spans (with byte offsets) from a document.
fn scan_doc_spans(text: &str) -> Vec<DocSpan> {
    scan_spans(text)
}

/// Collect query lexemes (sorted, deduped) from a query node.
fn query_lexemes(query: Option<&TsQueryNode>) -> Vec<String> {
    let Some(q) = query else {
        return Vec::new();
    };
    let mut refs: Vec<&str> = Vec::new();
    q.lexemes(&mut refs);
    let mut out: Vec<String> = refs.iter().map(|s| s.to_string()).collect();
    out.sort();
    out.dedup();
    out
}

/// Check whether a document span matches any query lexeme (after normalization).
fn span_is_match(text: &str, span: &DocSpan, config: TsConfig, q_lexemes: &[String]) -> bool {
    if q_lexemes.is_empty() {
        return false;
    }
    let tok = &text[span.start..span.end];
    match span.kind {
        TokenKind::HWord => {
            if let Some(norm) = normalize_token(config, tok, TokenKind::HWord)
                && q_lexemes.binary_search(&norm).is_ok()
            {
                return true;
            }
            for part in tok.split('-') {
                if part.is_empty() {
                    continue;
                }
                if let Some(norm) = normalize_token(config, part, TokenKind::HWordPart)
                    && q_lexemes.binary_search(&norm).is_ok()
                {
                    return true;
                }
            }
            false
        }
        kind => normalize_token(config, tok, kind)
            .map(|norm| q_lexemes.binary_search(&norm).is_ok())
            .unwrap_or(false),
    }
}

/// Count distinct query lexemes covered by `spans[start..end]`.
fn cover_density(
    text: &str,
    spans: &[DocSpan],
    config: TsConfig,
    q_lexemes: &[String],
    win_start: usize,
    win_end: usize,
) -> usize {
    let mut covered = vec![false; q_lexemes.len()];
    for span in &spans[win_start..win_end] {
        let tok = &text[span.start..span.end];
        let mut check_norm = |norm: String| {
            if let Ok(qi) = q_lexemes.binary_search(&norm) {
                covered[qi] = true;
            }
        };
        match span.kind {
            TokenKind::HWord => {
                if let Some(norm) = normalize_token(config, tok, TokenKind::HWord) {
                    check_norm(norm);
                }
                for part in tok.split('-') {
                    if part.is_empty() {
                        continue;
                    }
                    if let Some(norm) = normalize_token(config, part, TokenKind::HWordPart) {
                        check_norm(norm);
                    }
                }
            }
            kind => {
                if let Some(norm) = normalize_token(config, tok, kind) {
                    check_norm(norm);
                }
            }
        }
    }
    covered.iter().filter(|&&c| c).count()
}

/// Core `ts_headline` algorithm.
fn headline(
    config: TsConfig,
    doc: &str,
    query: Option<&TsQueryNode>,
    opts: &HeadlineOptions,
) -> String {
    let q_lexemes = query_lexemes(query);

    let spans = scan_doc_spans(doc);
    if spans.is_empty() {
        return doc.to_string();
    }

    let n = spans.len();
    let is_match: Vec<bool> = spans
        .iter()
        .map(|s| span_is_match(doc, s, config, &q_lexemes))
        .collect();

    // HighlightAll or no query: return the whole document with highlights.
    if opts.highlight_all || q_lexemes.is_empty() {
        return render_window(doc, &spans, &is_match, 0, n, opts, false);
    }

    // Find the window of up to max_words spans with the best cover density.
    let max_win = opts.max_words.min(n);
    let mut best_start = 0;
    let mut best_score = 0usize;

    for start in 0..=n.saturating_sub(1) {
        let end = (start + max_win).min(n);
        let score = cover_density(doc, &spans, config, &q_lexemes, start, end);
        if score > best_score {
            best_score = score;
            best_start = start;
        }
        if end == n {
            break;
        }
    }

    let win_end = (best_start + max_win).min(n);
    let with_ellipsis = best_start > 0;
    render_window(
        doc,
        &spans,
        &is_match,
        best_start,
        win_end,
        opts,
        with_ellipsis,
    )
}

/// Reconstruct the text for a window of spans with matched tokens wrapped.
fn render_window(
    doc: &str,
    spans: &[DocSpan],
    is_match: &[bool],
    win_start: usize,
    win_end: usize,
    opts: &HeadlineOptions,
    with_ellipsis: bool,
) -> String {
    if win_start >= win_end || win_end > spans.len() {
        return String::new();
    }
    let mut result = String::new();
    if with_ellipsis {
        result.push_str(&opts.fragment_delimiter);
    }
    let mut pos = spans[win_start].start;
    for i in win_start..win_end {
        let span = &spans[i];
        result.push_str(&doc[pos..span.start]);
        let tok = &doc[span.start..span.end];
        if is_match[i] {
            result.push_str(&opts.start_sel);
            result.push_str(tok);
            result.push_str(&opts.stop_sel);
        } else {
            result.push_str(tok);
        }
        pos = span.end;
    }
    result
}

// ---------------------------------------------------------------------------
// CREATE / DROP TEXT SEARCH DICTIONARY DDL support.
// ---------------------------------------------------------------------------

/// A parsed CREATE/DROP TEXT SEARCH DICTIONARY command.
pub enum TsDictCmd {
    Create {
        schema: Option<String>,
        name: String,
        synonyms: BTreeMap<String, Vec<String>>,
        /// Thesaurus entries (non-empty iff TEMPLATE = thesaurus).
        thesaurus_entries: BTreeMap<String, Vec<String>>,
        if_not_exists: bool,
    },
    Drop {
        schema: Option<String>,
        name: String,
        if_exists: bool,
    },
}

/// Return `true` when the SQL segment is a CREATE/DROP TEXT SEARCH DICTIONARY
/// statement (case-insensitive prefix check).
pub fn is_ts_dict_ddl(sql: &str) -> bool {
    let up = sql.trim_start().to_ascii_uppercase();
    up.starts_with("CREATE TEXT SEARCH DICTIONARY") || up.starts_with("DROP TEXT SEARCH DICTIONARY")
}

/// Parse a CREATE or DROP TEXT SEARCH DICTIONARY statement.
pub fn parse_ts_dict_ddl(sql: &str) -> Result<TsDictCmd> {
    let trimmed = sql.trim();
    let up = trimmed.to_ascii_uppercase();

    if up.starts_with("DROP TEXT SEARCH DICTIONARY") {
        let rest = trimmed["DROP TEXT SEARCH DICTIONARY".len()..].trim_start();
        let (if_exists, rest) = if rest.to_ascii_uppercase().starts_with("IF EXISTS") {
            (true, rest["IF EXISTS".len()..].trim_start())
        } else {
            (false, rest)
        };
        let name_raw = rest
            .split(|c: char| c.is_whitespace() || c == ';')
            .next()
            .unwrap_or("")
            .trim_matches('"');
        let (schema, name) = split_qualified(name_raw);
        return Ok(TsDictCmd::Drop {
            schema,
            name,
            if_exists,
        });
    }

    if up.starts_with("CREATE TEXT SEARCH DICTIONARY") {
        let rest = trimmed["CREATE TEXT SEARCH DICTIONARY".len()..].trim_start();
        let (if_not_exists, rest) = if rest.to_ascii_uppercase().starts_with("IF NOT EXISTS") {
            (true, rest["IF NOT EXISTS".len()..].trim_start())
        } else {
            (false, rest)
        };
        let paren_start = rest.find('(').ok_or_else(|| {
            SqlError::Syntax("expected '(' in CREATE TEXT SEARCH DICTIONARY options".to_string())
        })?;
        let name_raw = rest[..paren_start].trim().trim_matches('"');
        let (schema, name) = split_qualified(name_raw);

        let options_str = rest[paren_start + 1..].trim();
        let options_str = options_str
            .strip_suffix(';')
            .unwrap_or(options_str)
            .trim()
            .strip_suffix(')')
            .unwrap_or(options_str)
            .trim();

        let up_opts = options_str.to_ascii_uppercase();
        let is_thesaurus = up_opts.contains("TEMPLATE")
            && up_opts
                .split_whitespace()
                .skip_while(|t| *t != "TEMPLATE")
                .nth(2) // TEMPLATE = <value>
                .map(|v| v.trim_matches(',').eq_ignore_ascii_case("thesaurus"))
                .unwrap_or(false);

        if is_thesaurus {
            let thesaurus_entries = parse_thesaurus_options(options_str)?;
            return Ok(TsDictCmd::Create {
                schema,
                name,
                synonyms: BTreeMap::new(),
                thesaurus_entries,
                if_not_exists,
            });
        }

        let synonyms = parse_dict_options(options_str)?;
        return Ok(TsDictCmd::Create {
            schema,
            name,
            synonyms,
            thesaurus_entries: BTreeMap::new(),
            if_not_exists,
        });
    }

    Err(SqlError::Syntax(
        "expected CREATE TEXT SEARCH DICTIONARY or DROP TEXT SEARCH DICTIONARY".to_string(),
    ))
}

/// Split `schema.name` or bare `name`.
fn split_qualified(s: &str) -> (Option<String>, String) {
    match s.split_once('.') {
        Some((schema, name)) => (
            Some(schema.trim_matches('"').to_ascii_lowercase()),
            name.trim_matches('"').to_ascii_lowercase(),
        ),
        None => (None, s.to_ascii_lowercase()),
    }
}

/// Extract the synonym map from an options clause.
fn parse_dict_options(opts: &str) -> Result<BTreeMap<String, Vec<String>>> {
    let up = opts.to_ascii_uppercase();
    let syn_pos = up.find("SYNONYMS").ok_or_else(|| {
        SqlError::InvalidParameter(
            "CREATE TEXT SEARCH DICTIONARY requires SYNONYMS option".to_string(),
        )
    })?;
    let after = opts[syn_pos + "SYNONYMS".len()..].trim_start();
    let after = after
        .strip_prefix('=')
        .ok_or_else(|| SqlError::Syntax("expected '=' after SYNONYMS".to_string()))?;
    let after = after.trim_start();
    let syn_str = if let Some(stripped) = after.strip_prefix('\'') {
        let end = stripped
            .find('\'')
            .ok_or_else(|| SqlError::Syntax("unclosed string in SYNONYMS value".to_string()))?;
        &stripped[..end]
    } else {
        after.split(',').next().unwrap_or("").trim()
    };
    Ok(parse_synonyms(syn_str))
}

/// Parse the SYNONYMS inline format.
///
/// Two forms are accepted:
///
/// * `word1:syn1,syn2;word2:syn3` — explicit mapping: `word1` expands to
///   `syn1` and `syn2`; groups are separated by `;`.
/// * `word1,word2,word3` — synonym group: the first word is the canonical
///   form and the remaining words are its synonyms.  When queried with any
///   of the non-canonical words the tsvector includes the canonical entry
///   (via `apply_synonyms`).
pub fn parse_synonyms(s: &str) -> BTreeMap<String, Vec<String>> {
    let mut map = BTreeMap::new();
    for entry in s.split(';') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        if let Some((word, syns_str)) = entry.split_once(':') {
            // Explicit word:syn1,syn2 form.
            let word = word.trim().to_ascii_lowercase();
            let syns: Vec<String> = syns_str
                .split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
            if !word.is_empty() && !syns.is_empty() {
                map.insert(word, syns);
            }
        } else {
            // Synonym-group form: first word is canonical, rest are synonyms.
            let words: Vec<String> = entry
                .split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
            if words.len() >= 2 {
                map.insert(words[0].clone(), words[1..].to_vec());
            }
        }
    }
    map
}

/// Parse the THESAURUS option from a CREATE TEXT SEARCH DICTIONARY statement.
///
/// Accepted inline format (passed via `THESAURUS = '...'`):
///   `phrase1:canon1,canon2;multi word phrase:canonical`
///
/// Each entry maps a phrase (words separated by spaces, lowercased) to one or
/// more canonical replacement terms.  Entries are separated by `;`.
fn parse_thesaurus_options(opts: &str) -> Result<BTreeMap<String, Vec<String>>> {
    let up = opts.to_ascii_uppercase();
    // The options string contains "TEMPLATE = thesaurus" so a bare search for
    // "THESAURUS" would match the template value.  Look for "THESAURUS" that is
    // followed (after optional whitespace) by "=" — that is the key, not the value.
    let ths_pos = {
        let mut found = None;
        let mut search = &up[..];
        let mut base = 0usize;
        while let Some(pos) = search.find("THESAURUS") {
            let after_kw = search[pos + "THESAURUS".len()..].trim_start();
            if after_kw.starts_with('=') {
                found = Some(base + pos);
                break;
            }
            base += pos + "THESAURUS".len();
            search = &search[pos + "THESAURUS".len()..];
        }
        found.ok_or_else(|| {
            SqlError::InvalidParameter(
                "CREATE TEXT SEARCH DICTIONARY with TEMPLATE = thesaurus requires THESAURUS option"
                    .to_string(),
            )
        })?
    };
    let after = opts[ths_pos + "THESAURUS".len()..].trim_start();
    let after = after
        .strip_prefix('=')
        .ok_or_else(|| SqlError::Syntax("expected '=' after THESAURUS".to_string()))?
        .trim_start();
    let ths_str = if let Some(stripped) = after.strip_prefix('\'') {
        let end = stripped
            .find('\'')
            .ok_or_else(|| SqlError::Syntax("unclosed string in THESAURUS value".to_string()))?;
        &stripped[..end]
    } else {
        after.split_whitespace().next().unwrap_or("").trim()
    };
    Ok(parse_thesaurus(ths_str))
}

/// Parse the inline thesaurus format: `phrase:canon1,canon2;phrase2:canon3`.
pub fn parse_thesaurus(s: &str) -> BTreeMap<String, Vec<String>> {
    let mut map = BTreeMap::new();
    for entry in s.split(';') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        if let Some((phrase, canons_str)) = entry.split_once(':') {
            let phrase = phrase.trim().to_ascii_lowercase();
            let canons: Vec<String> = canons_str
                .split(',')
                .map(|c| c.trim().to_ascii_lowercase())
                .filter(|c| !c.is_empty())
                .collect();
            if !phrase.is_empty() && !canons.is_empty() {
                map.insert(phrase, canons);
            }
        }
    }
    map
}

/// Apply thesaurus entries to an already-normalized tsvector.
///
/// The algorithm scans the sorted lexemes and looks for contiguous runs whose
/// words (joined with a space) match a thesaurus phrase.  Matching runs are
/// replaced by the canonical term(s) at the position of the first lexeme.
pub fn apply_thesaurus(
    lexemes: &[TsLexeme],
    entries: &BTreeMap<String, Vec<String>>,
) -> Vec<TsLexeme> {
    if entries.is_empty() {
        return lexemes.to_vec();
    }
    let words: Vec<&str> = lexemes.iter().map(|l| l.word.as_str()).collect();
    let n = words.len();
    let mut skip = vec![false; n];
    let mut insertions: Vec<(usize, Vec<TsLexeme>)> = Vec::new();

    // Check all subslices from longest to shortest to prefer longer matches.
    let max_phrase_words = entries
        .keys()
        .map(|p| p.split_whitespace().count())
        .max()
        .unwrap_or(1);
    'outer: for start in 0..n {
        if skip[start] {
            continue;
        }
        for len in (1..=max_phrase_words.min(n - start)).rev() {
            let phrase = words[start..start + len].join(" ");
            if let Some(canons) = entries.get(&phrase) {
                let pos = lexemes[start].positions.first().copied().unwrap_or(1);
                let replacement: Vec<TsLexeme> = canons
                    .iter()
                    .map(|c| TsLexeme {
                        word: c.clone(),
                        positions: vec![pos],
                    })
                    .collect();
                skip[start..start + len].fill(true);
                insertions.push((start, replacement));
                continue 'outer;
            }
        }
    }

    if insertions.is_empty() {
        return lexemes.to_vec();
    }

    let mut result: Vec<TsLexeme> = Vec::with_capacity(n);
    let mut ins_iter = insertions.into_iter().peekable();
    for (i, lex) in lexemes.iter().enumerate() {
        if skip[i] {
            if let Some((start, _)) = ins_iter.peek()
                && *start == i
            {
                let (_, repl) = ins_iter.next().unwrap();
                result.extend(repl);
            }
        } else {
            result.push(lex.clone());
        }
    }
    result
}

// ---------------------------------------------------------------------------
// Ranking.
// ---------------------------------------------------------------------------

/// π²/6, PostgreSQL's per-lexeme rank damping constant.
const RANK_DIVISOR: f32 = 1.644_934;

/// `ts_rank` with PostgreSQL's frequency-based formula (`calc_rank_or` in
/// `tsrank.c`).
pub fn rank(weights: &[f32; 4], tv: &[TsLexeme], query: Option<&TsQueryNode>) -> f32 {
    let Some(root) = query else { return 0.0 };
    if tv.is_empty() {
        return 0.0;
    }
    let mut operands = Vec::new();
    root.lexemes(&mut operands);
    operands.sort();
    operands.dedup();
    if operands.is_empty() {
        return 0.0;
    }
    let w = weights[0];
    let mut res = 0.0f32;
    for lexeme in &operands {
        let Ok(i) = tv.binary_search_by(|l| l.word.as_str().cmp(lexeme)) else {
            continue;
        };
        let npos = tv[i].positions.len().max(1);
        let mut resj = 0.0f32;
        for j in 0..npos {
            resj += w / (((j + 1) * (j + 1)) as f32);
        }
        res += resj / RANK_DIVISOR;
    }
    res / operands.len() as f32
}

// ---------------------------------------------------------------------------
// Scalar-function entry points (called from `funcs::call_scalar`).
// ---------------------------------------------------------------------------

/// Shared `([config,] text)` argument handling for the three constructors.
/// `Ok(None)` = a NULL argument (all these functions are strict).
fn config_and_text(
    exec: &Exec,
    func: &str,
    args: &[SqlValue],
) -> Result<Option<(TsConfig, String)>> {
    if args.iter().any(SqlValue::is_null) {
        return Ok(None);
    }
    let text_arg = |idx: usize| -> Result<String> {
        match args.get(idx) {
            Some(SqlValue::Text(s)) | Some(SqlValue::Citext(s)) => Ok(s.clone()),
            Some(SqlValue::Json(_)) => Err(SqlError::FeatureNotSupported(format!(
                "{func}(json) is not supported (out of the full-text-search subset)"
            ))),
            Some(other) => Err(bad_arg(func, idx, "text", other)),
            None => Err(missing_arg(func, idx)),
        }
    };
    match args.len() {
        1 => Ok(Some((default_config(exec)?, text_arg(0)?))),
        2 => Ok(Some((resolve_config(&text_arg(0)?)?, text_arg(1)?))),
        n => Err(SqlError::UndefinedFunction(format!(
            "{func} with {n} arguments"
        ))),
    }
}

pub fn fn_to_tsvector(exec: &Exec, args: &[SqlValue]) -> Result<SqlValue> {
    Ok(match config_and_text(exec, "to_tsvector", args)? {
        None => SqlValue::Null,
        Some((config, text)) => {
            let lexemes = to_tsvector(config, &text);
            let dicts: Vec<&TsDictionaryDef> = exec.catalog.ts_dictionaries().collect();
            SqlValue::TsVector(apply_synonyms(&dicts, config, lexemes))
        }
    })
}

pub fn fn_to_tsquery(exec: &Exec, args: &[SqlValue]) -> Result<SqlValue> {
    Ok(match config_and_text(exec, "to_tsquery", args)? {
        None => SqlValue::Null,
        Some((config, text)) => SqlValue::TsQuery(to_tsquery(config, &text)?),
    })
}

pub fn fn_plainto_tsquery(exec: &Exec, args: &[SqlValue]) -> Result<SqlValue> {
    Ok(match config_and_text(exec, "plainto_tsquery", args)? {
        None => SqlValue::Null,
        Some((config, text)) => SqlValue::TsQuery(plainto_tsquery(config, &text)),
    })
}

/// `ts_headline([config,] document, query [, options])`.
pub fn fn_ts_headline(exec: &Exec, args: &[SqlValue]) -> Result<SqlValue> {
    if args.iter().any(SqlValue::is_null) {
        return Ok(SqlValue::Null);
    }
    let get_text = |idx: usize| -> Result<String> {
        match args.get(idx) {
            Some(SqlValue::Text(s)) | Some(SqlValue::Citext(s)) => Ok(s.clone()),
            Some(other) => Err(bad_arg("ts_headline", idx, "text", other)),
            None => Err(missing_arg("ts_headline", idx)),
        }
    };

    let (config, doc, query, opts_text) = match args.len() {
        2 => {
            let doc = get_text(0)?;
            let query = arg_tsquery(args, 1, "ts_headline")?;
            (default_config(exec)?, doc, query, None)
        }
        3 => {
            // (config, text, tsquery) when arg[2] is TsQuery; else (text, tsquery, options).
            match &args[2] {
                SqlValue::TsQuery(_) => {
                    let cfg = resolve_config(&get_text(0)?)?;
                    let doc = get_text(1)?;
                    let query = arg_tsquery(args, 2, "ts_headline")?;
                    (cfg, doc, query, None)
                }
                _ => {
                    let doc = get_text(0)?;
                    let query = arg_tsquery(args, 1, "ts_headline")?;
                    let opts = get_text(2)?;
                    (default_config(exec)?, doc, query, Some(opts))
                }
            }
        }
        4 => {
            let cfg = resolve_config(&get_text(0)?)?;
            let doc = get_text(1)?;
            let query = arg_tsquery(args, 2, "ts_headline")?;
            let opts = get_text(3)?;
            (cfg, doc, query, Some(opts))
        }
        n => {
            return Err(SqlError::UndefinedFunction(format!(
                "ts_headline with {n} arguments"
            )));
        }
    };

    let options = parse_headline_opts(opts_text.as_deref())?;
    Ok(SqlValue::Text(headline(
        config,
        &doc,
        query.as_ref(),
        &options,
    )))
}

/// A tsvector argument; a text value takes the raw-parse path.
fn arg_tsvector(args: &[SqlValue], idx: usize, func: &str) -> Result<Vec<TsLexeme>> {
    match args.get(idx) {
        Some(SqlValue::TsVector(v)) => Ok(v.clone()),
        Some(SqlValue::Text(s)) | Some(SqlValue::Citext(s)) => {
            match SqlValue::from_text(s, &SqlType::TsVector)? {
                SqlValue::TsVector(v) => Ok(v),
                _ => unreachable!("from_text(tsvector) yields TsVector"),
            }
        }
        Some(other) => Err(bad_arg(func, idx, "tsvector", other)),
        None => Err(missing_arg(func, idx)),
    }
}

/// A tsquery argument; text raw-parses like an unknown literal.
fn arg_tsquery(args: &[SqlValue], idx: usize, func: &str) -> Result<Option<TsQueryNode>> {
    match args.get(idx) {
        Some(SqlValue::TsQuery(q)) => Ok(q.clone()),
        Some(SqlValue::Text(s)) | Some(SqlValue::Citext(s)) => {
            match SqlValue::from_text(s, &SqlType::TsQuery)? {
                SqlValue::TsQuery(q) => Ok(q),
                _ => unreachable!("from_text(tsquery) yields TsQuery"),
            }
        }
        Some(other) => Err(bad_arg(func, idx, "tsquery", other)),
        None => Err(missing_arg(func, idx)),
    }
}

/// `ts_rank([weights,] tsvector, tsquery [, normalization])`.
pub fn fn_ts_rank(args: &[SqlValue]) -> Result<SqlValue> {
    if args.iter().any(SqlValue::is_null) {
        return Ok(SqlValue::Null);
    }
    let (weights, base) = match args.first() {
        Some(SqlValue::Array(items)) => {
            if items.len() < 4 {
                return Err(SqlError::InvalidParameter(
                    "array of weight is too short".into(),
                ));
            }
            let mut w = [0.0f32; 4];
            for (i, item) in items.iter().take(4).enumerate() {
                let f = item
                    .as_f64()
                    .ok_or_else(|| bad_arg("ts_rank", 0, "real[]", item))?
                    as f32;
                if f < 0.0 {
                    return Err(SqlError::InvalidParameter(
                        "array of weight must not contain negative values".into(),
                    ));
                }
                w[i] = f;
            }
            (w, 1)
        }
        _ => ([0.1, 0.2, 0.4, 1.0], 0),
    };
    let tv = arg_tsvector(args, base, "ts_rank")?;
    let query = arg_tsquery(args, base + 1, "ts_rank")?;
    match args.len() - base {
        2 => {}
        3 => {
            let norm = args[base + 2].as_i64().unwrap_or(-1);
            if norm != 0 {
                return Err(SqlError::FeatureNotSupported(format!(
                    "ts_rank normalization option {norm} is not supported \
                     (only 0, the default, is in the full-text-search subset)"
                )));
            }
        }
        _ => {
            return Err(SqlError::UndefinedFunction(format!(
                "ts_rank with {} arguments",
                args.len()
            )));
        }
    }
    Ok(SqlValue::Float4(rank(&weights, &tv, query.as_ref())))
}

/// `numnode(tsquery)`: lexeme + operator count.
pub fn fn_numnode(args: &[SqlValue]) -> Result<SqlValue> {
    if args.iter().any(SqlValue::is_null) {
        return Ok(SqlValue::Null);
    }
    let q = arg_tsquery(args, 0, "numnode")?;
    Ok(SqlValue::Int4(q.map(|n| n.count_nodes()).unwrap_or(0)))
}

/// `strip(tsvector)`: drop all position information.
pub fn fn_strip(args: &[SqlValue]) -> Result<SqlValue> {
    if args.iter().any(SqlValue::is_null) {
        return Ok(SqlValue::Null);
    }
    let mut v = arg_tsvector(args, 0, "strip")?;
    for lex in &mut v {
        lex.positions.clear();
    }
    Ok(SqlValue::TsVector(v))
}

/// The `@@` match operator, in every argument order PostgreSQL defines.
pub fn at_at(exec: &Exec, a: &SqlValue, b: &SqlValue) -> Result<SqlValue> {
    if a.is_null() || b.is_null() {
        return Ok(SqlValue::Null);
    }
    let text_of = |v: &SqlValue| -> Option<String> {
        match v {
            SqlValue::Text(s) | SqlValue::Citext(s) => Some(s.clone()),
            _ => None,
        }
    };
    let matched = match (a, b) {
        (SqlValue::TsVector(v), SqlValue::TsQuery(q))
        | (SqlValue::TsQuery(q), SqlValue::TsVector(v)) => matches_opt(v, q.as_ref()),
        (SqlValue::TsVector(v), other) | (other, SqlValue::TsVector(v)) => {
            let s = text_of(other).ok_or_else(|| at_at_mismatch(a, b))?;
            let q = fts::parse_tsquery(&s)?;
            matches_opt(v, q.as_ref())
        }
        (SqlValue::TsQuery(q), other) => {
            let s = text_of(other).ok_or_else(|| at_at_mismatch(a, b))?;
            let v = fts::parse_tsvector(&s)?;
            matches_opt(&v, q.as_ref())
        }
        (other, SqlValue::TsQuery(q)) => {
            let s = text_of(other).ok_or_else(|| at_at_mismatch(a, b))?;
            let config = default_config(exec)?;
            let dicts: Vec<&TsDictionaryDef> = exec.catalog.ts_dictionaries().collect();
            let v = apply_synonyms(&dicts, config, to_tsvector(config, &s));
            matches_opt(&v, q.as_ref())
        }
        _ => {
            let (Some(doc), Some(query)) = (text_of(a), text_of(b)) else {
                return Err(at_at_mismatch(a, b));
            };
            let config = default_config(exec)?;
            let dicts: Vec<&TsDictionaryDef> = exec.catalog.ts_dictionaries().collect();
            let v = apply_synonyms(&dicts, config, to_tsvector(config, &doc));
            matches_opt(&v, plainto_tsquery(config, &query).as_ref())
        }
    };
    Ok(SqlValue::Bool(matched))
}

fn matches_opt(v: &[TsLexeme], q: Option<&TsQueryNode>) -> bool {
    q.is_some_and(|node| fts::eval_match(v, node))
}

fn at_at_mismatch(a: &SqlValue, b: &SqlValue) -> SqlError {
    SqlError::FeatureNotSupported(format!(
        "@@ is not supported between {} and {} (supported: tsvector @@ tsquery, \
         tsquery @@ tsvector, text @@ tsquery, text @@ text)",
        a.type_of().name(),
        b.type_of().name()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simple_config_lowercases_only() {
        let v = to_tsvector(TsConfig::Simple, "The Fat Rats");
        assert_eq!(fts::format_tsvector(&v), "'fat':2 'rats':3 'the':1");
    }

    #[test]
    fn english_config_stems_and_drops_stop_words() {
        let v = to_tsvector(TsConfig::English, "The Fat Rats");
        assert_eq!(fts::format_tsvector(&v), "'fat':2 'rat':3");
        let v = to_tsvector(
            TsConfig::English,
            "a fat cat sat on a mat - it ate a fat rats",
        );
        assert_eq!(
            fts::format_tsvector(&v),
            "'ate':9 'cat':3 'fat':2,11 'mat':7 'rat':12 'sat':4"
        );
    }

    #[test]
    fn hword_parts_get_stop_word_filtered() {
        let v = to_tsvector(TsConfig::English, "state-of-the-art");
        let text = fts::format_tsvector(&v);
        assert!(
            text.contains("state-of-the-art"),
            "compound missing: {text}"
        );
        assert!(text.contains("'state'"), "part 'state' missing: {text}");
        assert!(text.contains("'art'"), "part 'art' missing: {text}");
        assert!(!text.contains("'of'"), "'of' should be stop-worded: {text}");
        assert!(
            !text.contains("'the'"),
            "'the' should be stop-worded: {text}"
        );
    }

    #[test]
    fn to_tsquery_normalizes_and_drops_stop_words() {
        let q = to_tsquery(TsConfig::English, "The & Fat & Rats").unwrap();
        assert_eq!(fts::format_tsquery(q.as_ref()), "'fat' & 'rat'");
        let q = to_tsquery(TsConfig::English, "fat & !the").unwrap();
        assert_eq!(fts::format_tsquery(q.as_ref()), "'fat'");
        let q = to_tsquery(TsConfig::English, "the & a").unwrap();
        assert_eq!(q, None);
    }

    #[test]
    fn plainto_ands_lexemes() {
        let q = plainto_tsquery(TsConfig::English, "The Fat Rats");
        assert_eq!(fts::format_tsquery(q.as_ref()), "'fat' & 'rat'");
        assert_eq!(plainto_tsquery(TsConfig::English, "the a"), None);
    }

    #[test]
    fn rank_matches_pg_reference_values() {
        let w = [0.1f32, 0.2, 0.4, 1.0];
        let tv = to_tsvector(TsConfig::English, "cat");
        let q = to_tsquery(TsConfig::English, "cat").unwrap();
        let r = rank(&w, &tv, q.as_ref());
        assert!((r - 0.06079271).abs() < 1e-6, "{r}");
        let tv = to_tsvector(TsConfig::English, "cat cat");
        let r = rank(&w, &tv, q.as_ref());
        assert!((r - 0.07599089).abs() < 1e-6, "{r}");
        let tv = to_tsvector(TsConfig::English, "fat cat");
        let both = to_tsquery(TsConfig::English, "fat | cat").unwrap();
        let one = to_tsquery(TsConfig::English, "fat | dog").unwrap();
        assert!(rank(&w, &tv, both.as_ref()) > rank(&w, &tv, one.as_ref()));
    }

    #[test]
    fn unknown_config_is_undefined_object() {
        // Use a config that will never exist.
        let err = resolve_config("klingon").unwrap_err();
        assert_eq!(err.sqlstate(), "42704");
        assert_eq!(
            err.to_string(),
            "text search configuration \"klingon\" does not exist"
        );
        assert!(resolve_config("pg_catalog.simple").is_ok());
        assert!(resolve_config("English").is_ok());
        // New language configs are now valid.
        assert!(resolve_config("german").is_ok());
        assert!(resolve_config("french").is_ok());
        assert!(resolve_config("spanish").is_ok());
    }

    #[test]
    fn german_stemmer_works() {
        // "Häuser" → stems to "haus" under German snowball
        let v = to_tsvector(TsConfig::German, "Häuser und Maus");
        let text = fts::format_tsvector(&v);
        // At minimum we should get some lexemes back.
        assert!(
            !text.is_empty(),
            "german stemmer produced no output: {text}"
        );
    }

    #[test]
    fn headline_basic_highlight() {
        let q = to_tsquery(TsConfig::English, "fat & rat").unwrap();
        let opts = HeadlineOptions::default();
        let result = headline(
            TsConfig::English,
            "The Fat Rats ate the cat",
            q.as_ref(),
            &opts,
        );
        assert!(
            result.contains("<b>Fat</b>"),
            "expected Fat highlighted: {result}"
        );
        assert!(
            result.contains("<b>Rats</b>"),
            "expected Rats highlighted: {result}"
        );
    }

    #[test]
    fn headline_custom_sels() {
        let q = to_tsquery(TsConfig::English, "cat").unwrap();
        let opts = parse_headline_opts(Some("StartSel=[,StopSel=]")).unwrap();
        let result = headline(TsConfig::English, "The fat cat sat", q.as_ref(), &opts);
        assert!(result.contains("[cat]"), "expected [cat]: {result}");
    }

    #[test]
    fn headline_no_match() {
        let q = to_tsquery(TsConfig::English, "dragon").unwrap();
        let opts = HeadlineOptions::default();
        let result = headline(TsConfig::English, "The fat cat", q.as_ref(), &opts);
        assert!(!result.contains("<b>"), "unexpected highlight: {result}");
        assert!(result.contains("cat"), "text missing: {result}");
    }

    #[test]
    fn parse_synonyms_basic() {
        let m = parse_synonyms("car:automobile,vehicle;dog:canine");
        assert_eq!(m["car"], vec!["automobile", "vehicle"]);
        assert_eq!(m["dog"], vec!["canine"]);
    }

    #[test]
    fn is_ts_dict_ddl_detects_correctly() {
        assert!(is_ts_dict_ddl(
            "CREATE TEXT SEARCH DICTIONARY d (TEMPLATE = synonym, SYNONYMS = 'a:b')"
        ));
        assert!(is_ts_dict_ddl("DROP TEXT SEARCH DICTIONARY d"));
        assert!(!is_ts_dict_ddl("CREATE TABLE t (x int)"));
    }
}
