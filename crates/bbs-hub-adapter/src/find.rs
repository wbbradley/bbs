//! D130 find at the adapter: the bounds Hub's `internal/find` puts on find
//! queries and on the results that answer them, and the two kinds of find
//! (a search and a context read) behind one trait, so the relay side
//! ([`crate::relay`]) handles both the same way.
//!
//! A home checks every query before it acts on it, and a requester checks
//! every answer before it shows it. Strict decoding ([`crate::wire`]) comes
//! first; these are the semantic bounds decoding cannot express.

use bbs_core::find::{self as core, Failure};
use bbs_core::hub_proto::integration as pb;
use bbs_core::hub_proto::msgproto_v1 as mp;
use mp::federation_frame::Payload as F;
use pb::adapter_frame::Payload as Out;
use prost::Message as _;
use prost_reflect::{DynamicMessage, Value};

use crate::verify;
use crate::wire::{self, Schema};

/// The capability both hellos list, BBS's and the relay's, for find frames.
pub const CAPABILITY: &str = core::CAPABILITY;
/// An encoded FindQuery or FindContextQuery.
pub const MAX_QUERY_BYTES: usize = 12 << 10;
/// A signed FindAnswer or FindContextAnswer payload.
pub const MAX_ANSWER_BYTES: usize = 16 << 10;
const MAX_TYPE_BYTES: usize = 64;
const MAX_ID_BYTES: usize = 128;
const MAX_ERROR_CODE_BYTES: usize = 64;

/// A peer on the path has no find.v1.
pub const FIND_UNSUPPORTED: &str = "find_unsupported";
/// No answer before the query's deadline.
pub const FIND_TIMEOUT: &str = "find_timeout";

/// A requested page size: 0 is the default; clamped to the maximum.
pub fn page_size(n: u32) -> usize {
    if n == 0 {
        core::DEFAULT_PAGE_SIZE
    } else {
        n.min(core::MAX_PAGE_SIZE) as usize
    }
}

/// A requested text cap: 0 is the maximum; clamped to it.
pub fn text_bytes(n: u32) -> usize {
    if n == 0 {
        core::MAX_TEXT_BYTES
    } else {
        (n as usize).min(core::MAX_TEXT_BYTES)
    }
}

/// What a query of either kind shares, as Hub's `checkCommon` checks it.
fn check_common(query_id: &str, namespace: &str, size: usize) -> Result<(), String> {
    if !verify::valid_id(query_id) {
        return Err("query_id is invalid".into());
    }
    if !verify::valid_namespace(namespace) {
        return Err(format!("namespace {namespace:?} is invalid"));
    }
    if size > MAX_QUERY_BYTES {
        return Err(format!(
            "an encoded query is at most {MAX_QUERY_BYTES} bytes"
        ));
    }
    Ok(())
}

/// Hub's `find.CheckQuery`.
pub fn check_query(q: &mp::FindQuery) -> Result<(), String> {
    check_common(&q.query_id, &q.namespace, q.encoded_len())?;
    core::check_query(q).map_err(|f| f.detail)
}

/// Hub's `find.CheckContextQuery`.
pub fn check_context_query(q: &mp::FindContextQuery) -> Result<(), String> {
    check_common(&q.query_id, &q.namespace, q.encoded_len())?;
    core::check_context_query(q).map_err(|f| f.detail)
}

fn valid_ref(e: &mp::EntityRef) -> bool {
    verify::valid_namespace(&e.namespace) && verify::valid_entity_id(&e.entity_id)
}

fn check_participant(
    what: &str,
    p: Option<&mp::FindParticipant>,
    required: bool,
) -> Result<(), String> {
    let Some(p) = p else {
        return if required {
            Err(format!("{what} is required"))
        } else {
            Ok(())
        };
    };
    if p.entity.is_none() && p.label.is_empty() {
        return Err(format!("{what} needs an entity or a label"));
    }
    if p.entity.as_ref().is_some_and(|e| !valid_ref(e)) {
        return Err(format!("{what} is not a valid entity"));
    }
    if p.run_id
        .as_deref()
        .is_some_and(|r| p.entity.is_none() || !verify::valid_id(r))
    {
        return Err(format!("{what} run ID is invalid"));
    }
    if p.label.len() > core::MAX_LABEL_BYTES {
        return Err(format!(
            "{what} label is at most {} bytes",
            core::MAX_LABEL_BYTES
        ));
    }
    Ok(())
}

/// Hub's `find.CheckRecord`: one record's field bounds.
pub fn check_record(r: &mp::FindRecord) -> Result<(), String> {
    let typed = (1..=MAX_TYPE_BYTES).contains(&r.r#type.len())
        && r.r#type.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        });
    if !typed {
        return Err(format!(
            "record type {:?} is not 1 to {MAX_TYPE_BYTES} bytes of [a-z0-9._-]",
            r.r#type
        ));
    }
    if r.native_id.len() > MAX_ID_BYTES {
        return Err(format!("native_id is at most {MAX_ID_BYTES} bytes"));
    }
    if r.recorded_at_unix_micros <= 0 {
        return Err("recorded_at is required".into());
    }
    if r.note.len() > core::MAX_NOTE_BYTES {
        return Err(format!("note is at most {} bytes", core::MAX_NOTE_BYTES));
    }
    if r.cursor.len() > core::MAX_RECORD_CURSOR {
        return Err(format!(
            "record cursor is at most {} bytes",
            core::MAX_RECORD_CURSOR
        ));
    }
    if r.message
        .as_ref()
        .is_some_and(|m| !verify::valid_namespace(&m.namespace) || !verify::valid_id(&m.message_id))
    {
        return Err("record message reference is invalid".into());
    }
    if let Some(e) = &r.excerpt {
        if e.text.len() > core::MAX_EXCERPT_BYTES {
            return Err(format!(
                "excerpt is at most {} bytes",
                core::MAX_EXCERPT_BYTES
            ));
        }
        if u64::from(e.offset_bytes) + e.text.len() as u64 > u64::from(e.original_bytes) {
            return Err("excerpt lies outside its original text".into());
        }
    }
    check_participant("author", r.author.as_ref(), true)?;
    check_participant("recipient", r.recipient.as_ref(), false)?;
    check_participant("via", r.via.as_ref(), false)
}

fn check_outcome(code: &str, detail: &str) -> Result<(), String> {
    if code.len() > MAX_ERROR_CODE_BYTES || detail.len() > core::MAX_DETAIL_BYTES {
        return Err("error_code or detail is too long".into());
    }
    Ok(())
}

/// A result's encoded sizes from the bytes it arrived as: their length, the
/// length of its normalized encoding (unknown fields kept, as Go's
/// `proto.Size` counts them), and that length with the first record's
/// excerpt removed (`list`, then `record` inside it if given).
///
/// One difference from Go remains: Go keeps an unknown field's raw bytes,
/// while this re-encodes it, so an unknown field written with a padded
/// varint fails the minimal-encoding check here and passes in Go. Real
/// encoders never pad, so this is accepted.
fn sizes(
    name: &str,
    raw: &[u8],
    list: &str,
    record: Option<&str>,
) -> Result<(usize, usize, usize), String> {
    let m = DynamicMessage::decode(wire::descriptor(name), raw)
        .map_err(|e| format!("result does not decode: {e}"))?;
    let normal = m.encoded_len();
    let mut bare = m;
    if let Some(Value::List(items)) = bare.get_field_by_name_mut(list)
        && let Some(Value::Message(first)) = items.first_mut()
    {
        let rec = match record {
            Some(field) => match first.get_field_by_name_mut(field) {
                Some(Value::Message(rec)) => Some(rec),
                _ => None,
            },
            None => Some(first),
        };
        if let Some(rec) = rec {
            rec.clear_field_by_name("excerpt");
        }
    }
    Ok((raw.len(), normal, bare.encoded_len()))
}

/// The text cap: a page within it, or one record alone past it when even
/// without its excerpt it would not fit (Hub's `fits`).
fn fits(size: usize, max_text: usize, records: usize, extra: usize, bare: usize) -> bool {
    size <= max_text || (records == 1 && extra == 0 && bare > max_text)
}

/// Hub's `find.CheckResult`: `raw` is the result's bytes as they arrived.
/// They must be minimally encoded, as encoders write them, so every size
/// checked is the received one.
pub fn check_result(q: &mp::FindQuery, r: &mp::FindResult, raw: &[u8]) -> Result<(), String> {
    if r.query_id != q.query_id {
        return Err("result answers another query".into());
    }
    let (size, normal, bare) = sizes(mp::FindResult::NAME, raw, "hits", Some("record"))?;
    if size != normal {
        return Err("result is not minimally encoded".into());
    }
    check_outcome(&r.error_code, &r.detail)?;
    let max_text = text_bytes(q.max_text_bytes);
    if !r.error_code.is_empty() {
        if !r.hits.is_empty() || !r.related.is_empty() || !r.next_page_token.is_empty() {
            return Err("a failed search carries no records".into());
        }
        if size > max_text {
            return Err("result passes max_text_bytes".into());
        }
        return Ok(());
    }
    if r.hits.len() > page_size(q.page_size) {
        return Err("more hits than page_size".into());
    }
    if r.next_page_token.len() > core::MAX_TOKEN_BYTES {
        return Err(format!(
            "next_page_token is at most {} bytes",
            core::MAX_TOKEN_BYTES
        ));
    }
    for h in &r.hits {
        check_record(h.record.as_ref().ok_or("record is required")?)?;
        if h.matched_terms.len() != q.terms.len() {
            return Err("a hit matches every term (D131)".into());
        }
        let mut seen = std::collections::HashSet::new();
        if h.matched_terms
            .iter()
            .any(|&i| i as usize >= q.terms.len() || !seen.insert(i))
        {
            return Err("matched_terms must be distinct indexes into terms".into());
        }
    }
    for rel in &r.related {
        check_record(rel)?;
    }
    if !fits(size, max_text, r.hits.len(), r.related.len(), bare) {
        return Err("result passes max_text_bytes".into());
    }
    Ok(())
}

/// Hub's `find.CheckContextResult`; `raw` as for [`check_result`].
pub fn check_context_result(
    q: &mp::FindContextQuery,
    r: &mp::FindContextResult,
    raw: &[u8],
) -> Result<(), String> {
    if r.query_id != q.query_id {
        return Err("result answers another query".into());
    }
    let (size, normal, bare) = sizes(mp::FindContextResult::NAME, raw, "records", None)?;
    if size != normal {
        return Err("result is not minimally encoded".into());
    }
    check_outcome(&r.error_code, &r.detail)?;
    let max_text = text_bytes(q.max_text_bytes);
    if !r.error_code.is_empty() {
        if !r.records.is_empty() || !r.older_cursor.is_empty() || !r.newer_cursor.is_empty() {
            return Err("a failed context read carries no records".into());
        }
        if size > max_text {
            return Err("result passes max_text_bytes".into());
        }
        return Ok(());
    }
    if r.records.len() > page_size(q.page_size) {
        return Err("more records than page_size".into());
    }
    if r.older_cursor.len() > core::MAX_TOKEN_BYTES || r.newer_cursor.len() > core::MAX_TOKEN_BYTES
    {
        return Err(format!(
            "a context cursor is at most {} bytes",
            core::MAX_TOKEN_BYTES
        ));
    }
    for rec in &r.records {
        check_record(rec)?;
    }
    if !fits(size, max_text, r.records.len(), 0, bare) {
        return Err("result passes max_text_bytes".into());
    }
    Ok(())
}

/// The bytes of field 3 (the result) of an answer payload that decoded
/// strictly: the result as it arrived (Hub's `find.ResultSize`).
pub fn result_bytes(payload: &[u8]) -> &[u8] {
    wire::field(payload, 3).unwrap_or_default()
}

/// BBS's result for `q`, or, if the asker would refuse it as out of bounds
/// (Hub's `CheckResult`), a failure in its place: sending it anyway would
/// only earn an opaque rejection at the asker.
pub(crate) fn within_bounds<Q: Query>(q: &Q, result: Q::Result) -> Q::Result {
    match q.check_result(&result, &result.encode_to_vec()) {
        Ok(()) => result,
        Err(e) => {
            tracing::warn!(
                query = q.query_id(),
                "BBS's {} result is out of bounds: {e}",
                Q::WHAT
            );
            q.failed(
                verify::INVALID_MESSAGE,
                format!("the home's result is out of bounds: {e}"),
            )
        }
    }
}

/// A find query of either kind, with everything the relay side needs to
/// check, ask, answer and verify it.
pub(crate) trait Query: Schema + Clone + Send + 'static {
    type Result: Schema + Clone + Send + std::fmt::Debug + 'static;
    type Answer: Schema;
    const QUERY_KIND: mp::RecordKind;
    const ANSWER_KIND: mp::RecordKind;
    /// For logs.
    const WHAT: &'static str;

    fn query_id(&self) -> &str;
    fn namespace(&self) -> &str;
    fn deadline(&self) -> i64;
    fn requester(&self) -> Option<&mp::Requester>;
    /// Set what the asking home sets: a fresh query ID and the deadline.
    fn stamp(&mut self, query_id: String, deadline: i64);
    /// Hub's `CheckQuery` or `CheckContextQuery`.
    fn check(&self) -> Result<(), String>;
    /// Hub's `CheckResult` or `CheckContextResult`.
    fn check_result(&self, r: &Self::Result, raw: &[u8]) -> Result<(), String>;
    /// A failed result for this query, within its text cap.
    fn failed(&self, code: &'static str, detail: String) -> Self::Result;
    /// A failed result for BBS's query `query_id`.
    fn error(query_id: String, code: String, detail: String) -> Self::Result;
    fn set_result_id(r: &mut Self::Result, id: String);
    fn error_code_mut(r: &mut Self::Result) -> &mut String;
    /// The destination's error code as a reason code: its own when well
    /// formed, else `rejected` (as `remote_directory` passes codes on).
    fn normalize_error(r: &mut Self::Result) {
        let e = Self::error_code_mut(r);
        if !e.is_empty() {
            *e = crate::adapter::code(e);
        }
    }
    fn error_code(r: &Self::Result) -> &str;
    /// A result of any kind as this kind's, if it is.
    fn take(r: Found) -> Option<Self::Result>;

    fn query_frame(query: mp::SignedRecord, credential: mp::SignedRecord) -> F;
    fn answer_frame(answer: mp::SignedRecord, credential: mp::SignedRecord) -> F;
    /// The answer record and credential of this kind's answer frame.
    fn answer_of(f: F) -> Option<(Option<mp::SignedRecord>, Option<mp::SignedRecord>)>;
    fn answer(hash: Vec<u8>, namespace: String, result: Self::Result) -> Self::Answer;
    /// An answer's query hash, namespace and result.
    fn parts(a: Self::Answer) -> (Vec<u8>, String, Option<Self::Result>);
    /// Ask BBS for its answer.
    fn local(self) -> Out;
    /// Return an answer to BBS's query.
    fn remote(r: Self::Result) -> Out;
}

/// BBS's result for a find of either kind, or word that BBS's stream
/// closed before it answered.
#[derive(Debug)]
pub(crate) enum Found {
    Find(mp::FindResult),
    Context(mp::FindContextResult),
    Offline,
}

impl Query for mp::FindQuery {
    type Result = mp::FindResult;
    type Answer = mp::FindAnswer;
    const QUERY_KIND: mp::RecordKind = mp::RecordKind::FindQuery;
    const ANSWER_KIND: mp::RecordKind = mp::RecordKind::FindAnswer;
    const WHAT: &'static str = "find";

    fn query_id(&self) -> &str {
        &self.query_id
    }
    fn namespace(&self) -> &str {
        &self.namespace
    }
    fn deadline(&self) -> i64 {
        self.deadline_unix_micros
    }
    fn requester(&self) -> Option<&mp::Requester> {
        self.requester.as_ref()
    }
    fn stamp(&mut self, query_id: String, deadline: i64) {
        self.query_id = query_id;
        self.deadline_unix_micros = deadline;
    }
    fn check(&self) -> Result<(), String> {
        check_query(self)
    }
    fn check_result(&self, r: &mp::FindResult, raw: &[u8]) -> Result<(), String> {
        check_result(self, r, raw)
    }
    fn failed(&self, code: &'static str, detail: String) -> mp::FindResult {
        core::failed(
            &self.query_id,
            Failure { code, detail },
            self.max_text_bytes,
        )
    }
    fn error(query_id: String, error_code: String, detail: String) -> mp::FindResult {
        mp::FindResult {
            query_id,
            error_code,
            detail,
            ..Default::default()
        }
    }
    fn error_code_mut(r: &mut mp::FindResult) -> &mut String {
        &mut r.error_code
    }
    fn set_result_id(r: &mut mp::FindResult, id: String) {
        r.query_id = id;
    }
    fn error_code(r: &mp::FindResult) -> &str {
        &r.error_code
    }
    fn take(r: Found) -> Option<mp::FindResult> {
        match r {
            Found::Find(r) => Some(r),
            Found::Context(_) | Found::Offline => None,
        }
    }
    fn query_frame(query: mp::SignedRecord, credential: mp::SignedRecord) -> F {
        F::FindQuery(mp::FederatedFindQuery {
            query: Some(query),
            credential: Some(credential),
        })
    }
    fn answer_frame(answer: mp::SignedRecord, credential: mp::SignedRecord) -> F {
        F::FindAnswer(mp::FederatedFindAnswer {
            answer: Some(answer),
            credential: Some(credential),
        })
    }
    fn answer_of(f: F) -> Option<(Option<mp::SignedRecord>, Option<mp::SignedRecord>)> {
        match f {
            F::FindAnswer(a) => Some((a.answer, a.credential)),
            _ => None,
        }
    }
    fn answer(hash: Vec<u8>, namespace: String, result: mp::FindResult) -> mp::FindAnswer {
        mp::FindAnswer {
            query_record_hash: hash,
            namespace,
            result: Some(result),
        }
    }
    fn parts(a: mp::FindAnswer) -> (Vec<u8>, String, Option<mp::FindResult>) {
        (a.query_record_hash, a.namespace, a.result)
    }
    fn local(self) -> Out {
        Out::LocalFindQuery(self)
    }
    fn remote(r: mp::FindResult) -> Out {
        Out::RemoteFindResult(r)
    }
}

impl Query for mp::FindContextQuery {
    type Result = mp::FindContextResult;
    type Answer = mp::FindContextAnswer;
    const QUERY_KIND: mp::RecordKind = mp::RecordKind::FindContextQuery;
    const ANSWER_KIND: mp::RecordKind = mp::RecordKind::FindContextAnswer;
    const WHAT: &'static str = "find context";

    fn query_id(&self) -> &str {
        &self.query_id
    }
    fn namespace(&self) -> &str {
        &self.namespace
    }
    fn deadline(&self) -> i64 {
        self.deadline_unix_micros
    }
    fn requester(&self) -> Option<&mp::Requester> {
        self.requester.as_ref()
    }
    fn stamp(&mut self, query_id: String, deadline: i64) {
        self.query_id = query_id;
        self.deadline_unix_micros = deadline;
    }
    fn check(&self) -> Result<(), String> {
        check_context_query(self)
    }
    fn check_result(&self, r: &mp::FindContextResult, raw: &[u8]) -> Result<(), String> {
        check_context_result(self, r, raw)
    }
    fn failed(&self, code: &'static str, detail: String) -> mp::FindContextResult {
        core::failed_context(
            &self.query_id,
            Failure { code, detail },
            self.max_text_bytes,
        )
    }
    fn error(query_id: String, error_code: String, detail: String) -> mp::FindContextResult {
        mp::FindContextResult {
            query_id,
            error_code,
            detail,
            ..Default::default()
        }
    }
    fn error_code_mut(r: &mut mp::FindContextResult) -> &mut String {
        &mut r.error_code
    }
    fn set_result_id(r: &mut mp::FindContextResult, id: String) {
        r.query_id = id;
    }
    fn error_code(r: &mp::FindContextResult) -> &str {
        &r.error_code
    }
    fn take(r: Found) -> Option<mp::FindContextResult> {
        match r {
            Found::Context(r) => Some(r),
            Found::Find(_) | Found::Offline => None,
        }
    }
    fn query_frame(query: mp::SignedRecord, credential: mp::SignedRecord) -> F {
        F::FindContextQuery(mp::FederatedFindContextQuery {
            query: Some(query),
            credential: Some(credential),
        })
    }
    fn answer_frame(answer: mp::SignedRecord, credential: mp::SignedRecord) -> F {
        F::FindContextAnswer(mp::FederatedFindContextAnswer {
            answer: Some(answer),
            credential: Some(credential),
        })
    }
    fn answer_of(f: F) -> Option<(Option<mp::SignedRecord>, Option<mp::SignedRecord>)> {
        match f {
            F::FindContextAnswer(a) => Some((a.answer, a.credential)),
            _ => None,
        }
    }
    fn answer(
        hash: Vec<u8>,
        namespace: String,
        result: mp::FindContextResult,
    ) -> mp::FindContextAnswer {
        mp::FindContextAnswer {
            query_record_hash: hash,
            namespace,
            result: Some(result),
        }
    }
    fn parts(a: mp::FindContextAnswer) -> (Vec<u8>, String, Option<mp::FindContextResult>) {
        (a.query_record_hash, a.namespace, a.result)
    }
    fn local(self) -> Out {
        Out::LocalFindContextQuery(self)
    }
    fn remote(r: mp::FindContextResult) -> Out {
        Out::RemoteFindContextResult(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn requester() -> Option<mp::Requester> {
        Some(mp::Requester {
            entity: Some(mp::EntityRef {
                namespace: "hub".into(),
                entity_id: "will".into(),
            }),
            run_id: None,
        })
    }

    fn query() -> mp::FindQuery {
        mp::FindQuery {
            query_id: "q1".into(),
            requester: requester(),
            namespace: "bbs".into(),
            terms: vec!["alpha".into(), "beta".into()],
            deadline_unix_micros: 1,
            ..Default::default()
        }
    }

    fn record(text: &str) -> mp::FindRecord {
        mp::FindRecord {
            r#type: "bbs.message".into(),
            author: Some(mp::FindParticipant {
                entity: Some(mp::EntityRef {
                    namespace: "bbs".into(),
                    entity_id: "will".into(),
                }),
                ..Default::default()
            }),
            recorded_at_unix_micros: 1,
            excerpt: Some(mp::FindExcerpt {
                text: text.into(),
                offset_bytes: 0,
                original_bytes: text.len() as u32,
            }),
            ..Default::default()
        }
    }

    fn hit(text: &str) -> mp::FindHit {
        mp::FindHit {
            matched_terms: vec![0, 1],
            record: Some(record(text)),
        }
    }

    fn check(q: &mp::FindQuery, r: &mp::FindResult) -> Result<(), String> {
        check_result(q, r, &r.encode_to_vec())
    }

    #[test]
    fn queries_are_bounded_as_hub_bounds_them() {
        assert_eq!(check_query(&query()), Ok(()));
        let mut q = query();
        q.namespace = "Not A Namespace".into();
        assert!(check_query(&q).is_err());
        let mut q = query();
        q.terms = vec!["x".repeat(256); 16];
        q.participants = vec![
            mp::EntityRef {
                namespace: "bbs".into(),
                entity_id: "e".repeat(600),
            };
            16
        ];
        q.page_token = vec![0; 256];
        assert!(q.encoded_len() > MAX_QUERY_BYTES);
        assert_eq!(
            check_query(&q),
            Err(format!(
                "an encoded query is at most {MAX_QUERY_BYTES} bytes"
            ))
        );
        let mut q = query();
        q.requester = None;
        assert!(check_query(&q).is_err());
    }

    #[test]
    fn results_are_checked_against_their_query() {
        let q = query();
        let ok = mp::FindResult {
            query_id: "q1".into(),
            hits: vec![hit("alpha one")],
            ..Default::default()
        };
        assert_eq!(check(&q, &ok), Ok(()));

        let other = mp::FindResult {
            query_id: "q2".into(),
            ..ok.clone()
        };
        assert!(check(&q, &other).is_err());

        let mut bad = ok.clone();
        bad.hits[0].matched_terms = vec![0, 0];
        assert!(check(&q, &bad).is_err());
        bad.hits[0].matched_terms = vec![2];
        assert!(check(&q, &bad).is_err());
        bad.hits[0].matched_terms = vec![1];
        assert_eq!(
            check(&q, &bad),
            Err("a hit matches every term (D131)".into()),
            "a hit naming one term of two"
        );

        let mut anonymous = ok.clone();
        anonymous.hits[0].record.as_mut().unwrap().author = None;
        assert_eq!(check(&q, &anonymous), Err("author is required".into()));

        let failed = mp::FindResult {
            query_id: "q1".into(),
            error_code: "find_not_exposed".into(),
            hits: vec![hit("x")],
            ..Default::default()
        };
        assert!(check(&q, &failed).is_err());

        let many = mp::FindResult {
            query_id: "q1".into(),
            hits: vec![hit("a"); 11],
            ..Default::default()
        };
        assert_eq!(check(&q, &many), Err("more hits than page_size".into()));
    }

    #[test]
    fn the_text_cap_counts_the_received_bytes() {
        let mut q = query();
        q.max_text_bytes = 1024;
        let big = mp::FindResult {
            query_id: "q1".into(),
            hits: vec![
                hit(&"a".repeat(400)),
                hit(&"b".repeat(400)),
                hit(&"c".repeat(400)),
            ],
            ..Default::default()
        };
        assert_eq!(check(&q, &big), Err("result passes max_text_bytes".into()));
        // One record alone may pass the cap only if it would not fit even
        // without its excerpt.
        q.max_text_bytes = 100;
        let one = mp::FindResult {
            query_id: "q1".into(),
            hits: vec![hit(&"a".repeat(200))],
            ..Default::default()
        };
        assert!(check(&q, &one).is_err(), "fits without its excerpt");
        let mut wide = one.clone();
        wide.hits[0].record.as_mut().unwrap().note = "n".repeat(128);
        wide.hits[0].record.as_mut().unwrap().native_id = "i".repeat(100);
        assert_eq!(check(&q, &wide), Ok(()), "too wide even bare");

        // A padded encoding is refused: its received size is not the one
        // the cap was measured on.
        let ok = mp::FindResult {
            query_id: "q1".into(),
            ..Default::default()
        };
        let mut padded = ok.encode_to_vec();
        // Field 5 (searched_since) as a 10-byte varint zero.
        padded.extend_from_slice(&[
            0x28, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0,
        ]);
        assert_eq!(
            check_result(&q, &ok, &padded),
            Err("result is not minimally encoded".into())
        );
        // Fields this adapter does not know count toward the size, as Go's
        // proto.Size counts them.
        let mut unknown = ok.encode_to_vec();
        wire::put_bytes(&mut unknown, 99, b"later");
        assert_eq!(check_result(&q, &ok, &unknown), Ok(()));
    }

    #[test]
    fn a_result_out_of_bounds_is_answered_as_a_failure() {
        let mut q = query();
        q.max_text_bytes = 200;
        let ok = mp::FindResult {
            query_id: "q1".into(),
            hits: vec![hit("alpha")],
            ..Default::default()
        };
        assert_eq!(within_bounds(&q, ok.clone()), ok);
        let big = mp::FindResult {
            query_id: "q1".into(),
            hits: vec![hit(&"a".repeat(150)), hit(&"b".repeat(150))],
            ..Default::default()
        };
        let failed = within_bounds(&q, big);
        assert_eq!(
            (failed.query_id.as_str(), failed.error_code.as_str()),
            ("q1", "invalid_message")
        );
        assert!(failed.hits.is_empty());
        assert_eq!(check(&q, &failed), Ok(()), "the failure itself fits");
    }

    #[test]
    fn context_results_are_checked() {
        let q = mp::FindContextQuery {
            query_id: "c1".into(),
            requester: requester(),
            namespace: "bbs".into(),
            cursor: vec![1],
            page_size: 2,
            deadline_unix_micros: 1,
            ..Default::default()
        };
        assert_eq!(check_context_query(&q), Ok(()));
        let ok = mp::FindContextResult {
            query_id: "c1".into(),
            records: vec![record("a"), record("b")],
            ..Default::default()
        };
        assert_eq!(check_context_result(&q, &ok, &ok.encode_to_vec()), Ok(()));
        let mut many = ok.clone();
        many.records.push(record("c"));
        assert!(check_context_result(&q, &many, &many.encode_to_vec()).is_err());
    }
}
