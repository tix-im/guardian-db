//! The shared text analyzer: tokenizer (with byte offsets), per-config
//! token normalization (stop words + stemming), and the text search
//! configuration catalog.
//!
//! This is the single source of lexemes for GuardianDB full-text search:
//! the SQL functions (`to_tsvector`, `to_tsquery`, …) in `crate::sql::fts`,
//! the tantivy-backed index in `crate::fts`, and native document stores all
//! analyze text through this module, so a lexeme produced at index time is
//! byte-identical to the one produced at query time.
//!
//! Configurations mirror PostgreSQL's:
//!   * `simple` — lowercase, compound tokenizer, no stemming, no stop words;
//!   * `english` — `simple` plus the snowball English stop-word list and the
//!     Porter stemmer;
//!   * 17 language configurations powered by `rust-stemmers` (Snowball);
//!   * 9 configs PostgreSQL ships without a Snowball stemmer, accepted as
//!     valid names and normalized lowercase-only.
//!
//! **Bump [`ANALYZER_VERSION`] on any change to tokenization, normalization,
//! stop lists or stemming** — persisted full-text indexes compare it and
//! rebuild on mismatch.

use std::sync::OnceLock;
use unicode_normalization::UnicodeNormalization;

/// Version of the analyzer's observable behaviour (tokens, lexemes,
/// positions). Persisted indexes record it and rebuild when it changes.
pub const ANALYZER_VERSION: u32 = 2;

/// Highest storable lexeme position (PostgreSQL `MAXENTRYPOS - 1`); larger
/// positions clamp here.
pub const MAX_POS: u16 = 16383;

/// Most positions kept per lexeme (PostgreSQL `MAXNUMPOS`).
pub const MAX_NUM_POS: usize = 256;

/// A resolved text search configuration.
/// A resolved text search configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TsConfig {
    Simple,
    English,
    // Snowball-backed configs (rust-stemmers)
    Arabic,
    Danish,
    Dutch,
    Finnish,
    French,
    German,
    Greek,
    Hungarian,
    Italian,
    Norwegian,
    Portuguese,
    Romanian,
    Russian,
    Spanish,
    Swedish,
    Tamil,
    Turkish,
    // Lowercase-only configs (no Snowball stemmer in rust-stemmers)
    Armenian,
    Basque,
    Catalan,
    Hindi,
    Indonesian,
    Irish,
    Lithuanian,
    Nepali,
    Yiddish,
}

impl TsConfig {
    /// Every configuration, in catalog order.
    pub const ALL: [TsConfig; 28] = [
        TsConfig::Simple,
        TsConfig::English,
        TsConfig::Arabic,
        TsConfig::Danish,
        TsConfig::Dutch,
        TsConfig::Finnish,
        TsConfig::French,
        TsConfig::German,
        TsConfig::Greek,
        TsConfig::Hungarian,
        TsConfig::Italian,
        TsConfig::Norwegian,
        TsConfig::Portuguese,
        TsConfig::Romanian,
        TsConfig::Russian,
        TsConfig::Spanish,
        TsConfig::Swedish,
        TsConfig::Tamil,
        TsConfig::Turkish,
        TsConfig::Armenian,
        TsConfig::Basque,
        TsConfig::Catalan,
        TsConfig::Hindi,
        TsConfig::Indonesian,
        TsConfig::Irish,
        TsConfig::Lithuanian,
        TsConfig::Nepali,
        TsConfig::Yiddish,
    ];

    /// The unqualified catalog name (`english`, `simple`, …).
    pub fn name(self) -> &'static str {
        match self {
            TsConfig::Simple => "simple",
            TsConfig::English => "english",
            TsConfig::Arabic => "arabic",
            TsConfig::Danish => "danish",
            TsConfig::Dutch => "dutch",
            TsConfig::Finnish => "finnish",
            TsConfig::French => "french",
            TsConfig::German => "german",
            TsConfig::Greek => "greek",
            TsConfig::Hungarian => "hungarian",
            TsConfig::Italian => "italian",
            TsConfig::Norwegian => "norwegian",
            TsConfig::Portuguese => "portuguese",
            TsConfig::Romanian => "romanian",
            TsConfig::Russian => "russian",
            TsConfig::Spanish => "spanish",
            TsConfig::Swedish => "swedish",
            TsConfig::Tamil => "tamil",
            TsConfig::Turkish => "turkish",
            TsConfig::Armenian => "armenian",
            TsConfig::Basque => "basque",
            TsConfig::Catalan => "catalan",
            TsConfig::Hindi => "hindi",
            TsConfig::Indonesian => "indonesian",
            TsConfig::Irish => "irish",
            TsConfig::Lithuanian => "lithuanian",
            TsConfig::Nepali => "nepali",
            TsConfig::Yiddish => "yiddish",
        }
    }
}

/// An unknown configuration name; carries the case-folded, unqualified name
/// (what PostgreSQL's `42704` message quotes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownConfig(pub String);

impl std::fmt::Display for UnknownConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "text search configuration \"{}\" does not exist", self.0)
    }
}

impl std::error::Error for UnknownConfig {}

/// Resolve a configuration name (case-folded like PostgreSQL's `regconfig`;
/// an optional `pg_catalog.` qualifier is accepted).
pub fn resolve_config(name: &str) -> Result<TsConfig, UnknownConfig> {
    let lower = name.trim().to_ascii_lowercase();
    let base = lower.strip_prefix("pg_catalog.").unwrap_or(&lower);
    TsConfig::ALL
        .iter()
        .copied()
        .find(|c| c.name() == base)
        .ok_or_else(|| UnknownConfig(base.to_string()))
}

// ---------------------------------------------------------------------------
// Extended lexer — token kinds and scanning helpers.
// ---------------------------------------------------------------------------

/// Token kind produced by the lexer, mirroring PostgreSQL's default-parser
/// token-type taxonomy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    /// Contiguous ASCII letter sequence: `hello`
    AsciiWord,
    /// Letter sequence containing at least one non-ASCII codepoint: `naïve`
    Word,
    /// Whole hyphenated compound: `state-of-the-art`
    HWord,
    /// Individual part inside a hyphenated compound: `state`, `of`, `the`, `art`
    HWordPart,
    /// Email address: `user@example.com`
    Email,
    /// URL with http or https scheme: `http://example.com/path`
    Url,
    /// Decimal floating-point literal: `3.14`
    Float,
    /// Unsigned integer literal: `42`
    Integer,
}

/// Is `b` a byte that can appear inside a token (ASCII alnum or start/continuation
/// of a multi-byte UTF-8 sequence)?
#[inline]
fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b >= 0x80
}

fn is_word_at(bytes: &[u8], i: usize) -> bool {
    let c = std::str::from_utf8(&bytes[i..i + utf8_char_len(bytes, i)])
        .expect("valid UTF-8")
        .chars()
        .next()
        .unwrap();
    c.is_alphanumeric() || unicode_normalization::char::is_combining_mark(c)
}

/// Byte length of the UTF-8 codepoint whose first byte is at `bytes[i]`.
#[inline]
fn utf8_char_len(bytes: &[u8], i: usize) -> usize {
    match bytes[i] {
        b if b >= 0xF0 => 4,
        b if b >= 0xE0 => 3,
        b if b >= 0xC0 => 2,
        _ => 1,
    }
}

/// Scan a maximal run of "word" bytes (ASCII alnum or multi-byte UTF-8).
/// Returns the exclusive end byte offset.
fn scan_word_run(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    let n = bytes.len();
    while i < n {
        let b = bytes[i];
        if b.is_ascii_alphanumeric() {
            i += 1;
        } else if b >= 0x80 && is_word_at(bytes, i) {
            i += utf8_char_len(bytes, i);
        } else {
            break;
        }
    }
    i
}

/// Scan a maximal run of ASCII decimal digits.
fn scan_digits(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    i
}

/// Given that `local_end` is the end of a local-part word run and
/// `bytes[local_end] == b'@'`, try to scan the domain and return the
/// exclusive end offset of the full email, or `None`.
fn scan_email(bytes: &[u8], local_end: usize) -> Option<usize> {
    if bytes.get(local_end) != Some(&b'@') {
        return None;
    }
    let after_at = local_end + 1;
    if after_at >= bytes.len() || !is_token_byte(bytes[after_at]) {
        return None;
    }
    let domain_end = scan_word_run(bytes, after_at);
    if domain_end == after_at {
        return None;
    }
    if bytes.get(domain_end) != Some(&b'.') {
        return None;
    }
    let tld_start = domain_end + 1;
    if tld_start >= bytes.len() || !is_token_byte(bytes[tld_start]) {
        return None;
    }
    let mut end = scan_word_run(bytes, tld_start);
    if end == tld_start {
        return None;
    }
    // Accept additional dot-parts: user@mail.example.co.uk
    while end < bytes.len() && bytes[end] == b'.' {
        let next = scan_word_run(bytes, end + 1);
        if next == end + 1 {
            break;
        }
        end = next;
    }
    Some(end)
}

/// Scan a hyphenated compound `word(-word)*` starting at `start`.
/// Returns the exclusive end offset.
fn scan_hword(bytes: &[u8], start: usize) -> usize {
    let mut i = scan_word_run(bytes, start);
    let n = bytes.len();
    loop {
        if i >= n || bytes[i] != b'-' {
            break;
        }
        let after = i + 1;
        if after >= n || !is_word_at(bytes, after) {
            break;
        }
        i = scan_word_run(bytes, after);
    }
    i
}

/// Scan a URL (caller has verified `http://` or `https://` prefix).
fn scan_url(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    let n = bytes.len();
    while i < n {
        let b = bytes[i];
        if b.is_ascii_alphanumeric()
            || matches!(
                b,
                b':' | b'/'
                    | b'.'
                    | b'-'
                    | b'_'
                    | b'~'
                    | b'?'
                    | b'#'
                    | b'='
                    | b'&'
                    | b'%'
                    | b'+'
                    | b'@'
                    | b'!'
                    | b'$'
                    | b'\''
                    | b'('
                    | b')'
                    | b'*'
                    | b','
                    | b';'
            )
        {
            i += 1;
        } else if b >= 0x80 && is_word_at(bytes, i) {
            i += utf8_char_len(bytes, i);
        } else {
            break;
        }
    }
    i
}

// ---------------------------------------------------------------------------
// Span scanner and tokenizer.
// ---------------------------------------------------------------------------

/// A top-level token's byte span in the source text (hword parts are not
/// split out here).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub start: usize,
    pub end: usize,
    pub kind: TokenKind,
}

/// Scan the top-level token spans of `text`, in order.
///
/// Rules (priority order):
/// 1. `http://` / `https://` → [`TokenKind::Url`]
/// 2. Digit-start → [`TokenKind::Float`] or [`TokenKind::Integer`]
/// 3. Letter-start + `@` → [`TokenKind::Email`] (if domain validates)
/// 4. Letter-start + `-` + letter → [`TokenKind::HWord`]
/// 5. Pure ASCII letters → [`TokenKind::AsciiWord`]
/// 6. Letters containing non-ASCII → [`TokenKind::Word`]
pub fn scan_spans(text: &str) -> Vec<Span> {
    let bytes = text.as_bytes();
    let n = bytes.len();
    let mut spans = Vec::new();
    let mut i = 0;
    fn push(spans: &mut Vec<Span>, start: usize, end: usize, kind: TokenKind) {
        spans.push(Span { start, end, kind });
    }

    while i < n {
        let b = bytes[i];

        // Skip separators (ASCII non-alnum).
        if !is_word_at(bytes, i) {
            i += utf8_char_len(bytes, i);
            continue;
        }

        // 1. URL detection.
        if text[i..].starts_with("http://") || text[i..].starts_with("https://") {
            let j = scan_url(bytes, i);
            push(&mut spans, i, j, TokenKind::Url);
            i = j;
            continue;
        }

        // 2. Number (float or integer).
        if b.is_ascii_digit() {
            let j = scan_digits(bytes, i);
            if j < n && bytes[j] == b'.' && j + 1 < n && bytes[j + 1].is_ascii_digit() {
                let k = scan_digits(bytes, j + 1);
                push(&mut spans, i, k, TokenKind::Float);
                i = k;
            } else {
                push(&mut spans, i, j, TokenKind::Integer);
                i = j;
            }
            continue;
        }

        // Letter start: scan the initial word run.
        let word_end = scan_word_run(bytes, i);

        // 3. Email detection.
        if word_end < n
            && bytes[word_end] == b'@'
            && let Some(email_end) = scan_email(bytes, word_end)
        {
            push(&mut spans, i, email_end, TokenKind::Email);
            i = email_end;
            continue;
        }

        // 4. Hyphenated compound.
        if word_end < n
            && bytes[word_end] == b'-'
            && word_end + 1 < n
            && is_word_at(bytes, word_end + 1)
        {
            let compound_end = scan_hword(bytes, i);
            push(&mut spans, i, compound_end, TokenKind::HWord);
            i = compound_end;
            continue;
        }

        // 5 / 6. Plain word.
        let kind = if text[i..word_end].bytes().all(|b| b.is_ascii_alphabetic()) {
            TokenKind::AsciiWord
        } else {
            TokenKind::Word
        };
        push(&mut spans, i, word_end, kind);
        i = word_end;
    }
    spans
}

/// One raw token: its text (URLs and emails are already case-folded), kind,
/// 1-based position and byte span `[start, end)` in the source text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub text: String,
    pub kind: TokenKind,
    pub pos: u16,
    pub start: usize,
    pub end: usize,
}

/// Split `text` into tokens.
///
/// Every top-level span increments the position counter once (clamped to
/// [`MAX_POS`]). A hyphenated compound is emitted first as a whole
/// ([`TokenKind::HWord`]) and then each part as [`TokenKind::HWordPart`],
/// all at the compound's position, so stop-word positions are preserved like
/// PostgreSQL.
pub fn tokenize(text: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let mut pos: u32 = 0;
    for span in scan_spans(text) {
        pos += 1;
        let p = pos.min(MAX_POS as u32) as u16;
        let slice = &text[span.start..span.end];
        let tok_text = match span.kind {
            TokenKind::Url | TokenKind::Email => slice.to_lowercase(),
            _ => slice.to_string(),
        };
        out.push(Token {
            text: tok_text,
            kind: span.kind,
            pos: p,
            start: span.start,
            end: span.end,
        });
        if span.kind == TokenKind::HWord {
            let mut off = span.start;
            for part in slice.split('-') {
                if !part.is_empty() {
                    out.push(Token {
                        text: part.to_string(),
                        kind: TokenKind::HWordPart,
                        pos: p,
                        start: off,
                        end: off + part.len(),
                    });
                }
                off += part.len() + 1;
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Per-token normalization.
// ---------------------------------------------------------------------------

/// The process-wide stemmer cache: one `rust_stemmers::Stemmer` per algorithm
/// (stemmers are stateless function tables, so sharing is free).
fn cached_stemmer(algo: rust_stemmers::Algorithm) -> &'static rust_stemmers::Stemmer {
    use rust_stemmers::Algorithm as A;
    static CACHE: OnceLock<Vec<(A, rust_stemmers::Stemmer)>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| {
        [
            A::Arabic,
            A::Danish,
            A::Dutch,
            A::English,
            A::Finnish,
            A::French,
            A::German,
            A::Greek,
            A::Hungarian,
            A::Italian,
            A::Norwegian,
            A::Portuguese,
            A::Romanian,
            A::Russian,
            A::Spanish,
            A::Swedish,
            A::Tamil,
            A::Turkish,
        ]
        .into_iter()
        .map(|a| (a, rust_stemmers::Stemmer::create(a)))
        .collect()
    });
    &cache
        .iter()
        .find(|(a, _)| *a == algo)
        .expect("every rust-stemmers algorithm is cached")
        .1
}

/// Apply the rust-stemmers Snowball algorithm to a lowercased word.
pub fn stem_with_algo(word: &str, algo: rust_stemmers::Algorithm) -> String {
    cached_stemmer(algo).stem(word).into_owned()
}

/// The Snowball algorithm and stop list for a stemmer-backed config
/// (`None` for `simple`, `english` and the lowercase-only configs).
fn snowball(config: TsConfig) -> Option<(rust_stemmers::Algorithm, &'static [&'static str])> {
    use rust_stemmers::Algorithm as A;
    Some(match config {
        TsConfig::Arabic => (A::Arabic, &[]),
        TsConfig::Danish => (A::Danish, STOPWORDS_DA),
        TsConfig::Dutch => (A::Dutch, STOPWORDS_NL),
        TsConfig::Finnish => (A::Finnish, STOPWORDS_FI),
        TsConfig::French => (A::French, STOPWORDS_FR),
        TsConfig::German => (A::German, STOPWORDS_DE),
        TsConfig::Greek => (A::Greek, STOPWORDS_EL),
        TsConfig::Hungarian => (A::Hungarian, STOPWORDS_HU),
        TsConfig::Italian => (A::Italian, STOPWORDS_IT),
        TsConfig::Norwegian => (A::Norwegian, STOPWORDS_NO),
        TsConfig::Portuguese => (A::Portuguese, STOPWORDS_PT),
        TsConfig::Romanian => (A::Romanian, STOPWORDS_RO),
        TsConfig::Russian => (A::Russian, STOPWORDS_RU),
        TsConfig::Spanish => (A::Spanish, STOPWORDS_ES),
        TsConfig::Swedish => (A::Swedish, STOPWORDS_SV),
        TsConfig::Tamil => (A::Tamil, &[]),
        TsConfig::Turkish => (A::Turkish, STOPWORDS_TR),
        _ => return None,
    })
}

/// Normalize one token under a configuration. `None` = dropped (stop word).
///
/// * `Email`, `Url`, `HWord` — pass through case-folded; no stop-word filter,
///   no stemming.
/// * `Float`, `Integer` — kept as-is.
/// * `AsciiWord`, `HWordPart`, `Word` — the full linguistic pipeline:
///   lowercase → stop-word filter → stemmer.
pub fn normalize_token(config: TsConfig, token: &str, kind: TokenKind) -> Option<String> {
    match kind {
        TokenKind::Email | TokenKind::Url | TokenKind::HWord => Some(token.to_lowercase()),
        TokenKind::Float | TokenKind::Integer => Some(token.to_string()),
        TokenKind::AsciiWord | TokenKind::HWordPart | TokenKind::Word => {
            let lower = token.to_lowercase();
            if config == TsConfig::English {
                if !lower.bytes().all(|b| b.is_ascii_lowercase()) {
                    return Some(lower);
                }
                if STOP_WORDS.contains(&lower.as_str()) {
                    return None;
                }
                return Some(porter_stem(&lower));
            }
            let Some((algo, stop)) = snowball(config) else {
                // `simple` and the lowercase-only configs: no stemming.
                return Some(lower);
            };
            let word = if config == TsConfig::Russian {
                // NFC normalization and ё→е before stopword check and stemming.
                let nfc: String = lower.nfc().collect();
                nfc.replace('ё', "е")
            } else {
                lower
            };
            if stop.contains(&word.as_str()) {
                return None;
            }
            let stem = stem_with_algo(&word, algo);
            if stem.is_empty() { None } else { Some(stem) }
        }
    }
}

// ---------------------------------------------------------------------------
// Whole-text analysis.
// ---------------------------------------------------------------------------

/// One analyzed lexeme occurrence: the normalized lexeme, its 1-based
/// position, and the byte span of the source token it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnalyzedToken {
    pub lexeme: String,
    pub pos: u16,
    pub start: usize,
    pub end: usize,
}

/// Tokenize and normalize `text`, keeping every surviving occurrence in
/// token order (hword compounds and their parts share a position).
pub fn analyze(config: TsConfig, text: &str) -> Vec<AnalyzedToken> {
    tokenize(text)
        .into_iter()
        .filter_map(|t| {
            normalize_token(config, &t.text, t.kind).map(|lexeme| AnalyzedToken {
                lexeme,
                pos: t.pos,
                start: t.start,
                end: t.end,
            })
        })
        .collect()
}

/// `to_tsvector`-shaped analysis: sorted unique lexemes, each with sorted,
/// unique, clamped (`1..=MAX_POS`) and truncated (`MAX_NUM_POS`) positions.
pub fn lexemes(config: TsConfig, text: &str) -> Vec<(String, Vec<u16>)> {
    merge_lexemes(
        analyze(config, text)
            .into_iter()
            .map(|t| (t.lexeme, vec![t.pos]))
            .collect(),
    )
}

/// Sort by word, merge duplicates (union of positions) and enforce the
/// per-lexeme position invariants — the same rule as PostgreSQL's tsvector
/// normalization.
pub fn merge_lexemes(raw: Vec<(String, Vec<u16>)>) -> Vec<(String, Vec<u16>)> {
    let mut sorted = raw;
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out: Vec<(String, Vec<u16>)> = Vec::with_capacity(sorted.len());
    for (word, positions) in sorted {
        match out.last_mut() {
            Some(last) if last.0 == word => last.1.extend(positions),
            _ => out.push((word, positions)),
        }
    }
    for (_, positions) in &mut out {
        positions
            .iter_mut()
            .for_each(|p| *p = (*p).clamp(1, MAX_POS));
        positions.sort_unstable();
        positions.dedup();
        positions.truncate(MAX_NUM_POS);
    }
    out
}

// ---------------------------------------------------------------------------
// Language stop-word lists (PostgreSQL Snowball stopword files).
// ---------------------------------------------------------------------------

/// Danish stopwords (PostgreSQL `danish.stop`, 94 words).
static STOPWORDS_DA: &[&str] = &[
    "ad", "af", "alle", "alt", "anden", "at", "også", "være", "blev", "blive", "bliver", "da",
    "de", "dem", "den", "denne", "der", "deres", "det", "dette", "dig", "din", "disse", "dog",
    "du", "efter", "eller", "en", "end", "er", "et", "for", "fra", "han", "ham", "hans", "har",
    "have", "havde", "hende", "hendes", "her", "hos", "hun", "hvad", "hvis", "hvor", "i", "ikke",
    "ind", "jeg", "jer", "jo", "kunne", "man", "mange", "med", "meget", "men", "mig", "min",
    "mine", "mit", "mod", "ned", "noget", "nogle", "nu", "når", "og", "om", "op", "os", "over",
    "på", "selv", "sig", "sin", "sine", "sit", "skal", "skulle", "som", "sådan", "til", "thi",
    "ud", "under", "var", "vi", "vil", "ville", "vor", "været",
];

/// Dutch stopwords (PostgreSQL `dutch.stop`, 99 words).
static STOPWORDS_NL: &[&str] = &[
    "aan", "al", "alle", "alles", "als", "altijd", "andere", "ben", "bij", "daar", "dan", "dat",
    "de", "den", "der", "deze", "die", "doch", "doen", "door", "drie", "du", "dus", "een", "eens",
    "er", "ge", "geen", "geweest", "haar", "had", "heb", "hebben", "heeft", "hem", "het", "hier",
    "hij", "hoe", "hun", "iemand", "iets", "ik", "in", "is", "ja", "je", "jij", "jou", "jullie",
    "kan", "kon", "kunnen", "maar", "me", "meer", "men", "met", "mij", "mijn", "moet", "na",
    "naar", "net", "niets", "niet", "nog", "nu", "of", "om", "omdat", "ons", "onze", "ook", "op",
    "over", "reeds", "se", "toch", "te", "tegen", "tot", "u", "uit", "van", "veel", "voor",
    "wanner", "want", "waren", "was", "wezen", "wie", "wij", "wordt", "worden", "zal", "ze",
    "zelf", "zich", "zij", "zijn", "zo", "zonder", "zou",
];

/// Finnish stopwords (PostgreSQL `finnish.stop`).
static STOPWORDS_FI: &[&str] = &[
    "ei",
    "emme",
    "en",
    "ette",
    "hän",
    "he",
    "heidän",
    "heille",
    "heiltä",
    "heissä",
    "heistä",
    "heihin",
    "heitä",
    "itse",
    "ja",
    "jo",
    "joita",
    "jokin",
    "joka",
    "joko",
    "jolloin",
    "jolle",
    "jonka",
    "jonkin",
    "jos",
    "jota",
    "jotka",
    "jotta",
    "juuri",
    "jälleen",
    "kaikki",
    "kanssa",
    "kenelle",
    "keneltä",
    "kenellä",
    "kenet",
    "kenen",
    "kerran",
    "ketkä",
    "koko",
    "koska",
    "kuka",
    "kukaan",
    "kun",
    "kuinka",
    "kukin",
    "kunnes",
    "me",
    "miksi",
    "mikä",
    "missä",
    "miten",
    "mitkä",
    "mitä",
    "molemmat",
    "monta",
    "muita",
    "muun",
    "muut",
    "myös",
    "ne",
    "niin",
    "nopeasti",
    "nyt",
    "näiden",
    "näille",
    "näissä",
    "näistä",
    "näitä",
    "nämä",
    "o",
    "oikein",
    "olemme",
    "olette",
    "olen",
    "oli",
    "olivat",
    "olit",
    "olitte",
    "ollut",
    "olla",
    "on",
    "onko",
    "osa",
    "ovat",
    "pian",
    "päin",
    "s",
    "samoin",
    "se",
    "sekä",
    "sen",
    "sille",
    "sinulla",
    "sinulta",
    "sinulle",
    "siitä",
    "siinä",
    "siihen",
    "siellä",
    "sieltä",
    "sitten",
    "sitä",
    "tai",
    "taas",
    "täksi",
    "tällä",
    "tälle",
    "täältä",
    "täällä",
    "tänne",
    "tässä",
    "tätä",
    "täältä",
    "te",
    "teidän",
    "teille",
    "teiltä",
    "teissä",
    "teistä",
    "teihin",
    "teitä",
    "tuolla",
    "tuolloin",
    "tuolta",
    "tuonne",
    "tuolle",
    "tuosta",
    "ulos",
    "vain",
    "vai",
    "varsin",
    "vasta",
    "vielä",
    "viime",
    "voi",
    "voidaan",
    "voitte",
    "voit",
    "voivat",
    "vuoksi",
    "yhteen",
    "yksi",
    "ylös",
];

/// French stopwords (PostgreSQL `french.stop`).
static STOPWORDS_FR: &[&str] = &[
    "à", "ai", "aie", "aient", "aies", "ait", "au", "aura", "aurai", "auraient", "aurais",
    "aurait", "auras", "aurez", "auriez", "aurions", "aurons", "auront", "aux", "avais", "avait",
    "avec", "avez", "aviez", "avions", "avons", "avaient", "ayant", "ayante", "ayantes", "ayants",
    "ayez", "ayons", "c", "ce", "ces", "cet", "cette", "d", "dans", "de", "des", "du", "elle",
    "en", "es", "est", "et", "eu", "eue", "eues", "eus", "eusse", "eussent", "eusses", "eussiez",
    "eussions", "eut", "eûmes", "eûtes", "eurent", "eût", "eux", "fus", "fut", "fûmes", "fûtes",
    "furent", "fusse", "fussent", "fusses", "fussiez", "fussions", "fût", "il", "ils", "j", "je",
    "l", "la", "le", "les", "leur", "lui", "m", "ma", "mais", "me", "même", "mes", "moi", "mon",
    "n", "ne", "nos", "notre", "nous", "on", "ou", "par", "pas", "pour", "qu", "que", "qui", "s",
    "sa", "se", "sera", "serai", "seraient", "serais", "serait", "seras", "serez", "seriez",
    "serions", "serons", "seront", "ses", "si", "soit", "soient", "sois", "soyez", "soyons", "son",
    "sommes", "sont", "suis", "sur", "t", "ta", "te", "tes", "toi", "ton", "tu", "un", "une",
    "vos", "votre", "vous", "y", "était", "étaient", "étais", "étant", "étante", "étantes",
    "étants", "étée", "étées", "étés", "étiez", "étions", "été", "êtes",
];

/// German stopwords (PostgreSQL `german.stop`).
static STOPWORDS_DE: &[&str] = &[
    "aber",
    "alle",
    "allem",
    "allen",
    "aller",
    "alles",
    "als",
    "also",
    "am",
    "an",
    "ander",
    "andere",
    "anderem",
    "anderen",
    "anderer",
    "anderes",
    "anderm",
    "andern",
    "anderr",
    "anders",
    "auch",
    "auf",
    "aus",
    "bei",
    "bin",
    "bis",
    "bist",
    "da",
    "damit",
    "dann",
    "das",
    "dasselbe",
    "daß",
    "dazu",
    "dein",
    "deine",
    "deinem",
    "deinen",
    "deiner",
    "deines",
    "dem",
    "demselben",
    "den",
    "denselben",
    "denen",
    "denn",
    "der",
    "derer",
    "derselbe",
    "derselben",
    "des",
    "desselben",
    "dessen",
    "die",
    "dieselbe",
    "dieselben",
    "dich",
    "dir",
    "dies",
    "diese",
    "diesem",
    "diesen",
    "dieser",
    "dieses",
    "doch",
    "dort",
    "du",
    "durch",
    "ein",
    "eine",
    "einem",
    "einen",
    "einer",
    "eines",
    "einig",
    "einige",
    "einigem",
    "einigen",
    "einiger",
    "einiges",
    "einmal",
    "er",
    "es",
    "etwas",
    "euch",
    "euer",
    "eure",
    "eurem",
    "euren",
    "eurer",
    "eures",
    "für",
    "gegen",
    "gewesen",
    "hab",
    "habe",
    "haben",
    "hat",
    "hatte",
    "hatten",
    "hier",
    "hin",
    "hinter",
    "ich",
    "ihm",
    "ihn",
    "ihnen",
    "ihr",
    "ihre",
    "ihrem",
    "ihren",
    "ihrer",
    "ihres",
    "im",
    "in",
    "indem",
    "ins",
    "ist",
    "jede",
    "jedem",
    "jeden",
    "jeder",
    "jedes",
    "jene",
    "jenem",
    "jenen",
    "jener",
    "jenes",
    "jetzt",
    "kann",
    "kein",
    "keine",
    "keinem",
    "keinen",
    "keiner",
    "keines",
    "können",
    "könnte",
    "machen",
    "man",
    "manche",
    "manchem",
    "manchen",
    "mancher",
    "manches",
    "mein",
    "meine",
    "meinem",
    "meinen",
    "meiner",
    "meines",
    "mich",
    "mir",
    "mit",
    "muss",
    "musste",
    "nach",
    "nicht",
    "nichts",
    "noch",
    "nun",
    "nur",
    "ob",
    "oder",
    "ohne",
    "sehr",
    "sein",
    "seine",
    "seinem",
    "seinen",
    "seiner",
    "seines",
    "selbst",
    "sich",
    "sie",
    "sind",
    "so",
    "solche",
    "solchem",
    "solchen",
    "solcher",
    "solches",
    "soll",
    "sollte",
    "sondern",
    "sonst",
    "über",
    "um",
    "und",
    "uns",
    "unse",
    "unsem",
    "unsen",
    "unser",
    "unses",
    "unter",
    "viel",
    "vom",
    "von",
    "vor",
    "während",
    "war",
    "waren",
    "warst",
    "was",
    "weg",
    "weil",
    "weiter",
    "welche",
    "welchem",
    "welchen",
    "welcher",
    "welches",
    "wenn",
    "werde",
    "werden",
    "wie",
    "wieder",
    "will",
    "wir",
    "wird",
    "wirst",
    "wo",
    "wollen",
    "wollte",
    "würde",
    "würden",
    "zu",
    "zum",
    "zur",
    "zwar",
    "zwischen",
];

/// Hungarian stopwords (PostgreSQL `hungarian.stop`, 175 words).
static STOPWORDS_HU: &[&str] = &[
    "a",
    "abban",
    "ahhoz",
    "ahol",
    "ahogy",
    "aki",
    "akik",
    "akkor",
    "alatt",
    "által",
    "általában",
    "amely",
    "amelyek",
    "amelyekben",
    "amelyeket",
    "amelyet",
    "amelynek",
    "ami",
    "amit",
    "amolyan",
    "amíg",
    "amikor",
    "an",
    "annak",
    "arra",
    "arról",
    "at",
    "az",
    "azok",
    "azon",
    "azt",
    "azzal",
    "azért",
    "aztán",
    "azután",
    "azonban",
    "bár",
    "be",
    "belül",
    "benne",
    "cikk",
    "cikkek",
    "cikkeket",
    "csak",
    "de",
    "e",
    "eddig",
    "egész",
    "egy",
    "egyes",
    "egyetlen",
    "egyéb",
    "egyik",
    "egyre",
    "ekkor",
    "el",
    "elég",
    "ellen",
    "elő",
    "először",
    "előtt",
    "első",
    "én",
    "éppen",
    "ebben",
    "ehhez",
    "emilyen",
    "ennek",
    "erre",
    "ez",
    "ezt",
    "ezek",
    "ezen",
    "ezzel",
    "ezért",
    "és",
    "fel",
    "felé",
    "hanem",
    "hiszen",
    "hogy",
    "hogyan",
    "igen",
    "így",
    "ill",
    "ill.",
    "illetve",
    "ilyen",
    "ilyenkor",
    "ison",
    "ismét",
    "itt",
    "jó",
    "jól",
    "jobban",
    "kell",
    "kellett",
    "keresztül",
    "keressünk",
    "ki",
    "kívül",
    "között",
    "közül",
    "legalább",
    "lehet",
    "lehetett",
    "legyen",
    "lenne",
    "lenni",
    "lesz",
    "lett",
    "maga",
    "magát",
    "majd",
    "már",
    "más",
    "másik",
    "meg",
    "még",
    "mellett",
    "mert",
    "mely",
    "melyek",
    "mi",
    "mit",
    "míg",
    "miért",
    "milyen",
    "mikor",
    "minden",
    "mindent",
    "mindenki",
    "mindig",
    "mint",
    "mintha",
    "mivel",
    "most",
    "nagy",
    "nagyobb",
    "nagyon",
    "ne",
    "néha",
    "nekem",
    "neki",
    "nem",
    "néhány",
    "nélkül",
    "nincs",
    "olyan",
    "ott",
    "össze",
    "ő",
    "ők",
    "őket",
    "pedig",
    "persze",
    "rá",
    "s",
    "saját",
    "sem",
    "semmi",
    "sok",
    "sokat",
    "sokkal",
    "számára",
    "szemben",
    "szerint",
    "szinte",
    "talán",
    "tehát",
    "teljes",
    "tovább",
    "továbbá",
    "több",
    "úgy",
    "ugyanis",
    "új",
    "újabb",
    "újra",
    "után",
    "utána",
    "utolsó",
    "vagy",
    "vagyis",
    "valaki",
    "valami",
    "valamint",
    "való",
    "vagyok",
    "van",
    "vannak",
    "vissza",
    "vele",
    "viszont",
    "volt",
    "voltam",
    "voltak",
    "voltunk",
    "volna",
];

/// Italian stopwords (PostgreSQL `italian.stop`).
static STOPWORDS_IT: &[&str] = &[
    "a",
    "abbia",
    "abbiamo",
    "abbiano",
    "abbiate",
    "ad",
    "agl",
    "agli",
    "ai",
    "al",
    "all",
    "alla",
    "alle",
    "allo",
    "anche",
    "avendo",
    "avere",
    "avesse",
    "avessero",
    "avessi",
    "avessimo",
    "aveste",
    "avesti",
    "avete",
    "aveva",
    "avevamo",
    "avevano",
    "avevate",
    "avevi",
    "avevo",
    "avrai",
    "avranno",
    "avrebbe",
    "avrebbero",
    "avrei",
    "avremmo",
    "avremo",
    "avreste",
    "avresti",
    "avrete",
    "avrò",
    "avuta",
    "avute",
    "avuti",
    "avuto",
    "c",
    "che",
    "chi",
    "ci",
    "coi",
    "col",
    "come",
    "con",
    "cui",
    "da",
    "dal",
    "dall",
    "dalla",
    "dalle",
    "dagl",
    "dagli",
    "dai",
    "degli",
    "dei",
    "del",
    "dell",
    "della",
    "delle",
    "dello",
    "di",
    "dove",
    "dov",
    "e",
    "ed",
    "era",
    "eravamo",
    "erano",
    "eravate",
    "eri",
    "ero",
    "è",
    "essendo",
    "faccio",
    "facciamo",
    "facciano",
    "facciate",
    "fai",
    "fanno",
    "farà",
    "farai",
    "faranno",
    "farebbe",
    "farebbero",
    "farei",
    "faremmo",
    "faremo",
    "fareste",
    "faresti",
    "farete",
    "farò",
    "facendo",
    "facesse",
    "facessero",
    "facessi",
    "facessimo",
    "faceste",
    "facesti",
    "faceva",
    "facevamo",
    "facevano",
    "facevate",
    "facevi",
    "facevo",
    "fece",
    "fecero",
    "feci",
    "facemmo",
    "faceste",
    "fosti",
    "fu",
    "fummo",
    "furono",
    "fosse",
    "fossero",
    "fossi",
    "fossimo",
    "fui",
    "fuori",
    "gli",
    "ha",
    "hai",
    "hanno",
    "ho",
    "i",
    "il",
    "in",
    "io",
    "l",
    "la",
    "le",
    "lei",
    "li",
    "lo",
    "loro",
    "lui",
    "ma",
    "me",
    "mi",
    "mia",
    "miei",
    "mie",
    "mio",
    "ne",
    "negl",
    "negli",
    "nei",
    "nel",
    "nell",
    "nella",
    "nelle",
    "nello",
    "noi",
    "non",
    "nostra",
    "nostre",
    "nostri",
    "nostro",
    "o",
    "per",
    "perché",
    "più",
    "quale",
    "quanta",
    "quante",
    "quanti",
    "quanto",
    "quella",
    "quelle",
    "quelli",
    "quello",
    "questa",
    "queste",
    "questi",
    "questo",
    "qui",
    "quì",
    "sarà",
    "sarai",
    "saranno",
    "sarebbe",
    "sarebbero",
    "sarei",
    "saremmo",
    "saremo",
    "sareste",
    "saresti",
    "sarete",
    "sarò",
    "se",
    "sei",
    "si",
    "sia",
    "siano",
    "siate",
    "siamo",
    "siete",
    "sono",
    "sta",
    "stai",
    "stando",
    "stanno",
    "starà",
    "starai",
    "staranno",
    "starebbe",
    "starebbero",
    "starei",
    "staremmo",
    "staremo",
    "stareste",
    "staresti",
    "starete",
    "starò",
    "stata",
    "state",
    "stati",
    "stava",
    "stavamo",
    "stavano",
    "stavate",
    "stavi",
    "stavo",
    "stessa",
    "stesse",
    "stessero",
    "stessi",
    "stessimo",
    "steste",
    "stesti",
    "stette",
    "stettero",
    "stetti",
    "stemmo",
    "stia",
    "stiamo",
    "stiano",
    "stiate",
    "sto",
    "su",
    "sua",
    "sue",
    "sugl",
    "sugli",
    "sui",
    "sul",
    "sull",
    "sulla",
    "sulle",
    "sullo",
    "suoi",
    "suo",
    "ti",
    "tra",
    "tu",
    "tua",
    "tue",
    "tuo",
    "tuoi",
    "tutto",
    "tutti",
    "u",
    "un",
    "una",
    "uno",
    "vi",
    "vo",
    "voi",
    "vostra",
    "vostre",
    "vostri",
    "vostro",
];

/// Norwegian stopwords (PostgreSQL `norwegian.stop`, Bokmal + Nynorsk).
static STOPWORDS_NO: &[&str] = &[
    "og", "i", "jeg", "det", "at", "en", "et", "den", "til", "er", "som", "på", "de", "med", "han",
    "av", "for", "ikke", "der", "var", "meg", "seg", "men", "har", "om", "vi", "min", "over", "da",
    "fra", "du", "ut", "sin", "dem", "oss", "opp", "man", "hans", "hvor", "eller", "hva", "skal",
    "selv", "her", "alle", "vil", "ble", "kunne", "inn", "når", "være", "noe", "ville", "jo",
    "etter", "ned", "skulle", "denne", "end", "dette", "mitt", "under", "ha", "deg", "andre",
    "hennes", "mine", "alt", "mye", "sitt", "sine", "mot", "disse", "hvis", "din", "noen", "hos",
    "mange", "blir", "vært", "dere", "slik", "nei", "ja", "no", "vel", "ikkje", "si", "ein", "ei",
    "eit", "dei", "vere", "å",
];

/// Portuguese stopwords (PostgreSQL `portuguese.stop`, 203 words).
static STOPWORDS_PT: &[&str] = &[
    "a",
    "à",
    "ao",
    "aos",
    "aquela",
    "aquelas",
    "aquele",
    "aqueles",
    "aquilo",
    "as",
    "às",
    "até",
    "com",
    "como",
    "da",
    "das",
    "de",
    "dela",
    "delas",
    "dele",
    "deles",
    "depois",
    "do",
    "dos",
    "e",
    "ela",
    "elas",
    "ele",
    "eles",
    "em",
    "entre",
    "era",
    "éramos",
    "eram",
    "essa",
    "essas",
    "esse",
    "esses",
    "esta",
    "estamos",
    "estão",
    "estar",
    "estas",
    "estava",
    "estávamos",
    "estavam",
    "esteve",
    "estiver",
    "estivermos",
    "estiverem",
    "estivera",
    "estivéramos",
    "estivesse",
    "estivéssemos",
    "estivessem",
    "estiveram",
    "este",
    "estes",
    "estou",
    "está",
    "eu",
    "foi",
    "fomos",
    "for",
    "fora",
    "foram",
    "formos",
    "forem",
    "fôramos",
    "fosse",
    "fôssemos",
    "fossem",
    "fui",
    "há",
    "haja",
    "hajamos",
    "hajam",
    "havemos",
    "hão",
    "houve",
    "houvemos",
    "houveram",
    "houvera",
    "houvéramos",
    "houvesse",
    "houvéssemos",
    "houvessem",
    "houver",
    "houvermos",
    "houverem",
    "houverei",
    "houverá",
    "houveremos",
    "houverão",
    "houveria",
    "houveríamos",
    "houveriam",
    "hei",
    "isso",
    "isto",
    "já",
    "lhe",
    "lhes",
    "me",
    "mesmo",
    "meu",
    "meus",
    "minha",
    "minhas",
    "muito",
    "na",
    "nas",
    "nem",
    "no",
    "nos",
    "nós",
    "nossa",
    "nossas",
    "nosso",
    "nossos",
    "num",
    "numa",
    "não",
    "nós",
    "o",
    "os",
    "ou",
    "para",
    "pela",
    "pelas",
    "pelo",
    "pelos",
    "por",
    "qual",
    "quando",
    "que",
    "quem",
    "se",
    "seja",
    "sejamos",
    "sejam",
    "será",
    "seremos",
    "serão",
    "seria",
    "seríamos",
    "seriam",
    "serei",
    "sou",
    "são",
    "somos",
    "sua",
    "suas",
    "seu",
    "seus",
    "só",
    "também",
    "te",
    "tem",
    "temos",
    "tém",
    "tinha",
    "tínhamos",
    "tinham",
    "tive",
    "tivemos",
    "tiveram",
    "tivera",
    "tivéramos",
    "tenha",
    "tenhamos",
    "tenham",
    "tivesse",
    "tivéssemos",
    "tivessem",
    "tiver",
    "tivermos",
    "tiverem",
    "terei",
    "terá",
    "teremos",
    "terão",
    "teria",
    "teríamos",
    "teriam",
    "teve",
    "tu",
    "tua",
    "tuas",
    "teu",
    "teus",
    "tenho",
    "tienes",
    "um",
    "uma",
    "você",
    "vocês",
    "vos",
    "vossas",
    "vosso",
    "vossos",
];

/// Romanian stopwords (stopwords-iso/stopwords-ro; PostgreSQL ships no romanian.stop).
static STOPWORDS_RO: &[&str] = &[
    "a",
    "acea",
    "aceea",
    "acel",
    "acela",
    "acele",
    "acelasi",
    "acelea",
    "aceeasi",
    "aceasta",
    "acestea",
    "acest",
    "acesta",
    "aceste",
    "acestui",
    "acestor",
    "acelor",
    "acolo",
    "acum",
    "ai",
    "aia",
    "aici",
    "al",
    "ale",
    "alea",
    "alt",
    "alta",
    "alte",
    "altceva",
    "altcineva",
    "altfel",
    "altul",
    "am",
    "ar",
    "are",
    "atunci",
    "au",
    "ba",
    "ca",
    "că",
    "căci",
    "care",
    "cel",
    "cela",
    "cele",
    "celor",
    "ceia",
    "ceea",
    "chiar",
    "cine",
    "cineva",
    "când",
    "câte",
    "câteva",
    "cât",
    "cu",
    "cui",
    "cum",
    "da",
    "dacă",
    "dar",
    "de",
    "deci",
    "deoarece",
    "desi",
    "deși",
    "din",
    "dintr",
    "două",
    "dumneavoastră",
    "dânsul",
    "dânsa",
    "dânșii",
    "dânsele",
    "e",
    "ea",
    "ei",
    "el",
    "ele",
    "era",
    "este",
    "ești",
    "eu",
    "față",
    "fi",
    "fie",
    "fiecare",
    "fiindcă",
    "în",
    "înainte",
    "înaintea",
    "între",
    "încă",
    "înspre",
    "la",
    "le",
    "li",
    "lor",
    "lui",
    "mai",
    "mea",
    "mele",
    "mereu",
    "meu",
    "mi",
    "mie",
    "mine",
    "mult",
    "multă",
    "mulți",
    "multe",
    "ne",
    "nicidecum",
    "nimic",
    "nimeni",
    "noi",
    "noastre",
    "nostru",
    "noastră",
    "nu",
    "o",
    "or",
    "ori",
    "pe",
    "pentru",
    "poate",
    "prin",
    "puțin",
    "s",
    "sa",
    "sau",
    "se",
    "si",
    "și",
    "ști",
    "te",
    "tău",
    "ta",
    "tale",
    "tu",
    "ți",
    "unde",
    "unele",
    "unii",
    "unui",
    "unor",
    "unora",
    "unu",
    "unuia",
    "vă",
    "vom",
    "vor",
    "vostru",
    "voastre",
    "voi",
    "voastră",
];

/// Russian stopwords (PostgreSQL `russian.stop`, 145 words; Cyrillic Unicode).
static STOPWORDS_RU: &[&str] = &[
    "а",
    "без",
    "более",
    "больше",
    "будет",
    "будто",
    "бы",
    "был",
    "была",
    "были",
    "было",
    "быть",
    "в",
    "вам",
    "вас",
    "вдруг",
    "ведь",
    "во",
    "вот",
    "впрочем",
    "все",
    "всегда",
    "всего",
    "всех",
    "всю",
    "вы",
    "где",
    "да",
    "даже",
    "два",
    "для",
    "до",
    "если",
    "есть",
    "еще",
    "ж",
    "за",
    "зачем",
    "здесь",
    "и",
    "из",
    "или",
    "им",
    "иногда",
    "их",
    "к",
    "как",
    "какая",
    "какой",
    "когда",
    "конечно",
    "кто",
    "куда",
    "ли",
    "лучше",
    "между",
    "меня",
    "много",
    "может",
    "можно",
    "мне",
    "мой",
    "моя",
    "мы",
    "на",
    "над",
    "надо",
    "наконец",
    "нас",
    "не",
    "него",
    "нее",
    "ней",
    "нельзя",
    "нет",
    "нибудь",
    "никогда",
    "ним",
    "них",
    "ничего",
    "но",
    "ну",
    "о",
    "об",
    "один",
    "он",
    "она",
    "они",
    "опять",
    "от",
    "перед",
    "по",
    "после",
    "потому",
    "потом",
    "почти",
    "при",
    "про",
    "раз",
    "разве",
    "с",
    "сам",
    "се",
    "себе",
    "себя",
    "сейчас",
    "си",
    "со",
    "совсем",
    "так",
    "такой",
    "там",
    "тебя",
    "тем",
    "теперь",
    "то",
    "тогда",
    "того",
    "тоже",
    "только",
    "том",
    "тот",
    "три",
    "тут",
    "ты",
    "у",
    "уж",
    "уже",
    "хорошо",
    "хоть",
    "через",
    "что",
    "чтоб",
    "чтобы",
    "чуть",
    "эти",
    "этого",
    "этой",
    "этом",
    "этот",
    "эту",
    "я",
];

/// Spanish stopwords (PostgreSQL `spanish.stop`, 238 words).
static STOPWORDS_ES: &[&str] = &[
    "a",
    "al",
    "algo",
    "algunas",
    "algunos",
    "ante",
    "antes",
    "como",
    "con",
    "contra",
    "cual",
    "cuando",
    "de",
    "del",
    "desde",
    "donde",
    "durante",
    "e",
    "el",
    "ella",
    "ellas",
    "ellos",
    "en",
    "entre",
    "era",
    "erais",
    "éramos",
    "eran",
    "eras",
    "eres",
    "es",
    "esa",
    "esas",
    "ese",
    "eso",
    "esos",
    "esta",
    "estaba",
    "estabais",
    "estábamos",
    "estaban",
    "estabas",
    "estad",
    "estada",
    "estadas",
    "estado",
    "estados",
    "estamos",
    "estando",
    "estar",
    "estarán",
    "estarás",
    "estaré",
    "estaréis",
    "estaremos",
    "estarían",
    "estarías",
    "estaría",
    "estaríais",
    "estaríamos",
    "estás",
    "están",
    "esté",
    "estéis",
    "estemos",
    "estén",
    "estas",
    "este",
    "esto",
    "estos",
    "estoy",
    "estuve",
    "estuviera",
    "estuvierais",
    "estuviéramos",
    "estuvieran",
    "estuvieras",
    "estuvieron",
    "estuviese",
    "estuvieseis",
    "estuviésemos",
    "estuviesen",
    "estuvieses",
    "estuvo",
    "estuviste",
    "estuvisteis",
    "estuvimos",
    "fui",
    "fue",
    "fuera",
    "fuerais",
    "fuéramos",
    "fueran",
    "fueras",
    "fueron",
    "fuese",
    "fueseis",
    "fuésemos",
    "fuesen",
    "fueses",
    "fuiste",
    "fuisteis",
    "fuimos",
    "ha",
    "había",
    "habíais",
    "habíamos",
    "habían",
    "habías",
    "habida",
    "habidas",
    "habido",
    "habidos",
    "habiendo",
    "habrán",
    "habrás",
    "habré",
    "habréis",
    "habremos",
    "habrían",
    "habrías",
    "habría",
    "habríais",
    "habríamos",
    "han",
    "has",
    "hasta",
    "hay",
    "haya",
    "hayáis",
    "hayamos",
    "hayan",
    "hayas",
    "he",
    "hemos",
    "hubiera",
    "hubierais",
    "hubiéramos",
    "hubieran",
    "hubieras",
    "hubieron",
    "hubiese",
    "hubieseis",
    "hubiésemos",
    "hubiesen",
    "hubieses",
    "hubo",
    "hubiste",
    "hubisteis",
    "hubimos",
    "il",
    "la",
    "las",
    "le",
    "les",
    "lo",
    "los",
    "me",
    "mi",
    "mis",
    "muchos",
    "mucho",
    "muy",
    "más",
    "mí",
    "mía",
    "mías",
    "mío",
    "míos",
    "nada",
    "ni",
    "no",
    "nos",
    "nosotras",
    "nosotros",
    "nuestra",
    "nuestras",
    "nuestro",
    "nuestros",
    "o",
    "os",
    "otra",
    "otras",
    "otro",
    "otros",
    "para",
    "pero",
    "por",
    "porque",
    "que",
    "quien",
    "quienes",
    "qué",
    "se",
    "sea",
    "seáis",
    "seamos",
    "sean",
    "seas",
    "sentid",
    "sentida",
    "sentidas",
    "sentido",
    "sentidos",
    "sintiendo",
    "ser",
    "será",
    "seráis",
    "serán",
    "serás",
    "seré",
    "seréis",
    "seremos",
    "serían",
    "serías",
    "sería",
    "seríais",
    "seríamos",
    "si",
    "siente",
    "sin",
    "sobre",
    "sois",
    "somos",
    "son",
    "soy",
    "su",
    "sus",
    "suya",
    "suyas",
    "suyo",
    "suyos",
    "sé",
    "sí",
    "también",
    "tanto",
    "te",
    "tendrán",
    "tendrás",
    "tendré",
    "tendréis",
    "tendremos",
    "tendrían",
    "tendrías",
    "tendría",
    "tendríais",
    "tendríamos",
    "tened",
    "tenemos",
    "tengo",
    "tenía",
    "teníais",
    "teníamos",
    "tenían",
    "tenías",
    "teniendo",
    "tenida",
    "tenidas",
    "tenido",
    "tenidos",
    "tiene",
    "tienen",
    "tienes",
    "ti",
    "tú",
    "tu",
    "tus",
    "tuya",
    "tuyas",
    "tuyo",
    "tuyos",
    "tuviera",
    "tuvierais",
    "tuviéramos",
    "tuvieran",
    "tuvieras",
    "tuvieron",
    "tuviese",
    "tuvieseis",
    "tuviésemos",
    "tuviesen",
    "tuvieses",
    "tuvo",
    "tuviste",
    "tuvisteis",
    "tuvimos",
    "un",
    "una",
    "unas",
    "unos",
    "vosotras",
    "vosotros",
    "vuestro",
    "vuestra",
    "vuestros",
    "vuestras",
    "y",
    "ya",
    "yo",
    "él",
    "ésa",
    "ésas",
    "ése",
    "ésos",
    "ésta",
    "éstas",
    "éste",
    "éstos",
];

/// Swedish stopwords (PostgreSQL `swedish.stop`, 114 words).
static STOPWORDS_SV: &[&str] = &[
    "allt", "alla", "att", "av", "blev", "bli", "blivit", "då", "deras", "de", "den", "dess",
    "dessa", "det", "detta", "dig", "din", "dina", "dit", "ditt", "du", "där", "efter", "ej",
    "eller", "en", "er", "era", "ert", "ett", "från", "för", "ha", "hade", "han", "hans", "har",
    "hem", "hennes", "henne", "hon", "honom", "hur", "i", "icke", "ingen", "inom", "inte", "jag",
    "ju", "kan", "kom", "kunde", "men", "med", "mellan", "mig", "min", "mina", "mitt", "mot",
    "mycket", "möjliga", "när", "ni", "nu", "något", "någon", "några", "oss", "och", "om", "på",
    "redan", "samma", "se", "sedan", "ser", "sig", "sin", "sina", "sitta", "sist", "sitt", "ska",
    "ske", "skulle", "så", "sådan", "sådana", "sådant", "sätta", "till", "ty", "under", "upp",
    "ut", "utan", "utom", "var", "vara", "vare", "vars", "vart", "varför", "varje", "vem", "vi",
    "vid", "vilka", "vilkas", "vilken", "vilket", "vår", "våra", "vårt", "vad", "var", "över",
    "är", "än",
];

/// Turkish stopwords (PostgreSQL `turkish.stop`).
static STOPWORDS_TR: &[&str] = &[
    "acaba",
    "altı",
    "altmış",
    "ama",
    "aslında",
    "az",
    "bazı",
    "belki",
    "biri",
    "birkaç",
    "birşey",
    "biz",
    "bu",
    "çok",
    "çünkü",
    "da",
    "daha",
    "de",
    "değil",
    "diye",
    "dört",
    "eğer",
    "elli",
    "en",
    "gibi",
    "hem",
    "hep",
    "hepsi",
    "her",
    "hiç",
    "için",
    "iki",
    "ile",
    "ise",
    "işte",
    "kadar",
    "karşı",
    "katrilyon",
    "kez",
    "ki",
    "kim",
    "milyar",
    "milyon",
    "mi",
    "mı",
    "mu",
    "mü",
    "nasıl",
    "ne",
    "neden",
    "nerede",
    "nereye",
    "niye",
    "niçin",
    "o",
    "olan",
    "olarak",
    "oldu",
    "olduğu",
    "olmak",
    "olması",
    "on",
    "onlar",
    "onların",
    "onlara",
    "onlarda",
    "onun",
    "otuz",
    "oysa",
    "öyle",
    "pek",
    "rağmen",
    "sadece",
    "sanki",
    "sekiz",
    "seksen",
    "sen",
    "siz",
    "şey",
    "şimdi",
    "şu",
    "tüm",
    "trilyon",
    "var",
    "ve",
    "veya",
    "ya",
    "yani",
    "yedi",
    "yirmi",
    "yok",
    "zaten",
    "bir",
    "ben",
];

/// Greek stop words matching PostgreSQL's `greek.stop`.
static STOPWORDS_EL: &[&str] = &[
    "αι",
    "αλλα",
    "αν",
    "αντι",
    "απο",
    "αρα",
    "αυτα",
    "αυτες",
    "αυτη",
    "αυτο",
    "αυτοι",
    "αυτος",
    "αυτους",
    "αφου",
    "γι",
    "για",
    "γιατι",
    "γιατί",
    "γιοτι",
    "γιωτι",
    "γοτι",
    "διοτι",
    "διότι",
    "εαν",
    "ειμαι",
    "ειναι",
    "ειστε",
    "εκει",
    "εκεινα",
    "εκεινες",
    "εκεινη",
    "εκεινο",
    "εκεινοι",
    "εκεινος",
    "εκεινους",
    "εν",
    "ενω",
    "εντος",
    "εξ",
    "εξω",
    "επι",
    "εως",
    "η",
    "ηταν",
    "θα",
    "ι",
    "ιδια",
    "ιδιο",
    "ιδιοι",
    "ιδιος",
    "ιδιους",
    "ιδιων",
    "ιδιες",
    "ιδια",
    "ιι",
    "ιν",
    "ινα",
    "κ",
    "κι",
    "κα",
    "καθε",
    "και",
    "κακ",
    "καλα",
    "καν",
    "κατα",
    "κατι",
    "κατω",
    "κε",
    "κει",
    "κεν",
    "κι",
    "κιολας",
    "κοντα",
    "κτλ",
    "μα",
    "μαζι",
    "μακρια",
    "μαλιστα",
    "μαλλον",
    "με",
    "μεν",
    "μεσα",
    "μετα",
    "μη",
    "μην",
    "μια",
    "μολονοτι",
    "μου",
    "μπρος",
    "ναι",
    "νε",
    "ντε",
    "ξανα",
    "ο",
    "οι",
    "ολα",
    "ολες",
    "ολη",
    "ολο",
    "ολοι",
    "ολος",
    "ολους",
    "ολων",
    "οπου",
    "οπωσδηποτε",
    "οπως",
    "οσα",
    "οσο",
    "οταν",
    "οτι",
    "ου",
    "παντοτε",
    "παντα",
    "παρα",
    "περι",
    "πια",
    "πιο",
    "πλαι",
    "ποια",
    "ποιες",
    "ποιοι",
    "ποιον",
    "ποιος",
    "ποιους",
    "ποιων",
    "που",
    "πρεπει",
    "πριν",
    "προ",
    "προς",
    "πως",
    "σαν",
    "σας",
    "σε",
    "στα",
    "στη",
    "στην",
    "στης",
    "στο",
    "στον",
    "στους",
    "στων",
    "συ",
    "συγκεκριμενα",
    "συν",
    "συνεπως",
    "τα",
    "ταδε",
    "τελικα",
    "τελικως",
    "τες",
    "τι",
    "τιποτα",
    "τιποτε",
    "τιποτ",
    "τοι",
    "τοιουτος",
    "τοιουτοτροπως",
    "τοιουτωτροπως",
    "τοιουτωτροπων",
    "τοιουτωτροπωσ",
    "τοιουτωτρόπως",
    "τοιουτωτρόπον",
    "τοιουτωτρόπoν",
    "τοιουτοτρόπως",
    "τοιουτοτρόπoς",
    "τοιουτοτρόπoν",
    "τοιουτοτρόπον",
    "τοτε",
    "του",
    "τουλαχιστον",
    "τους",
    "τουτα",
    "τουτεστιν",
    "τουτες",
    "τουτη",
    "τουτο",
    "τουτοι",
    "τουτοις",
    "τουτον",
    "τουτος",
    "τουτους",
    "τουτων",
    "τρεις",
    "τρια",
    "τριγυρω",
    "τριγύρω",
    "τωρα",
    "υπ",
    "υπαρχει",
    "υπαρχουν",
    "υπο",
    "υποψιν",
    "ωσοτου",
    "ωσπου",
    "ωσοτου",
    "ωστε",
    "ωστοσο",
    "αλλ",
    "αλλος",
    "αλλοιως",
];

// ---------------------------------------------------------------------------
// English stop words and the Porter stemmer.
// ---------------------------------------------------------------------------

/// The snowball English stop-word list (PostgreSQL's `english.stop`).
static STOP_WORDS: [&str; 127] = [
    "i",
    "me",
    "my",
    "myself",
    "we",
    "our",
    "ours",
    "ourselves",
    "you",
    "your",
    "yours",
    "yourself",
    "yourselves",
    "he",
    "him",
    "his",
    "himself",
    "she",
    "her",
    "hers",
    "herself",
    "it",
    "its",
    "itself",
    "they",
    "them",
    "their",
    "theirs",
    "themselves",
    "what",
    "which",
    "who",
    "whom",
    "this",
    "that",
    "these",
    "those",
    "am",
    "is",
    "are",
    "was",
    "were",
    "be",
    "been",
    "being",
    "have",
    "has",
    "had",
    "having",
    "do",
    "does",
    "did",
    "doing",
    "a",
    "an",
    "the",
    "and",
    "but",
    "if",
    "or",
    "because",
    "as",
    "until",
    "while",
    "of",
    "at",
    "by",
    "for",
    "with",
    "about",
    "against",
    "between",
    "into",
    "through",
    "during",
    "before",
    "after",
    "above",
    "below",
    "to",
    "from",
    "up",
    "down",
    "in",
    "out",
    "on",
    "off",
    "over",
    "under",
    "again",
    "further",
    "then",
    "once",
    "here",
    "there",
    "when",
    "where",
    "why",
    "how",
    "all",
    "any",
    "both",
    "each",
    "few",
    "more",
    "most",
    "other",
    "some",
    "such",
    "no",
    "nor",
    "not",
    "only",
    "own",
    "same",
    "so",
    "than",
    "too",
    "very",
    "s",
    "t",
    "can",
    "will",
    "just",
    "don",
    "should",
    "now",
];

/// Is `w[i]` a consonant under Porter's definition (`y` is a consonant at the
/// start of the word or after a vowel)?
fn is_cons(w: &[u8], i: usize) -> bool {
    let mut start = i;
    while start > 0 && w[start] == b'y' {
        start -= 1;
    }
    let base = !matches!(w[start], b'a' | b'e' | b'i' | b'o' | b'u');
    // Each following `y` flips: it is a consonant only after a vowel.
    base == (i - start).is_multiple_of(2)
}

/// Porter's measure *m* of the stem `w[..j]`.
fn measure(w: &[u8], j: usize) -> usize {
    let mut n = 0;
    let mut i = 0;
    while i < j && is_cons(w, i) {
        i += 1;
    }
    loop {
        while i < j && !is_cons(w, i) {
            i += 1;
        }
        if i >= j {
            return n;
        }
        while i < j && is_cons(w, i) {
            i += 1;
        }
        n += 1;
        if i >= j {
            return n;
        }
    }
}

fn has_vowel(w: &[u8], j: usize) -> bool {
    (0..j).any(|i| !is_cons(w, i))
}

fn ends_double_cons(w: &[u8]) -> bool {
    let j = w.len();
    j >= 2 && w[j - 1] == w[j - 2] && is_cons(w, j - 1)
}

fn ends_cvc(w: &[u8], j: usize) -> bool {
    if j == 2 {
        return !is_cons(w, 0) && is_cons(w, 1);
    }
    j >= 3
        && is_cons(w, j - 3)
        && !is_cons(w, j - 2)
        && is_cons(w, j - 1)
        && !matches!(w[j - 1], b'w' | b'x' | b'y')
}

fn ends(w: &[u8], suffix: &str) -> bool {
    w.len() > suffix.len() && w.ends_with(suffix.as_bytes())
}

fn apply_rules(w: &mut Vec<u8>, rules: &[(&str, &str)], min_m: usize) {
    for (suffix, replacement) in rules {
        if ends(w, suffix) {
            let j = w.len() - suffix.len();
            if measure(w, j) > min_m {
                w.truncate(j);
                w.extend_from_slice(replacement.as_bytes());
            }
            return;
        }
    }
}

/// The classic Porter (1980) stemming algorithm with snowball-english
/// alignments so common words stem the way PostgreSQL's `english_stem`
/// dictionary does.
pub fn porter_stem(word: &str) -> String {
    if !word.is_ascii() {
        return word.into();
    }
    match word {
        "skis" => return "ski".into(),
        "skies" => return "sky".into(),
        "dying" => return "die".into(),
        "lying" => return "lie".into(),
        "tying" => return "tie".into(),
        "idly" => return "idl".into(),
        "gently" => return "gentl".into(),
        "ugly" => return "ugli".into(),
        "early" => return "earli".into(),
        "only" => return "onli".into(),
        "singly" => return "singl".into(),
        "sky" | "news" | "howe" | "atlas" | "cosmos" | "bias" | "andes" => return word.into(),
        _ => {}
    }
    let mut w = word.as_bytes().to_vec();
    if w.len() <= 2 {
        return word.into();
    }

    // Step 1a: plurals.
    if ends(&w, "sses") {
        w.truncate(w.len() - 2);
    } else if ends(&w, "ies") || ends(&w, "ied") {
        let stem = w.len() - 3;
        w.truncate(stem);
        w.push(b'i');
        if stem <= 1 {
            w.push(b'e');
        }
    } else if ends(&w, "ss") {
        // Unchanged.
    } else if w.last() == Some(&b's') && (0..w.len().saturating_sub(2)).any(|i| !is_cons(&w, i)) {
        w.truncate(w.len() - 1);
    }

    // Step 1b: -eed / -ed / -ing.
    if ends(&w, "eed") {
        if measure(&w, w.len() - 3) > 0 {
            w.truncate(w.len() - 1);
        }
    } else {
        let removed = if ends(&w, "ed") && has_vowel(&w, w.len() - 2) {
            w.truncate(w.len() - 2);
            true
        } else if ends(&w, "ing") && has_vowel(&w, w.len() - 3) {
            w.truncate(w.len() - 3);
            true
        } else {
            false
        };
        if removed {
            if ends(&w, "at") || ends(&w, "bl") || ends(&w, "iz") {
                w.push(b'e');
            } else if ends_double_cons(&w) && !matches!(w[w.len() - 1], b'l' | b's' | b'z') {
                w.truncate(w.len() - 1);
            } else if measure(&w, w.len()) == 1 && ends_cvc(&w, w.len()) {
                w.push(b'e');
            }
        }
    }

    // Step 1c: y -> i, snowball's condition (after a non-initial consonant).
    if w.last() == Some(&b'y') {
        let j = w.len() - 1;
        if j >= 2 && is_cons(&w, j - 1) {
            w[j] = b'i';
        }
    }

    // Step 2 (m > 0), longest suffix first.
    apply_rules(
        &mut w,
        &[
            ("ational", "ate"),
            ("ization", "ize"),
            ("iveness", "ive"),
            ("fulness", "ful"),
            ("ousness", "ous"),
            ("biliti", "ble"),
            ("tional", "tion"),
            ("ation", "ate"),
            ("alism", "al"),
            ("aliti", "al"),
            ("iviti", "ive"),
            ("entli", "ent"),
            ("ousli", "ous"),
            ("enci", "ence"),
            ("anci", "ance"),
            ("izer", "ize"),
            ("abli", "able"),
            ("alli", "al"),
            ("ator", "ate"),
            ("logi", "log"),
            ("eli", "e"),
            ("bli", "ble"),
        ],
        0,
    );

    // Step 3 (m > 0).
    apply_rules(
        &mut w,
        &[
            ("icate", "ic"),
            ("ative", ""),
            ("alize", "al"),
            ("iciti", "ic"),
            ("ical", "ic"),
            ("ness", ""),
            ("ful", ""),
        ],
        0,
    );

    // Step 4 (m > 1): bare suffix removal; -ion only after s/t.
    for suffix in [
        "ement", "ance", "ence", "able", "ible", "ment", "ant", "ent", "ion", "ism", "ate", "iti",
        "ous", "ive", "ize", "al", "er", "ic", "ou",
    ] {
        if ends(&w, suffix) {
            let j = w.len() - suffix.len();
            let ion_ok = suffix != "ion" || (j > 0 && matches!(w[j - 1], b's' | b't'));
            if measure(&w, j) > 1 && ion_ok {
                w.truncate(j);
            }
            break;
        }
    }

    // Step 5a: final -e.
    if w.last() == Some(&b'e') {
        let j = w.len() - 1;
        let m = measure(&w, j);
        if m > 1 || (m == 1 && !ends_cvc(&w, j)) {
            w.truncate(j);
        }
    }
    // Step 5b: -ll -> -l when m > 1.
    if measure(&w, w.len()) > 1 && ends_double_cons(&w) && w[w.len() - 1] == b'l' {
        w.truncate(w.len() - 1);
    }

    String::from_utf8(w).expect("porter stemmer operates on ASCII")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode_boundaries_and_porter_safety() {
        let text = "hello\u{00a0}world\u{3000}‘cafe\u{301}’";
        let spans = super::scan_spans(text);
        let words: Vec<_> = spans.iter().map(|s| &text[s.start..s.end]).collect();
        assert_eq!(words, ["hello", "world", "cafe\u{301}"]);
        assert_eq!(super::porter_stem("a\u{0fff}ing"), "a\u{0fff}ing");
        assert!(!super::porter_stem(&format!("a{}ing", "y".repeat(10000))).is_empty());
    }

    #[test]
    fn porter_stems_pg_documented_examples() {
        for (word, stem) in [
            ("rats", "rat"),
            ("stars", "star"),
            ("jumping", "jump"),
            ("jumps", "jump"),
            ("jumped", "jump"),
            ("ate", "ate"),
            ("cats", "cat"),
            ("sat", "sat"),
            ("mats", "mat"),
        ] {
            assert_eq!(porter_stem(word), stem, "{word}");
        }
    }

    #[test]
    fn porter_stems_suffix_classes() {
        for (word, stem) in [
            ("relational", "relat"),
            ("operation", "oper"),
            ("organization", "organ"),
            ("generalizations", "gener"),
            ("conditional", "condit"),
            ("rational", "ration"),
            ("hopefulness", "hope"),
            ("callousness", "callous"),
            ("caresses", "caress"),
            ("ponies", "poni"),
            ("ties", "tie"),
            ("connection", "connect"),
            ("happiness", "happi"),
            ("controlling", "control"),
            ("agreed", "agre"),
            ("plastered", "plaster"),
            ("motoring", "motor"),
            ("hoping", "hope"),
            ("sky", "sky"),
            ("news", "news"),
            ("play", "play"),
            ("cry", "cri"),
        ] {
            assert_eq!(porter_stem(word), stem, "{word}");
        }
    }

    #[test]
    fn tokenizer_handles_hword() {
        let tokens = tokenize("state-of-the-art solution");
        let has = |t: &str, k: TokenKind, p: u16| {
            tokens
                .iter()
                .any(|x| x.text == t && x.kind == k && x.pos == p)
        };
        assert!(has("state-of-the-art", TokenKind::HWord, 1));
        assert!(has("state", TokenKind::HWordPart, 1));
        assert!(has("art", TokenKind::HWordPart, 1));
        assert!(has("solution", TokenKind::AsciiWord, 2));
    }

    #[test]
    fn tokenizer_reports_byte_offsets() {
        let text = "Zoë's state-of-the-art: http://x.io/a 3.14";
        for t in tokenize(text) {
            let src = &text[t.start..t.end];
            assert_eq!(src.to_lowercase(), t.text.to_lowercase(), "{t:?}");
        }
    }

    #[test]
    fn tokenizer_handles_email_and_url() {
        let tokens = tokenize("contact user@example.com or http://example.com/path");
        assert!(
            tokens
                .iter()
                .any(|t| t.text == "user@example.com" && t.kind == TokenKind::Email)
        );
        assert!(
            tokens
                .iter()
                .any(|t| t.text == "http://example.com/path" && t.kind == TokenKind::Url)
        );
    }

    #[test]
    fn tokenizer_handles_numbers() {
        let tokens = tokenize("version 3.14 or 42");
        assert!(
            tokens
                .iter()
                .any(|t| t.text == "3.14" && t.kind == TokenKind::Float)
        );
        assert!(
            tokens
                .iter()
                .any(|t| t.text == "42" && t.kind == TokenKind::Integer)
        );
    }

    #[test]
    fn resolve_config_names() {
        assert_eq!(resolve_config("pg_catalog.English"), Ok(TsConfig::English));
        assert_eq!(
            resolve_config("Klingon"),
            Err(UnknownConfig("klingon".to_string()))
        );
        for c in TsConfig::ALL {
            assert_eq!(resolve_config(c.name()), Ok(c));
        }
    }

    #[test]
    fn lexemes_merge_positions() {
        let v = lexemes(
            TsConfig::English,
            "a fat cat sat on a mat - it ate a fat rats",
        );
        let words: Vec<&str> = v.iter().map(|(w, _)| w.as_str()).collect();
        assert_eq!(words, ["ate", "cat", "fat", "mat", "rat", "sat"]);
        assert_eq!(v[2].1, vec![2, 11]);
    }
}
