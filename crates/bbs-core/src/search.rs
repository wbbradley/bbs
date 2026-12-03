//! Bounded literal message search and excerpts. Unicode matching returns byte
//! ranges in the original text, so excerpts never need reconstructed prose.

use crate::db::{self, FeedFilter, MessageView};
use anyhow::{Result, bail};
use regex::{Regex, RegexBuilder};
use rusqlite::Connection;
use std::ops::Range;

pub const DEFAULT_LIMIT: u32 = 20;
pub const MAX_LIMIT: u32 = 100;
pub const TEXT_BUDGET: usize = 32 * 1024;
pub const MAX_QUERY_BYTES: usize = 4096;
const SCAN_BATCH: u32 = 64;

/// Every whitespace-separated term must occur in the text. A term starting
/// with a letter or digit must start a word: at the text's start, after a
/// character that is neither, or at a capital that follows lowercase or
/// begins a word after an acronym (the R and B of "PRReviewBot"); one starting
/// otherwise ("#12", ".rs") may occur anywhere.
pub struct Matcher(Vec<Term>);
struct Term {
    regex: Regex,
    word_start: bool,
}
impl Matcher {
    pub fn new(query: &str, case_sensitive: bool) -> Result<Self> {
        if query.is_empty() || query.len() > MAX_QUERY_BYTES {
            bail!("search query must be 1 to {MAX_QUERY_BYTES} UTF-8 bytes");
        }
        let terms = query
            .split_whitespace()
            .map(|term| {
                // Escaping is unconditional: regex syntax is never part of the API.
                Ok(Term {
                    regex: RegexBuilder::new(&regex::escape(term))
                        .case_insensitive(!case_sensitive)
                        .build()?,
                    word_start: term.starts_with(char::is_alphanumeric),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        if terms.is_empty() {
            bail!("search query must contain a term, not only whitespace");
        }
        Ok(Self(terms))
    }
    /// The earliest term's first match, when every term matches.
    fn find(&self, body: &str) -> Option<Range<usize>> {
        let mut first: Option<Range<usize>> = None;
        for term in &self.0 {
            let found = term.find(body)?;
            if first.as_ref().is_none_or(|f| found.start < f.start) {
                first = Some(found);
            }
        }
        first
    }
}
impl Term {
    fn find(&self, body: &str) -> Option<Range<usize>> {
        let mut at = 0;
        while let Some(m) = self.regex.find_at(body, at) {
            if !self.word_start || starts_word(body, m.start()) {
                return Some(m.range());
            }
            // Try again one character on: a later match may start a word.
            at = m.start() + body[m.start()..].chars().next().map_or(1, char::len_utf8);
        }
        None
    }
}

/// Whether a word starts at byte `at` of `text`.
fn starts_word(text: &str, at: usize) -> bool {
    let Some(before) = text[..at].chars().next_back() else {
        return true;
    };
    let mut rest = text[at..].chars();
    let here = rest.next().is_some_and(char::is_uppercase);
    !before.is_alphanumeric()
        || (before.is_lowercase() && here)
        // An acronym's end: the R of "PRReview".
        || (before.is_uppercase() && here && rest.next().is_some_and(char::is_lowercase))
}

pub struct Hit {
    pub message: MessageView,
    pub original_body_bytes: usize,
    pub body_offset_bytes: usize,
    pub matched: Range<usize>,
}

/// Scan bounded batches in descending id order, retaining only the output
/// budget plus one candidate batch. Matching happens before the result limit.
pub fn messages(
    conn: &Connection,
    matcher: &Matcher,
    limit: usize,
    filter: &mut FeedFilter<'_>,
) -> Result<(Vec<Hit>, bool)> {
    let mut hits = Vec::new();
    let mut remaining = TEXT_BUDGET;
    loop {
        let batch = db::feed_messages(conn, SCAN_BATCH, filter)?;
        let count = batch.len();
        for mut message in batch.into_iter().rev() {
            filter.before_id = Some(message.id);
            let Some(matched) = matcher.find(&message.body) else {
                continue;
            };
            if hits.len() == limit || (!hits.is_empty() && message.body.len() > remaining) {
                return Ok((hits, true));
            }
            let original_body_bytes = message.body.len();
            let mut body_offset_bytes = 0;
            if original_body_bytes > remaining {
                // This is the first result. Keep a match-centered piece of
                // the oversized body, aligned to original UTF-8 boundaries.
                let context = (remaining - matched.len()) / 2;
                let mut start = matched
                    .start
                    .saturating_sub(context)
                    .min(original_body_bytes.saturating_sub(remaining));
                while !message.body.is_char_boundary(start) {
                    start += 1;
                }
                let mut end = (start + remaining).min(original_body_bytes);
                while !message.body.is_char_boundary(end) {
                    end -= 1;
                }
                body_offset_bytes = start;
                message.body = message.body[start..end].to_owned();
            }
            remaining -= message.body.len();
            hits.push(Hit {
                message,
                original_body_bytes,
                body_offset_bytes,
                matched,
            });
        }
        if count < SCAN_BATCH as usize {
            return Ok((hits, false));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn literal_terms_preserve_unicode_offsets() {
        let m = Matcher::new("Σ", false).unwrap();
        for body in ["-σ", "-ς", "-Σ"] {
            assert_eq!(m.find(body), Some(1..3));
        }
        // A newline separates terms; each is literal.
        let m = Matcher::new("[a.*]_%\n\\", false).unwrap();
        assert_eq!(m.find("x\\ x[a.*]_%y"), Some(1..2));
        assert!(m.find("x[a.*]_%y").is_none(), "every term");
        assert!(m.find("anything").is_none());
        assert!(Matcher::new(" \n", false).is_err(), "no term");
        assert!(Matcher::new("cafe", false).unwrap().find("café").is_none());
        assert!(Matcher::new("É", true).unwrap().find("é").is_none());
        assert!(Matcher::new("x", false).unwrap().find("").is_none());
    }

    #[test]
    fn every_term_must_match_at_a_word_start() {
        let m = Matcher::new("dog  cat", false).unwrap();
        // The earliest term's match is reported.
        assert_eq!(m.find("a cat and a dog"), Some(2..5));
        assert!(m.find("a dog alone").is_none(), "every term");
        assert!(m.find("dog communicates").is_none(), "inside a word");
        assert_eq!(m.find("dogma, catalog"), Some(0..3), "word prefixes");
        // Words start after punctuation, digits' neighbours aside, and at
        // lowercase-to-uppercase changes.
        let m = Matcher::new("factory bot", false).unwrap();
        assert_eq!(m.find("kernel_factory ReviewBot"), Some(7..14));
        assert!(
            Matcher::new("eview", false)
                .unwrap()
                .find("PRReviewBot")
                .is_none()
        );
        assert_eq!(
            Matcher::new("review", false).unwrap().find("PRReviewBot"),
            Some(2..8)
        );
        assert!(Matcher::new("x2", false).unwrap().find("ax2").is_none());
        // A later match can start a word when an earlier one does not.
        assert_eq!(
            Matcher::new("cat", false).unwrap().find("locate cat"),
            Some(7..10)
        );
        // A term starting with punctuation may occur anywhere.
        assert_eq!(
            Matcher::new(".rs #12", false).unwrap().find("lib.rs PR#12"),
            Some(3..6)
        );
        // Case and Unicode as before; accents remain significant.
        assert_eq!(
            Matcher::new("équipe", false).unwrap().find("**ÉQUIPE**"),
            Some(2..9)
        );
        assert!(Matcher::new("Cat", true).unwrap().find("a cat").is_none());
    }
}
