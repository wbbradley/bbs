//! D130 find: BBS's answer to typed find queries from other namespaces,
//! arriving through the Hub integration. Hits are records of three types:
//! `bbs.message` (every ordinary message, as `bbs search` scans them),
//! `bbs.blocker` (board-wide) and `bbs.status` (each active agent's current
//! status). Tool activity is never searched.
//!
//! A search runs in short steps ([`Search::step`]), each one batch per
//! source on the shared connection, so the caller can release the database
//! lock between steps and stop at a deadline with a page token. The bounds
//! are Hub's (`internal/find`): a result fits `max_text_bytes`, counting
//! every field, with room kept for the page token; the first hit's excerpt
//! is shortened, then dropped, before it goes alone past the cap.

use std::collections::VecDeque;
use std::ops::Range;

use anyhow::Result;
use chrono::{DateTime, Duration, Utc};
use prost::Message as _;
use rusqlite::{Connection, OptionalExtension, Row, params};
use sha2::{Digest, Sha256};

use crate::db::validate_namespace;
use crate::entity::{valid_entity_id, valid_id};
use crate::hub_proto::msgproto_v1 as mp;
use crate::search::Matcher;
use crate::service::fmt_time;

/// The capability BBS lists in its hello: it answers find frames.
pub const CAPABILITY: &str = "find.v1";

// Bounds from D130, as Hub's internal/find has them.
pub const MAX_TERMS: usize = 16;
pub const MAX_TERM_BYTES: usize = 256;
pub const MAX_PARTICIPANTS: usize = 16;
pub const DEFAULT_PAGE_SIZE: usize = 10;
pub const MAX_PAGE_SIZE: u32 = 50;
pub const MAX_TEXT_BYTES: usize = 8 << 10;
pub const MAX_TOKEN_BYTES: usize = 256;
pub const MAX_RECORD_CURSOR: usize = 128;
pub const MAX_EXCERPT_BYTES: usize = 400;
pub const MAX_NOTE_BYTES: usize = 128;
pub const MAX_LABEL_BYTES: usize = 64;
pub const MAX_DETAIL_BYTES: usize = 1024;

/// The default window: the 14 days before `until`.
const WINDOW_DAYS: i64 = 14;
/// Rows one source reads in one step.
const BATCH: i64 = 64;
/// Room a page keeps for its token: the bytes, tag and length.
const TOKEN_RESERVE: usize = MAX_TOKEN_BYTES + 3;

pub const MESSAGE_TYPE: &str = "bbs.message";
pub const BLOCKER_TYPE: &str = "bbs.blocker";
pub const STATUS_TYPE: &str = "bbs.status";

// Error codes an answer may carry.
pub const NOT_EXPOSED: &str = "find_not_exposed";
pub const INVALID_ARGUMENT: &str = "invalid_argument";
pub const INVALID_CURSOR: &str = "invalid_cursor";
pub const NAMESPACE_UNKNOWN: &str = "namespace_unknown";
pub const STORAGE_UNAVAILABLE: &str = "storage_unavailable";

/// A failed search: an error code and a detail for the result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub code: &'static str,
    pub detail: String,
}

fn fail(code: &'static str, detail: impl Into<String>) -> Failure {
    Failure {
        code,
        detail: detail.into(),
    }
}

pub fn page_size(n: u32) -> usize {
    if n == 0 {
        DEFAULT_PAGE_SIZE
    } else {
        n as usize
    }
}

pub fn text_bytes(n: u32) -> usize {
    if n == 0 { MAX_TEXT_BYTES } else { n as usize }
}

fn valid_ref(e: &Option<mp::EntityRef>) -> bool {
    e.as_ref()
        .is_some_and(|e| validate_namespace(&e.namespace).is_ok() && valid_entity_id(&e.entity_id))
}

fn check_requester(r: &Option<mp::Requester>) -> Result<(), Failure> {
    let ok = r
        .as_ref()
        .is_some_and(|r| valid_ref(&r.entity) && r.run_id.as_deref().is_none_or(valid_id));
    if ok {
        Ok(())
    } else {
        Err(fail(
            INVALID_ARGUMENT,
            "the requester is missing or invalid",
        ))
    }
}

/// Check a find query's bounds, as Hub's `find.CheckQuery` does.
pub fn check_query(q: &mp::FindQuery) -> Result<(), Failure> {
    let bad = |d: &str| Err(fail(INVALID_ARGUMENT, d));
    if !valid_id(&q.query_id) || q.deadline_unix_micros <= 0 {
        return bad("query_id and deadline are required");
    }
    if q.page_size > MAX_PAGE_SIZE {
        return bad("page_size is at most 50");
    }
    if q.max_text_bytes as usize > MAX_TEXT_BYTES {
        return bad("max_text_bytes is at most 8192");
    }
    if q.terms.is_empty() || q.terms.len() > MAX_TERMS {
        return bad("give 1 to 16 terms");
    }
    if q.terms
        .iter()
        .any(|t| t.is_empty() || t.len() > MAX_TERM_BYTES)
    {
        return bad("each term is 1 to 256 bytes");
    }
    if q.participants.len() > MAX_PARTICIPANTS {
        return bad("at most 16 participants");
    }
    if q.participants.iter().any(|p| !valid_ref(&Some(p.clone()))) {
        return bad("a participant is not a valid entity");
    }
    if let (Some(s), Some(u)) = (q.since_unix_micros, q.until_unix_micros)
        && s >= u
    {
        return bad("since must be before until");
    }
    if q.page_token.len() > MAX_TOKEN_BYTES {
        return bad("page_token is at most 256 bytes");
    }
    check_requester(&q.requester)
}

/// Check a context query's bounds, as Hub's `find.CheckContextQuery` does.
pub fn check_context_query(q: &mp::FindContextQuery) -> Result<(), Failure> {
    let bad = |d: &str| Err(fail(INVALID_ARGUMENT, d));
    if !valid_id(&q.query_id) || q.deadline_unix_micros <= 0 {
        return bad("query_id and deadline are required");
    }
    if q.page_size > MAX_PAGE_SIZE {
        return bad("page_size is at most 50");
    }
    if q.max_text_bytes as usize > MAX_TEXT_BYTES {
        return bad("max_text_bytes is at most 8192");
    }
    if q.cursor.is_empty() || q.cursor.len() > MAX_TOKEN_BYTES {
        return bad("cursor is 1 to 256 bytes");
    }
    if mp::FindDirection::try_from(q.direction).is_err() {
        return bad("direction is unknown");
    }
    check_requester(&q.requester)
}

// ---- matching and excerpts ---------------------------------------------

/// Up to `max` bytes of `text` around the match at `at`, cut on character
/// boundaries, with a quarter of the room before the match.
pub fn excerpt(text: &str, at: usize, max: usize) -> Option<mp::FindExcerpt> {
    if max == 0 {
        return None;
    }
    let mut start = at.saturating_sub(max / 4);
    let mut end = (start + max).min(text.len());
    if end == text.len() {
        start = end.saturating_sub(max);
    }
    while start < end && !text.is_char_boundary(start) {
        start += 1;
    }
    while end > start && !text.is_char_boundary(end) {
        end -= 1;
    }
    Some(mp::FindExcerpt {
        text: text[start..end].to_string(),
        offset_bytes: start as u32,
        original_bytes: text.len() as u32,
    })
}

/// `s` cut to at most `max` bytes on a character boundary.
fn clip(s: &str, max: usize) -> String {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn participant(
    namespace: String,
    entity_id: String,
    label: &str,
    run: Option<String>,
) -> mp::FindParticipant {
    mp::FindParticipant {
        entity: Some(mp::EntityRef {
            namespace,
            entity_id,
        }),
        label: clip(label, MAX_LABEL_BYTES),
        run_id: run.filter(|r| !r.is_empty() && valid_id(r)),
    }
}

/// Whether participant `p` names `e` or an entity under it.
fn covers(p: &mp::EntityRef, e: &mp::EntityRef) -> bool {
    p.namespace == e.namespace
        && (p.entity_id == e.entity_id
            || e.entity_id
                .strip_prefix(&p.entity_id)
                .is_some_and(|rest| rest.starts_with('/')))
}

/// Whether a participants filter matches `r`: its author, recipient, group
/// (via) or a cc (D138).
fn involves(r: &mp::FindRecord, ps: &[mp::EntityRef]) -> bool {
    ps.is_empty()
        || [&r.author, &r.recipient, &r.via]
            .into_iter()
            .flatten()
            .chain(&r.cc)
            .any(|x| {
                x.entity
                    .as_ref()
                    .is_some_and(|e| ps.iter().any(|p| covers(p, e)))
            })
}

/// Fill a message record's cc (D138): the message's own, or a copy's
/// original cc, as `message_cc` keeps them.
fn fill_cc(conn: &Connection, f: &mut Found) -> Result<()> {
    if f.record.r#type != MESSAGE_TYPE {
        return Ok(());
    }
    f.record.cc = crate::db::cc::named(conn, f.id)?
        .into_iter()
        .map(|c| participant(c.namespace, c.entity_id, &c.label, Some(c.run)))
        .collect();
    Ok(())
}

fn decoded(bytes: Option<Vec<u8>>) -> Option<mp::Message> {
    mp::Message::decode(bytes?.as_slice()).ok()
}

/// The native ID of the message `id` pairs with by the full pair rule
/// (D138 item 4), when this installation keeps both: for a group copy its
/// original, for an original a matching copy.
fn partner(conn: &Connection, id: i64) -> Result<Option<i64>> {
    let mut stmt = conn.prepare_cached(
        "SELECT x.id, m.encoded_message, x.encoded_message, m.group_copy_message_id IS NOT NULL
         FROM messages m JOIN messages x ON
           (m.group_copy_message_id IS NOT NULL AND x.origin_namespace = m.group_copy_namespace
              AND x.origin_message_id = m.group_copy_message_id)
           OR (m.group_copy_message_id IS NULL AND x.group_copy_namespace = m.origin_namespace
              AND x.group_copy_message_id = m.origin_message_id)
         WHERE m.id = ?1 AND x.id != m.id",
    )?;
    let rows = stmt
        .query_map([id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<Vec<u8>>>(1)?,
                r.get::<_, Option<Vec<u8>>>(2)?,
                r.get::<_, bool>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (other, mine, theirs, copy) in rows {
        let (Some(mine), Some(theirs)) = (decoded(mine), decoded(theirs)) else {
            continue;
        };
        let paired = if copy {
            crate::cc::pair(&theirs, &mine)
        } else {
            crate::cc::pair(&mine, &theirs)
        };
        if paired {
            return Ok(Some(other));
        }
    }
    Ok(None)
}

/// Whether find leaves out message record `f`: a group copy whose
/// original is kept here, pairs with it, and passes the filter and the
/// window `[since, until)` too, so the pair shows once, as the original
/// (D138 item 13).
fn shown_as_original(
    conn: &Connection,
    f: &Found,
    ps: &[mp::EntityRef],
    (since, until): (&str, &str),
) -> Result<bool> {
    if f.record.r#type != MESSAGE_TYPE || f.record.via.is_none() {
        return Ok(false);
    }
    let Some(original) = partner(conn, f.id)? else {
        return Ok(false);
    };
    let found = conn
        .query_row(
            &format!("SELECT {MESSAGE_COLUMNS} {MESSAGE_JOINS} WHERE m.id = ?1"),
            [original],
            message_row,
        )
        .optional()?;
    let Some(mut o) = found else {
        return Ok(false);
    };
    fill_cc(conn, &mut o)?;
    Ok(involves(&o.record, ps) && (since..until).contains(&o.at.as_str()))
}

// ---- tokens and cursors ------------------------------------------------

const VERSION: u32 = 1;

/// Where one source resumes: strictly before `(at, id)`; `done` once it has
/// nothing more in the window.
#[derive(Clone, PartialEq, prost::Message)]
struct Pos {
    #[prost(string, tag = "1")]
    at: String,
    #[prost(int64, tag = "2")]
    id: i64,
    #[prost(bool, tag = "3")]
    done: bool,
}

/// A page token: the search it belongs to, the window the first page
/// resolved, and where each source resumes.
#[derive(Clone, PartialEq, prost::Message)]
struct Token {
    #[prost(uint32, tag = "1")]
    version: u32,
    #[prost(bytes = "vec", tag = "2")]
    hash: Vec<u8>,
    #[prost(int64, tag = "3")]
    since: i64,
    #[prost(int64, tag = "4")]
    until: i64,
    #[prost(message, repeated, tag = "5")]
    sources: Vec<Pos>,
}

/// A record's cursor: its kind and row.
#[derive(Clone, PartialEq, prost::Message)]
struct Cursor {
    #[prost(uint32, tag = "1")]
    version: u32,
    #[prost(uint32, tag = "2")]
    kind: u32,
    #[prost(int64, tag = "3")]
    id: i64,
}

fn cursor(kind: Kind, id: i64) -> Vec<u8> {
    Cursor {
        version: VERSION,
        kind: kind as u32,
        id,
    }
    .encode_to_vec()
}

/// The search a token belongs to: terms (length-prefixed, so a term may hold
/// any byte), participants in order of their text, and the requested window.
fn search_hash(q: &mp::FindQuery) -> Vec<u8> {
    let mut h = Sha256::new();
    for t in &q.terms {
        h.update((t.len() as u32).to_be_bytes());
        h.update(t.as_bytes());
    }
    let mut ps: Vec<String> = q
        .participants
        .iter()
        .map(|p| format!("{}\0{}", p.namespace, p.entity_id))
        .collect();
    ps.sort();
    h.update((ps.len() as u32).to_be_bytes());
    for p in ps {
        h.update(p.as_bytes());
        h.update([1]);
    }
    for v in [q.since_unix_micros, q.until_unix_micros] {
        match v {
            Some(v) => {
                h.update([1]);
                h.update(v.to_be_bytes());
            }
            None => h.update([0]),
        }
    }
    h.finalize()[..16].to_vec()
}

fn time_text(micros: i64) -> String {
    let t = DateTime::<Utc>::from_timestamp_micros(micros).unwrap_or(DateTime::<Utc>::MIN_UTC);
    fmt_time(t)
}

fn micros(text: &str) -> i64 {
    DateTime::parse_from_rfc3339(text)
        .map(|t| t.timestamp_micros())
        .unwrap_or(1)
        .max(1)
}

// ---- sources -----------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Message = 1,
    Blocker = 2,
    Status = 3,
}

const KINDS: [Kind; 3] = [Kind::Message, Kind::Blocker, Kind::Status];

/// One record read from a source, with its text and sort key.
struct Found {
    /// Where the record sits in its source's scan: a time and row id (for a
    /// blocker, its latest event's).
    at: String,
    id: i64,
    record: mp::FindRecord,
    text: String,
}

/// Messages find returns: ordinary application messages, and of the copies
/// of one remote group message here, only the first. That copy stands for
/// the group message, so it names no recipient: the member it reached here is
/// not the message's recipient, and participants match its author and group.
const MESSAGE_FILTER: &str = "m.kind = 'application' AND m.control IS NULL
    AND (m.group_copy_message_id IS NULL OR NOT EXISTS (
      SELECT 1 FROM messages c WHERE c.group_copy_namespace = m.group_copy_namespace
        AND c.group_copy_message_id = m.group_copy_message_id AND c.id < m.id))";

const MESSAGE_COLUMNS: &str = "m.id, m.created_at, m.body, m.origin_namespace, m.origin_message_id,
    se.namespace, se.entity_id, se.display_name, m.sender_run_id,
    re.namespace, re.entity_id, re.display_name, m.recipient_run_id,
    oe.namespace, oe.entity_id, oe.display_name, m.group_copy_sender_run_id,
    oe.id = se.id, m.in_reply_to_message_id IS NOT NULL, m.group_copy_message_id IS NOT NULL";

const MESSAGE_JOINS: &str = "FROM messages m
    JOIN entity_addresses sa ON sa.id = m.sender_address_id
    JOIN entities se ON se.id = sa.entity_id
    JOIN entity_addresses ra ON ra.id = m.recipient_address_id
    JOIN entities re ON re.id = ra.entity_id
    LEFT JOIN entity_addresses oa ON m.group_copy_message_id IS NOT NULL
      AND oa.id = m.group_copy_sender_address_id
    LEFT JOIN entities oe ON oe.id = oa.entity_id";

fn message_row(r: &Row) -> rusqlite::Result<Found> {
    let id: i64 = r.get(0)?;
    let at: String = r.get(1)?;
    let body: String = r.get(2)?;
    let (ons, oid): (String, String) = (r.get(3)?, r.get(4)?);
    let sender = participant(r.get(5)?, r.get(6)?, &r.get::<_, String>(7)?, r.get(8)?);
    let recipient = participant(r.get(9)?, r.get(10)?, &r.get::<_, String>(11)?, r.get(12)?);
    let original: Option<String> = r.get(13)?;
    let notice: Option<bool> = r.get(17)?;
    let copy: bool = r.get(19)?;
    let (author, via) = match original {
        // A copy of a remote group's message (D127): from its original
        // sender, through the group. A group's own notice stays from it.
        Some(ns) if notice != Some(true) => (
            participant(ns, r.get(14)?, &r.get::<_, String>(15)?, r.get(16)?),
            Some(sender),
        ),
        _ => (sender, None),
    };
    let message = (validate_namespace(&ons).is_ok() && valid_id(&oid)).then_some(mp::MessageRef {
        namespace: ons,
        message_id: oid,
    });
    let reply: bool = r.get(18)?;
    Ok(Found {
        record: mp::FindRecord {
            r#type: MESSAGE_TYPE.to_string(),
            message,
            native_id: id.to_string(),
            author: Some(author),
            recipient: (!copy).then_some(recipient),
            via,
            recorded_at_unix_micros: micros(&at),
            cc: Vec::new(),
            note: if reply {
                "reply".to_string()
            } else {
                String::new()
            },
            cursor: cursor(Kind::Message, id),
            excerpt: excerpt(&body, 0, MAX_EXCERPT_BYTES),
        },
        at,
        id,
        text: body,
    })
}

/// A blocker is read through its latest event (its terminal event, or else
/// its creation), whose time places it: an answered blocker sorts and pages
/// at its answer, the state its note shows.
const BLOCKER_COLUMNS: &str =
    "ev.id, ev.created_at, b.body, e.namespace, e.entity_id, e.display_name,
    CASE ev.kind WHEN 'created' THEN 'open' ELSE ev.kind END, b.id";

const BLOCKER_JOINS: &str = "FROM blocker_events ev
    JOIN blockers b ON b.id = ev.blocker_id
    JOIN entity_local_bindings nb ON nb.agent_id = b.creator_id
    JOIN entities e ON e.id = nb.entity_id";

/// Keeps only each blocker's latest event.
const BLOCKER_FILTER: &str = "(ev.kind != 'created' OR NOT EXISTS (
      SELECT 1 FROM blocker_events t WHERE t.blocker_id = ev.blocker_id AND t.kind != 'created'))";

fn blocker_row(r: &Row) -> rusqlite::Result<Found> {
    let id: i64 = r.get(0)?;
    let at: String = r.get(1)?;
    let body: String = r.get(2)?;
    let state: String = r.get(6)?;
    let blocker: i64 = r.get(7)?;
    Ok(Found {
        record: mp::FindRecord {
            r#type: BLOCKER_TYPE.to_string(),
            native_id: blocker.to_string(),
            author: Some(participant(
                r.get(3)?,
                r.get(4)?,
                &r.get::<_, String>(5)?,
                None,
            )),
            recorded_at_unix_micros: micros(&at),
            note: state,
            cursor: cursor(Kind::Blocker, blocker),
            excerpt: excerpt(&body, 0, MAX_EXCERPT_BYTES),
            ..Default::default()
        },
        at,
        id,
        text: body,
    })
}

const STATUS_COLUMNS: &str =
    "a.id, a.status_at, a.status, e.namespace, e.entity_id, e.display_name";

const STATUS_JOINS: &str = "FROM agents a
    JOIN entity_local_bindings nb ON nb.agent_id = a.id
    JOIN entities e ON e.id = nb.entity_id";

const STATUS_FILTER: &str = "a.retired_at IS NULL AND a.status IS NOT NULL AND a.status != ''
    AND a.status_at IS NOT NULL";

fn status_row(r: &Row) -> rusqlite::Result<Found> {
    let id: i64 = r.get(0)?;
    let at: String = r.get(1)?;
    let status: String = r.get(2)?;
    Ok(Found {
        record: mp::FindRecord {
            r#type: STATUS_TYPE.to_string(),
            native_id: id.to_string(),
            author: Some(participant(
                r.get(3)?,
                r.get(4)?,
                &r.get::<_, String>(5)?,
                None,
            )),
            recorded_at_unix_micros: micros(&at),
            cursor: cursor(Kind::Status, id),
            excerpt: excerpt(&status, 0, MAX_EXCERPT_BYTES),
            ..Default::default()
        },
        at,
        id,
        text: status,
    })
}

/// Up to [`BATCH`] records of `kind` in `[since, before)`, newest first.
fn batch(conn: &Connection, kind: Kind, since: &str, before: &Pos) -> Result<Vec<Found>> {
    let (sql, map): (String, fn(&Row) -> rusqlite::Result<Found>) = match kind {
        Kind::Message => (
            format!(
                "SELECT {MESSAGE_COLUMNS} {MESSAGE_JOINS}
                 WHERE m.created_at >= ?1 AND (m.created_at, m.id) < (?2, ?3) AND {MESSAGE_FILTER}
                 ORDER BY m.created_at DESC, m.id DESC LIMIT ?4"
            ),
            message_row,
        ),
        Kind::Blocker => (
            format!(
                "SELECT {BLOCKER_COLUMNS} {BLOCKER_JOINS}
                 WHERE ev.created_at >= ?1 AND (ev.created_at, ev.id) < (?2, ?3)
                   AND {BLOCKER_FILTER}
                 ORDER BY ev.created_at DESC, ev.id DESC LIMIT ?4"
            ),
            blocker_row,
        ),
        Kind::Status => (
            format!(
                "SELECT {STATUS_COLUMNS} {STATUS_JOINS}
                 WHERE {STATUS_FILTER} AND a.status_at >= ?1 AND (a.status_at, a.id) < (?2, ?3)
                 ORDER BY a.status_at DESC, a.id DESC LIMIT ?4"
            ),
            status_row,
        ),
    };
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt
        .query_map(params![since, before.at, before.id, BATCH], map)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

// ---- pages -------------------------------------------------------------

/// A FindResult being built within its text cap.
struct Page {
    result: mp::FindResult,
    cap: usize,
    size: usize,
}

impl Page {
    fn full(&self) -> bool {
        self.result.hits.len() >= self.size
    }

    /// Add a hit if it fits; the first always goes in, its excerpt shortened
    /// around the match, or dropped, and then alone past the cap.
    fn add(&mut self, mut hit: mp::FindHit, text: &str, at: Range<usize>) -> bool {
        if self.full() {
            return false;
        }
        self.result.hits.push(hit.clone());
        if self.result.encoded_len() + TOKEN_RESERVE <= self.cap {
            return true;
        }
        self.result.hits.pop();
        if !self.result.hits.is_empty() {
            return false;
        }
        let mut max = hit
            .record
            .as_ref()
            .and_then(|r| r.excerpt.as_ref())
            .map_or(0, |e| e.text.len())
            / 2;
        loop {
            let shortened = excerpt(text, at.start, max);
            let last = shortened.is_none();
            if let Some(r) = hit.record.as_mut() {
                r.excerpt = shortened;
            }
            self.result.hits = vec![hit.clone()];
            if last || self.result.encoded_len() + TOKEN_RESERVE <= self.cap {
                return true;
            }
            max /= 2;
        }
    }
}

/// One source's state in a search.
struct Source {
    kind: Kind,
    /// Where the next batch starts.
    scan: Pos,
    /// Matching records read but not yet on a page, newest first.
    ready: VecDeque<(Found, Vec<u32>, Range<usize>)>,
}

impl Source {
    /// Where a later page resumes: at the first record not yet on a page.
    fn resume(&self) -> Pos {
        match self.ready.front() {
            Some((f, _, _)) => Pos {
                at: f.at.clone(),
                id: f.id + 1,
                done: false,
            },
            None => self.scan.clone(),
        }
    }

    fn exhausted(&self) -> bool {
        self.ready.is_empty() && self.scan.done
    }
}

/// A search in progress. Build it with [`Search::new`], call
/// [`Search::step`] until it reports done or the caller's deadline passes,
/// then take the page with [`Search::finish`].
pub struct Search {
    matcher: Matcher,
    participants: Vec<mp::EntityRef>,
    hash: Vec<u8>,
    since: i64,
    until: i64,
    since_text: String,
    sources: Vec<Source>,
    page: Page,
    complete: bool,
}

impl Search {
    /// Start (or, with a page token, resume) the search `q` asks for. `q`
    /// must have passed [`check_query`].
    pub fn new(q: &mp::FindQuery, now: DateTime<Utc>) -> Result<Self, Failure> {
        let hash = search_hash(q);
        let (since, until, positions) = if q.page_token.is_empty() {
            let until = q.until_unix_micros.unwrap_or(now.timestamp_micros());
            let since = q
                .since_unix_micros
                .unwrap_or(until - Duration::days(WINDOW_DAYS).num_microseconds().unwrap_or(0));
            let start = Pos {
                at: time_text(until),
                id: 0,
                done: false,
            };
            (since, until, vec![start; KINDS.len()])
        } else {
            let t = Token::decode(q.page_token.as_slice())
                .map_err(|_| fail(INVALID_CURSOR, "malformed page token"))?;
            if t.version != VERSION || t.sources.len() != KINDS.len() {
                return Err(fail(INVALID_CURSOR, "malformed page token"));
            }
            if t.hash != hash {
                return Err(fail(
                    INVALID_CURSOR,
                    "page token belongs to a different search; give the same terms, \
                     participants and window",
                ));
            }
            (t.since, t.until, t.sources)
        };
        let matcher =
            Matcher::all_of(&q.terms).map_err(|e| fail(INVALID_ARGUMENT, e.to_string()))?;
        let page = Page {
            result: mp::FindResult {
                query_id: q.query_id.clone(),
                searched_since_unix_micros: since,
                searched_until_unix_micros: until,
                ..Default::default()
            },
            cap: text_bytes(q.max_text_bytes),
            size: page_size(q.page_size),
        };
        Ok(Search {
            matcher,
            participants: q.participants.clone(),
            hash,
            since,
            until,
            since_text: time_text(since),
            sources: KINDS
                .iter()
                .zip(positions)
                .map(|(&kind, scan)| Source {
                    kind,
                    scan,
                    ready: VecDeque::new(),
                })
                .collect(),
            page,
            complete: false,
        })
    }

    /// One step: read one batch from each source that needs one, then put
    /// hits on the page, newest first across sources, while every source
    /// still searching has its next hit ready. Returns true when the page is
    /// finished: full, out of room, or every source done.
    pub fn step(&mut self, conn: &Connection) -> Result<bool> {
        for s in &mut self.sources {
            if !s.ready.is_empty() || s.scan.done {
                continue;
            }
            let rows = batch(conn, s.kind, &self.since_text, &s.scan)?;
            if (rows.len() as i64) < BATCH {
                s.scan.done = true;
            }
            for mut f in rows {
                s.scan.at.clone_from(&f.at);
                s.scan.id = f.id;
                fill_cc(conn, &mut f)?;
                if !involves(&f.record, &self.participants)
                    || shown_as_original(
                        conn,
                        &f,
                        &self.participants,
                        (&self.since_text, &time_text(self.until)),
                    )?
                {
                    continue;
                }
                if let Some((terms, at)) = self.matcher.find_all(&f.text) {
                    s.ready.push_back((f, terms, at));
                }
            }
        }
        loop {
            if self.page.full() {
                return Ok(true);
            }
            if self.sources.iter().all(Source::exhausted) {
                self.complete = true;
                return Ok(true);
            }
            if self
                .sources
                .iter()
                .any(|s| s.ready.is_empty() && !s.scan.done)
            {
                return Ok(false); // a source needs another batch first
            }
            let newest = self
                .sources
                .iter_mut()
                .filter(|s| !s.ready.is_empty())
                .max_by(|a, b| {
                    let (x, y) = (&a.ready[0].0, &b.ready[0].0);
                    (x.record.recorded_at_unix_micros, x.id)
                        .cmp(&(y.record.recorded_at_unix_micros, y.id))
                })
                .expect("a source has a hit ready");
            let (f, terms, at) = newest.ready.front().expect("ready");
            let mut record = f.record.clone();
            record.excerpt = excerpt(&f.text, at.start, MAX_EXCERPT_BYTES);
            let hit = mp::FindHit {
                matched_terms: terms.clone(),
                record: Some(record),
            };
            let (text, at) = (f.text.clone(), at.clone());
            if !self.page.add(hit, &text, at) {
                return Ok(true);
            }
            newest.ready.pop_front();
        }
    }

    /// The page: with a token unless every source finished.
    pub fn finish(mut self) -> mp::FindResult {
        if !self.complete {
            self.page.result.next_page_token = Token {
                version: VERSION,
                hash: self.hash.clone(),
                since: self.since,
                until: self.until,
                sources: self.sources.iter().map(Source::resume).collect(),
            }
            .encode_to_vec();
        }
        self.page.result
    }
}

/// A failed search's result, within the cap.
pub fn failed(query_id: &str, f: Failure, max_text_bytes: u32) -> mp::FindResult {
    let mut r = mp::FindResult {
        query_id: query_id.to_string(),
        error_code: f.code.to_string(),
        detail: clip(&f.detail, MAX_DETAIL_BYTES),
        ..Default::default()
    };
    while r.encoded_len() > text_bytes(max_text_bytes) && !r.detail.is_empty() {
        r.detail = clip(&r.detail, r.detail.len() / 2);
    }
    r
}

/// A failed context read's result, within the cap.
pub fn failed_context(query_id: &str, f: Failure, max_text_bytes: u32) -> mp::FindContextResult {
    let r = failed(query_id, f, max_text_bytes);
    mp::FindContextResult {
        query_id: r.query_id,
        error_code: r.error_code,
        detail: r.detail,
        ..Default::default()
    }
}

// ---- context -----------------------------------------------------------

/// The records around a cursor (D130 item 5). Around a message: the
/// conversation between its two ends, both ways, or for a message to a group
/// (a remote one once its home's directory has said so) everything to that
/// group, or for a copy every copy from its sender, in the order this board
/// stored them. Around a blocker: its chain of replacements. Around a
/// status: only that status, which has no neighbors. Records are oldest
/// first, with a cursor each way whenever more may exist that way.
pub fn context(
    conn: &Connection,
    q: &mp::FindContextQuery,
) -> Result<mp::FindContextResult, Failure> {
    let c = Cursor::decode(q.cursor.as_slice())
        .ok()
        .filter(|c| c.version == VERSION && c.id > 0)
        .ok_or_else(|| fail(INVALID_CURSOR, "malformed context cursor"))?;
    let storage = |e: anyhow::Error| fail(STORAGE_UNAVAILABLE, format!("context read failed: {e}"));
    let gone = || fail(INVALID_CURSOR, "the record this cursor names is gone");
    // Each kind reads its neighbors as "rows of this conversation before or
    // after a row id", nearest first. A conversation is one or more scopes,
    // each read on its own so it walks an index, then merged.
    let (center, scopes): (Found, Vec<String>) = match c.kind {
        k if k == Kind::Message as u32 => {
            let row = conn
                .query_row(
                    &format!(
                        "SELECT {MESSAGE_COLUMNS}, m.sender_address_id, m.recipient_address_id,
                           re.kind = 'group'
                         {MESSAGE_JOINS} WHERE m.id = ?1 AND {MESSAGE_FILTER}"
                    ),
                    [c.id],
                    |r| {
                        let f = message_row(r)?;
                        let (s, rc): (i64, i64) = (r.get(20)?, r.get(21)?);
                        let (copy, to_group): (bool, bool) = (r.get(19)?, r.get(22)?);
                        let one = |a: i64, b: i64| {
                            format!("m.sender_address_id = {a} AND m.recipient_address_id = {b}")
                        };
                        let scope = if copy {
                            vec![format!(
                                "m.sender_address_id = {s} AND m.group_copy_message_id IS NOT NULL"
                            )]
                        } else if to_group {
                            vec![format!("m.recipient_address_id = {rc}")]
                        } else if s == rc {
                            vec![one(s, s)]
                        } else {
                            vec![one(s, rc), one(rc, s)]
                        };
                        Ok((f, scope))
                    },
                )
                .optional()
                .map_err(|e| storage(e.into()))?
                .ok_or_else(gone)?;
            (row.0, row.1)
        }
        k if k == Kind::Blocker as u32 => {
            let f = conn
                .query_row(
                    &format!(
                        "SELECT {BLOCKER_COLUMNS} {BLOCKER_JOINS}
                         WHERE b.id = ?1 AND {BLOCKER_FILTER}"
                    ),
                    [c.id],
                    blocker_row,
                )
                .optional()
                .map_err(|e| storage(e.into()))?
                .ok_or_else(gone)?;
            let root: i64 = conn
                .query_row(
                    "SELECT coalesce(root_id, id) FROM blockers WHERE id = ?1",
                    [c.id],
                    |r| r.get(0),
                )
                .map_err(|e| storage(e.into()))?;
            (f, vec![format!("coalesce(b.root_id, b.id) = {root}")])
        }
        k if k == Kind::Status as u32 => {
            let f = conn
                .query_row(
                    &format!(
                        "SELECT {STATUS_COLUMNS} {STATUS_JOINS} WHERE a.id = ?1 AND {STATUS_FILTER}"
                    ),
                    [c.id],
                    status_row,
                )
                .optional()
                .map_err(|e| storage(e.into()))?
                .ok_or_else(gone)?;
            (f, Vec::new())
        }
        _ => return Err(fail(INVALID_CURSOR, "malformed context cursor")),
    };
    let kind = match c.kind {
        1 => Kind::Message,
        2 => Kind::Blocker,
        _ => Kind::Status,
    };
    let n = page_size(q.page_size);
    let dir = mp::FindDirection::try_from(q.direction).unwrap_or(mp::FindDirection::Around);
    let around = !matches!(dir, mp::FindDirection::Older | mp::FindDirection::Newer);
    let (older_n, newer_n) = match dir {
        mp::FindDirection::Older => (n, 0),
        mp::FindDirection::Newer => (0, n),
        _ => (n / 2, (n - 1) / 2), // n-1 after the center; older gets the odd one
    };
    // Read one past what a side needs, to know whether more exists; a side
    // asked for nothing is still probed around a record.
    let side = |older: bool, want: usize| -> Result<Vec<Found>, Failure> {
        if want == 0 && !around {
            return Ok(Vec::new());
        }
        let (op, order) = if older { ("<", "DESC") } else { (">", "ASC") };
        let mut found = Vec::new();
        for scope in &scopes {
            let sql = match kind {
                Kind::Message => format!(
                    "SELECT {MESSAGE_COLUMNS} {MESSAGE_JOINS}
                     WHERE m.id {op} ?1 AND {scope} AND {MESSAGE_FILTER}
                     ORDER BY m.id {order} LIMIT ?2"
                ),
                _ => format!(
                    "SELECT {BLOCKER_COLUMNS} {BLOCKER_JOINS}
                     WHERE b.id {op} ?1 AND {scope} AND {BLOCKER_FILTER}
                     ORDER BY b.id {order} LIMIT ?2"
                ),
            };
            let map = if kind == Kind::Message {
                message_row
            } else {
                blocker_row
            };
            let mut stmt = conn.prepare(&sql).map_err(|e| storage(e.into()))?;
            let rows = stmt
                .query_map(params![c.id, want as i64 + 1], map)
                .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
                .map_err(|e| storage(e.into()))?;
            found.extend(rows);
        }
        // Nearest first across scopes, by the native row id.
        let key = |f: &Found| f.record.native_id.parse::<i64>().unwrap_or(0);
        found.sort_by_key(|f| if older { -key(f) } else { key(f) });
        found.truncate(want + 1);
        Ok(found)
    };
    // D138: a message and its paired copy show once, as the record the
    // cursor names; every message record carries its cc.
    let (center, skip) = if kind == Kind::Message {
        let mut center = center;
        fill_cc(conn, &mut center).map_err(storage)?;
        (center, partner(conn, c.id).map_err(storage)?)
    } else {
        (center, None)
    };
    let side = |older: bool, want: usize| -> Result<Vec<Found>, Failure> {
        let mut found = side(older, want)?;
        found.retain(|f| Some(f.id) != skip || kind != Kind::Message);
        for f in &mut found {
            fill_cc(conn, f).map_err(storage)?;
        }
        Ok(found)
    };
    let mut olds = side(true, older_n)?;
    let mut news = side(false, newer_n)?;
    let mut more_older = olds.len() > older_n || dir == mp::FindDirection::Newer;
    let mut more_newer = news.len() > newer_n || dir == mp::FindDirection::Older;
    olds.truncate(older_n);
    news.truncate(newer_n);
    let cap = text_bytes(q.max_text_bytes);
    let fits = |records: &[mp::FindRecord]| {
        records.len() <= 1
            || mp::FindContextResult {
                query_id: q.query_id.clone(),
                records: records.to_vec(),
                ..Default::default()
            }
            .encoded_len()
                + 2 * TOKEN_RESERVE
                <= cap
    };
    // Nearest first, alternating sides, while the page fits.
    let mut kept: Vec<mp::FindRecord> = Vec::new();
    if around {
        kept.push(center.record.clone());
    }
    let (mut kept_old, mut kept_new) = (Vec::new(), Vec::new());
    let mut stopped = [false, false]; // a side stops at its first record that does not fit
    for i in 0..olds.len().max(news.len()) {
        for (side, (from, to, more)) in [
            (&olds, &mut kept_old, &mut more_older),
            (&news, &mut kept_new, &mut more_newer),
        ]
        .into_iter()
        .enumerate()
        {
            let Some(f) = from.get(i) else { continue };
            if stopped[side] {
                continue;
            }
            let mut next = kept.clone();
            next.push(f.record.clone());
            if !fits(&next) {
                *more = true;
                stopped[side] = true;
                continue;
            }
            kept = next;
            to.push(f.record.clone());
        }
    }
    let mut records: Vec<mp::FindRecord> = kept_old.into_iter().rev().collect();
    if around {
        records.push(center.record);
    }
    records.extend(kept_new);
    let mut result = mp::FindContextResult {
        query_id: q.query_id.clone(),
        ..Default::default()
    };
    if more_older && let Some(first) = records.first() {
        result.older_cursor = first.cursor.clone();
    }
    if more_newer && let Some(last) = records.last() {
        result.newer_cursor = last.cursor.clone();
    }
    // Nothing read past the end one way: the way back starts at the record
    // the cursor names, freshly encoded. A record with no neighbors (a
    // status) has no way back.
    if records.is_empty() && !scopes.is_empty() {
        match dir {
            mp::FindDirection::Newer => result.older_cursor = cursor(kind, c.id),
            mp::FindDirection::Older => result.newer_cursor = cursor(kind, c.id),
            _ => {}
        }
    }
    result.records = records;
    // A lone record past the cap: shorten its excerpt, then drop it.
    if result.records.len() == 1 {
        while result.encoded_len() > cap {
            let r = &mut result.records[0];
            match &mut r.excerpt {
                Some(e) if e.text.len() > 1 => e.text = clip(&e.text, e.text.len() / 2),
                Some(_) => r.excerpt = None,
                None => break,
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests;
