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
/// The most three-character pieces one search asks the index for. Fewer pieces
/// still list every match, only more candidates.
const MAX_PIECES: usize = 64;

/// Every whitespace-separated term must occur somewhere in the text.
pub struct Matcher {
    terms: Vec<Regex>,
    /// The index query listing every message that can match, when there is one.
    index: Option<String>,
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
                Ok(RegexBuilder::new(&regex::escape(term))
                    .case_insensitive(!case_sensitive)
                    .build()?)
            })
            .collect::<Result<Vec<_>>>()?;
        if terms.is_empty() {
            bail!("search query must contain a term, not only whitespace");
        }
        Ok(Self {
            terms,
            index: index_query(query),
        })
    }
    /// Find's matcher (D131): every one of `terms` must match, each escaped
    /// and ignoring case as [`Matcher::new`]'s are. Use [`Matcher::find_all`].
    pub fn all_of(terms: &[String]) -> Result<Self> {
        let res = terms
            .iter()
            .map(|term| {
                Ok(RegexBuilder::new(&regex::escape(term))
                    .case_insensitive(true)
                    .build()?)
            })
            .collect::<Result<Vec<_>>>()?;
        if res.is_empty() {
            bail!("give at least one term");
        }
        Ok(Self {
            terms: res,
            index: None,
        })
    }

    /// For [`Matcher::all_of`]: when every term occurs in `text`, the
    /// indexes of all terms and the earliest match; None when any is missing.
    pub fn find_all(&self, text: &str) -> Option<(Vec<u32>, Range<usize>)> {
        let first = self.find(text)?;
        Some(((0..self.terms.len() as u32).collect(), first))
    }

    /// Whether every term occurs in `text`.
    pub fn matches(&self, text: &str) -> bool {
        self.find(text).is_some()
    }

    /// The earliest term's first match, when every term matches.
    fn find(&self, body: &str) -> Option<Range<usize>> {
        let mut first: Option<Range<usize>> = None;
        for term in &self.terms {
            let found = term.find(body)?.range();
            if first.as_ref().is_none_or(|f| found.start < f.start) {
                first = Some(found);
            }
        }
        first
    }
}

/// The index query for `query`: every three-character piece of every term,
/// split by code point as typed, since the index folds case itself. Each piece
/// is a quoted string, so no term is ever read as query syntax. None when a
/// term is shorter than three characters, which the index cannot narrow.
fn index_query(query: &str) -> Option<String> {
    let mut pieces = Vec::new();
    for term in query.split_whitespace() {
        let chars: Vec<char> = term.chars().collect();
        if chars.len() < 3 {
            return None;
        }
        for piece in chars.windows(3) {
            let piece: String = piece.iter().collect();
            let quoted = format!("\"{}\"", piece.replace('"', "\"\""));
            if !pieces.contains(&quoted) {
                pieces.push(quoted);
            }
        }
    }
    pieces.truncate(MAX_PIECES);
    Some(pieces.join(" AND "))
}

pub struct Hit {
    pub message: MessageView,
    pub original_body_bytes: usize,
    pub body_offset_bytes: usize,
    pub matched: Range<usize>,
}

/// Scan bounded batches in descending id order, retaining only the output
/// budget plus one candidate batch. With an index query, each batch is the
/// index's next candidates that pass the filter; otherwise it is the filter's
/// next messages. Matching happens before the result limit, on bodies alone:
/// only hits get the feed's full view.
pub fn messages(
    conn: &Connection,
    matcher: &Matcher,
    limit: usize,
    filter: &mut FeedFilter<'_>,
) -> Result<(Vec<Hit>, bool)> {
    let mut hits = Vec::new();
    let mut remaining = TEXT_BUDGET;
    loop {
        let (ids, walked) = match &matcher.index {
            Some(query) => {
                let before = filter.before_id.unwrap_or(i64::MAX);
                let candidates = db::search_candidates(conn, query, before, SCAN_BATCH)?;
                let walked = (candidates.len(), candidates.last().copied());
                let ids = if candidates.is_empty() {
                    Vec::new()
                } else {
                    filter.ids = Some(candidates);
                    let ids = db::page_ids(conn, SCAN_BATCH, filter);
                    filter.ids = None;
                    ids?
                };
                (ids, walked)
            }
            None => {
                let ids = db::page_ids(conn, SCAN_BATCH, filter)?;
                let walked = (ids.len(), ids.last().copied());
                (ids, walked)
            }
        };
        let mut bodies = db::message_bodies(conn, &ids)?;
        bodies.sort_unstable_by_key(|&(id, _)| std::cmp::Reverse(id));
        let matched: Vec<(i64, Range<usize>)> = bodies
            .iter()
            .filter_map(|(id, body)| matcher.find(body).map(|m| (*id, m)))
            .collect();
        let mut views: std::collections::HashMap<i64, MessageView> =
            db::feed_views(conn, matched.iter().map(|(id, _)| *id).collect())?
                .into_iter()
                .map(|v| (v.id, v))
                .collect();
        let mut matched = matched.into_iter().peekable();
        for (id, _) in &bodies {
            let Some((_, matched)) = matched.next_if(|(m, _)| m == id) else {
                continue;
            };
            let Some(mut message) = views.remove(id) else {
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
        let (count, oldest) = walked;
        if count < SCAN_BATCH as usize {
            return Ok((hits, false));
        }
        filter.before_id = oldest;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn literal_terms_preserve_unicode_offsets() {
        let m = Matcher::new("Σ", false).unwrap();
        for body in ["xσ", "xς", "xΣ"] {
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
    fn index_queries_are_quoted_pieces_of_every_term() {
        assert_eq!(
            index_query("dog  CATS").as_deref(),
            Some(r#""dog" AND "CAT" AND "ATS""#)
        );
        assert_eq!(
            index_query(r#"a"b*"#).as_deref(),
            Some(r#""a""b" AND """b*""#)
        );
        assert_eq!(
            index_query("İst").as_deref(),
            Some(r#""İst""#),
            "pieces by code point"
        );
        assert_eq!(
            index_query("aaaa aaa").as_deref(),
            Some(r#""aaa""#),
            "once each"
        );
        assert_eq!(index_query("needle in"), None, "a short term scans");
        let long: String = ('\u{4e00}'..'\u{4f00}').collect();
        assert_eq!(
            index_query(&long).unwrap().matches(" AND ").count(),
            MAX_PIECES - 1
        );
    }

    #[test]
    fn every_term_must_match_somewhere() {
        let m = Matcher::new("dog  cat", false).unwrap();
        // The earliest term's match is reported.
        assert_eq!(m.find("a cat and a dog"), Some(2..5));
        assert!(m.find("a dog alone").is_none(), "every term");
        // Terms are substrings, inside words too.
        assert_eq!(m.find("hotdog communicates"), Some(3..6));
        assert!(Matcher::new("Cat", true).unwrap().find("a cat").is_none());
    }
}
