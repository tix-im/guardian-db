//! The shared analyzer as a tantivy [`Tokenizer`].
//!
//! Index fields are registered with this tokenizer (name from
//! [`tokenizer_name`]) so tantivy features that re-tokenize stored text —
//! chiefly `SnippetGenerator` for native-store snippets — see exactly the
//! lexemes the index holds, with byte offsets into the source text.
//!
//! Documents are always *indexed* pre-tokenized from [`super::FtsDoc`]
//! (one token per unique `(lexeme, position)`), never by running this
//! tokenizer over raw text: the analyzer can emit the same lexeme twice at
//! one position (an hword compound and its part normalizing alike), which
//! would skew term frequencies away from the `tsvector` model.

use crate::text::analyzer::{self, TsConfig};
use tantivy::tokenizer::{Token, TokenStream, Tokenizer};

/// The tokenizer registry name for a configuration.
pub fn tokenizer_name(config: TsConfig) -> String {
    format!("guardian_{}", config.name())
}

/// Analyzer-backed tokenizer: tokens are normalized lexemes with 1-based
/// positions (as `usize`) and source byte offsets.
#[derive(Debug, Clone, Copy)]
pub struct AnalyzerTokenizer {
    config: TsConfig,
}

impl AnalyzerTokenizer {
    pub fn new(config: TsConfig) -> Self {
        AnalyzerTokenizer { config }
    }
}

/// Token stream over a pre-analyzed token list.
pub struct AnalyzerTokenStream {
    tokens: Vec<Token>,
    next: usize,
}

impl Tokenizer for AnalyzerTokenizer {
    type TokenStream<'a> = AnalyzerTokenStream;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> Self::TokenStream<'a> {
        let tokens = analyzer::analyze(self.config, text)
            .into_iter()
            .map(|t| Token {
                offset_from: t.start,
                offset_to: t.end,
                position: usize::from(t.pos),
                text: t.lexeme,
                position_length: 1,
            })
            .collect();
        AnalyzerTokenStream { tokens, next: 0 }
    }
}

impl TokenStream for AnalyzerTokenStream {
    fn advance(&mut self) -> bool {
        if self.next < self.tokens.len() {
            self.next += 1;
            true
        } else {
            false
        }
    }

    fn token(&self) -> &Token {
        &self.tokens[self.next - 1]
    }

    fn token_mut(&mut self) -> &mut Token {
        &mut self.tokens[self.next - 1]
    }
}
