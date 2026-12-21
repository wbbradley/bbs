//! D134 group reads: the bounds Hub's `internal/groupread` puts on group
//! queries and on the results that answer them. The adapter checks every
//! query it signs and every answer it accepts; BBS checks every result the
//! adapter returns before it shows it. Strict decoding comes first; these are
//! the semantic bounds decoding cannot express. Which groups a home discloses
//! is its own policy, not checked here.

use std::collections::HashSet;

use prost::Message as _;

use crate::hub_proto::msgproto_v1 as mp;
use mp::group_query::Query;
use mp::group_result::Result as R;

/// The capability both hellos list, BBS's and the relay's, for group frames.
pub const CAPABILITY: &str = "group-read.v1";

/// `GroupHistoryQuery.page_size` 0.
pub const DEFAULT_PAGE_SIZE: usize = 10;
/// History records per page, and groups per `GroupList`.
pub const MAX_PAGE_SIZE: u32 = 50;
pub const MAX_PARTIES: usize = 200;
/// D127: members, and separately write grants.
pub const MAX_GROUP_MEMBERS: u32 = 256;
pub const MAX_TOKEN_BYTES: usize = 256;
/// An encoded `GroupQuery`.
pub const MAX_QUERY_BYTES: usize = 1 << 10;
/// A signed `GroupAnswer` payload.
pub const MAX_ANSWER_BYTES: usize = 96 << 10;
pub const MAX_DESCRIPTOR_BYTES: usize = 8 << 10;
pub const MAX_BODY_BYTES: usize = 64 << 10;
pub const MAX_CONTENT_TYPE: usize = 128;
pub const MAX_DETAIL_BYTES: usize = 1024;
/// How far ahead of now a query's deadline may be.
pub const MAX_DEADLINE_MICROS: i64 = 30_000_000;

/// Signed refusals, a closed set for `GroupResult.error_code` (D108).
pub const NOT_EXPOSED: &str = "group_not_exposed";
pub const NOT_FOUND: &str = "not_found";
pub const INVALID_ARGUMENT: &str = "invalid_argument";
pub const INVALID_CURSOR: &str = "invalid_cursor";
pub const STORAGE_UNAVAILABLE: &str = "storage_unavailable";
pub const REFUSALS: [&str; 5] = [
    NOT_EXPOSED,
    NOT_FOUND,
    INVALID_ARGUMENT,
    INVALID_CURSOR,
    STORAGE_UNAVAILABLE,
];

/// The destination lacks group-read.v1.
pub const UNSUPPORTED: &str = "group_unsupported";
/// No answer before the query's deadline.
pub const TIMEOUT: &str = "group_timeout";
/// The adapter isn't connected to the relay (the adapter's own code, as for
/// find).
pub const RELAY_UNAVAILABLE: &str = "relay_unavailable";
/// The relay's `GroupUnavailable` codes, the requester's own
/// `group_timeout`, and the adapter's `relay_unavailable`. None is a signed
/// refusal, so in `remote_group_result`, where both travel in one
/// `error_code`, a relay's error can't pass for a home's refusal.
pub const RELAY_CODES: [&str; 12] = [
    "namespace_unknown",
    "home_offline",
    UNSUPPORTED,
    "queue_full",
    "invalid_signature",
    "invalid_credential",
    "key_revoked",
    "route_not_authorized",
    "invalid_message",
    "frame_too_large",
    TIMEOUT,
    RELAY_UNAVAILABLE,
];

/// A history page size: 0 is the default; clamped to the maximum.
pub fn page_size(n: u32) -> usize {
    if n == 0 {
        DEFAULT_PAGE_SIZE
    } else {
        n.min(MAX_PAGE_SIZE) as usize
    }
}

/// An opaque ID: `[A-Za-z0-9_-]{1,128}`.
pub fn valid_id(s: &str) -> bool {
    (1..=128).contains(&s.len()) && s.bytes().all(id_byte)
}

fn id_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

/// A namespace: `[a-z][a-z0-9-]{0,62}` (Hub's `config.ValidNamespace`).
pub fn valid_namespace(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=63).contains(&b.len())
        && b[0].is_ascii_lowercase()
        && b.iter()
            .all(|&c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

/// An entity path as federation accepts it (Hub's `config.ValidEntityID`).
pub fn valid_entity_id(s: &str) -> bool {
    s.len() <= 128
        && s.split('/')
            .all(|part| !part.is_empty() && part.bytes().all(id_byte))
}

fn check_ref(what: &str, e: Option<&mp::EntityRef>) -> Result<(), String> {
    let Some(e) = e else {
        return Err(format!("{what} is required"));
    };
    if !valid_namespace(&e.namespace) || !valid_entity_id(&e.entity_id) {
        return Err(format!(
            "{what} {}@{} is not a valid entity",
            e.entity_id, e.namespace
        ));
    }
    Ok(())
}

fn check_group(g: Option<&mp::EntityRef>, ns: &str) -> Result<(), String> {
    check_ref("group", g)?;
    let g = g.expect("checked");
    if g.namespace != ns {
        return Err(format!(
            "group {}@{} is not in the query's namespace {ns}",
            g.entity_id, g.namespace
        ));
    }
    Ok(())
}

fn check_token(t: &[u8]) -> Result<(), String> {
    if t.len() > MAX_TOKEN_BYTES {
        return Err(format!("a page token is at most {MAX_TOKEN_BYTES} bytes"));
    }
    Ok(())
}

/// Hub's `CheckQuery`: a query's bounds, decided from the query alone. `now`
/// is the checker's clock in Unix microseconds; a deadline more than 30
/// seconds past it is refused.
pub fn check_query(q: &mp::GroupQuery, now: i64) -> Result<(), String> {
    if !valid_id(&q.query_id) {
        return Err("query_id is invalid".into());
    }
    if q.requester
        .as_ref()
        .is_none_or(|r| !valid_namespace(&r.namespace))
    {
        return Err("requester is missing or malformed".into());
    }
    if !valid_namespace(&q.namespace) {
        return Err(format!("namespace {:?} is invalid", q.namespace));
    }
    if q.deadline_unix_micros <= 0 {
        return Err("deadline is required".into());
    }
    if q.deadline_unix_micros > now + MAX_DEADLINE_MICROS {
        return Err("deadline is more than 30 seconds ahead".into());
    }
    if q.encoded_len() > MAX_QUERY_BYTES {
        return Err(format!(
            "an encoded query is at most {MAX_QUERY_BYTES} bytes"
        ));
    }
    match &q.query {
        Some(Query::Groups(g)) => {
            if let Some(m) = &g.member_namespace
                && !valid_namespace(m)
            {
                return Err(format!("member_namespace {m:?} is invalid"));
            }
            check_token(&g.page_token)
        }
        Some(Query::Info(i)) => {
            check_group(i.group.as_ref(), &q.namespace)?;
            check_token(&i.page_token)
        }
        Some(Query::History(h)) => {
            check_group(h.group.as_ref(), &q.namespace)?;
            if h.page_size > MAX_PAGE_SIZE {
                return Err(format!("page_size is at most {MAX_PAGE_SIZE}"));
            }
            check_token(&h.page_token)
        }
        None => Err("query is required".into()),
    }
}

/// Hub's `CheckAnswer`: the answer binds the query record (`hash`) and
/// namespace, and its result passes [`check_result`]. `size` is the answer
/// payload's length as received. The signer's authority is the caller's to
/// check.
pub fn check_answer(
    q: &mp::GroupQuery,
    hash: &[u8],
    a: &mp::GroupAnswer,
    size: usize,
) -> Result<(), String> {
    if size > MAX_ANSWER_BYTES {
        return Err(format!(
            "a signed answer is at most {MAX_ANSWER_BYTES} bytes"
        ));
    }
    if a.query_record_hash != hash {
        return Err("answer binds another query record".into());
    }
    if a.namespace != q.namespace {
        return Err("answer is for another namespace".into());
    }
    match &a.result {
        Some(r) => check_result(q, r, false),
        None => Err("result is required".into()),
    }
}

/// Hub's `CheckResult`: the query ID, exactly one of a result of the query's
/// kind or a refusal from the closed set, and the result's bounds. A page
/// with a `next_page_token` is never empty. With `relayed`, as BBS reads
/// `remote_group_result`, [`RELAY_CODES`] are also accepted.
pub fn check_result(q: &mp::GroupQuery, r: &mp::GroupResult, relayed: bool) -> Result<(), String> {
    if r.query_id != q.query_id {
        return Err("result answers another query".into());
    }
    if r.detail.len() > MAX_DETAIL_BYTES {
        return Err("detail is too long".into());
    }
    if r.next_page_token.len() > MAX_TOKEN_BYTES {
        return Err(format!(
            "next_page_token is at most {MAX_TOKEN_BYTES} bytes"
        ));
    }
    if !r.error_code.is_empty() {
        let relay = relayed && RELAY_CODES.contains(&r.error_code.as_str());
        if !relay && !REFUSALS.contains(&r.error_code.as_str()) {
            return Err(format!(
                "error_code {:?} is not a group refusal",
                r.error_code
            ));
        }
        if r.result.is_some() || !r.next_page_token.is_empty() {
            return Err("a refusal carries no result".into());
        }
        if r.error_code == NOT_FOUND && matches!(q.query, Some(Query::Groups(_))) {
            return Err("a group listing is a list, possibly empty, never not_found".into());
        }
        return Ok(());
    }
    let more = !r.next_page_token.is_empty();
    match (&q.query, &r.result) {
        (Some(Query::Groups(_)), Some(R::Groups(l))) => check_list(q, l, more),
        (Some(Query::Groups(_)), _) => Err("result is not a group list".into()),
        (Some(Query::Info(i)), Some(R::Info(info))) => check_info(i, info, more),
        (Some(Query::Info(_)), _) => Err("result is not group info".into()),
        (Some(Query::History(h)), Some(R::History(hist))) => check_history(h, hist, more),
        (Some(Query::History(_)), _) => Err("result is not group history".into()),
        (None, _) => Err("query is required".into()),
    }
}

const EMPTY_PAGE: &str = "a page with next_page_token has at least one entry";

fn check_descriptor(d: Option<&mp::EntityDescriptor>, ns: &str) -> Result<(), String> {
    let Some(d) = d else {
        return Err("group descriptor is required".into());
    };
    check_group(d.entity.as_ref(), ns)?;
    if d.kind != "group" {
        let e = d.entity.as_ref().expect("checked");
        return Err(format!("{}@{} is not a group", e.entity_id, e.namespace));
    }
    if d.encoded_len() > MAX_DESCRIPTOR_BYTES {
        return Err(format!(
            "a descriptor is at most {MAX_DESCRIPTOR_BYTES} bytes"
        ));
    }
    Ok(())
}

fn check_party(p: &mp::GroupParty) -> Result<(), String> {
    check_ref("party", p.entity.as_ref())?;
    if !p.member && !p.write {
        return Err("a party is a member, holds a write grant, or both".into());
    }
    Ok(())
}

fn key(e: &mp::EntityRef) -> (&str, &str) {
    (&e.namespace, &e.entity_id)
}

fn check_list(q: &mp::GroupQuery, l: &mp::GroupList, more: bool) -> Result<(), String> {
    if l.groups.len() > MAX_PAGE_SIZE as usize {
        return Err(format!("at most {MAX_PAGE_SIZE} groups per page"));
    }
    if l.groups.is_empty() && more {
        return Err(EMPTY_PAGE.into());
    }
    let requester = q.requester.as_ref().map(|r| r.namespace.as_str());
    // Filtered to the requester's own namespace, every group has at least
    // one requester member. A filter naming another can't be checked here.
    let own = match &q.query {
        Some(Query::Groups(g)) => {
            g.member_namespace.is_some() && g.member_namespace.as_deref() == requester
        }
        _ => false,
    };
    let mut last: Option<&str> = None;
    for g in &l.groups {
        check_descriptor(g.group.as_ref(), &q.namespace)?;
        let id = g
            .group
            .as_ref()
            .and_then(|d| d.entity.as_ref())
            .map(|e| e.entity_id.as_str())
            .expect("checked");
        if last.is_some_and(|l| id <= l) {
            return Err("groups are not in group ID order".into());
        }
        last = Some(id);
        if g.member_count > MAX_GROUP_MEMBERS || g.requester_members.len() > g.member_count as usize
        {
            return Err(format!(
                "a group has at most {MAX_GROUP_MEMBERS} members, requester members among them"
            ));
        }
        if own && g.requester_members.is_empty() {
            return Err("a group outside the member_namespace filter".into());
        }
        for m in &g.requester_members {
            check_party(m)?;
            let ns = m.entity.as_ref().map(|e| e.namespace.as_str());
            if !m.member || ns != requester {
                return Err(
                    "requester_members holds only the requester namespace's members".into(),
                );
            }
        }
    }
    Ok(())
}

fn check_info(q: &mp::GroupInfoQuery, info: &mp::GroupInfo, more: bool) -> Result<(), String> {
    let first = q.page_token.is_empty();
    if first != info.group.is_some() {
        return Err("the descriptor comes on the first page only".into());
    }
    if !first && info.open_thread_replies {
        return Err("open_thread_replies comes on the first page only".into());
    }
    if first {
        let ns = q.group.as_ref().map(|g| g.namespace.as_str()).unwrap_or("");
        check_descriptor(info.group.as_ref(), ns)?;
        if info.group.as_ref().and_then(|d| d.entity.as_ref()) != q.group.as_ref() {
            return Err("descriptor is for another group".into());
        }
    }
    if info.parties.len() > MAX_PARTIES {
        return Err(format!("at most {MAX_PARTIES} parties per page"));
    }
    if info.parties.is_empty() && more {
        return Err(EMPTY_PAGE.into());
    }
    for (i, p) in info.parties.iter().enumerate() {
        check_party(p)?;
        if i > 0 {
            let prev = info.parties[i - 1].entity.as_ref().expect("checked");
            if key(prev) >= key(p.entity.as_ref().expect("checked")) {
                return Err("parties are not in (namespace, entity) order".into());
            }
        }
    }
    Ok(())
}

fn check_message_ref(what: &str, m: Option<&mp::MessageRef>, required: bool) -> Result<(), String> {
    match m {
        None if required => Err(format!("{what} is required")),
        None => Ok(()),
        Some(m) if !valid_namespace(&m.namespace) || !valid_id(&m.message_id) => {
            Err(format!("{what} is invalid"))
        }
        Some(_) => Ok(()),
    }
}

/// The content type rule a home applies on send.
fn printable_ascii(s: &str) -> bool {
    s.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

fn check_history(
    q: &mp::GroupHistoryQuery,
    h: &mp::GroupHistory,
    more: bool,
) -> Result<(), String> {
    if h.records.len() > page_size(q.page_size) {
        return Err("more records than page_size".into());
    }
    // A home that ignores message answers a page instead of the one record.
    if let Some(m) = &q.message
        && (h.records.len() > 1
            || more
            || h.records.len() == 1 && h.records[0].id.as_ref() != Some(m))
    {
        return Err("answer to a message lookup is not just that record".into());
    }
    if h.records.is_empty() && more {
        return Err(EMPTY_PAGE.into());
    }
    let mut seen = HashSet::new();
    for r in &h.records {
        check_message_ref("record ID", r.id.as_ref(), true)?;
        let id = r.id.as_ref().expect("checked");
        if !seen.insert((id.namespace.as_str(), id.message_id.as_str())) {
            return Err("a record repeats within the page".into());
        }
        check_message_ref("in_reply_to", r.in_reply_to.as_ref(), false)?;
        if r.authored_at_unix_micros <= 0 {
            return Err("authored time is required".into());
        }
        let Some(s) = &r.original_sender else {
            return Err("original sender is required".into());
        };
        if r.body.len() > MAX_BODY_BYTES {
            return Err(format!("a body is at most {MAX_BODY_BYTES} bytes"));
        }
        if r.content_type.is_empty()
            || r.content_type.len() > MAX_CONTENT_TYPE
            || !printable_ascii(&r.content_type)
        {
            return Err(format!(
                "content type is 1 to {MAX_CONTENT_TYPE} printable ASCII bytes"
            ));
        }
        check_ref("original sender", s.entity.as_ref())?;
        if !valid_id(&s.address_id) || s.run_id.as_deref().is_some_and(|r| !valid_id(r)) {
            return Err("original sender's address or run ID is invalid".into());
        }
        check_thread(q.group.as_ref(), r)?;
        crate::cc::check_list("cc", &r.cc, &[Some(s)])?;
        if r.cc
            .iter()
            .any(|a| a.entity.is_some() && a.entity == q.group)
        {
            return Err("cc names the group".into());
        }
    }
    Ok(())
}

/// Hub's `checkThread` (D133): a record's thread names the group asked
/// about and another message as root, and a notice has none. A record
/// whose thread the home couldn't read carries none.
fn check_thread(group: Option<&mp::EntityRef>, r: &mp::GroupHistoryRecord) -> Result<(), String> {
    let Some(t) = &r.thread else {
        return Ok(());
    };
    if r.thread_unknown {
        return Err("a record with a thread cannot have an unknown thread".into());
    }
    let (Some(g), Some(root)) = (&t.group, &t.root) else {
        return Err("thread group and root are required".into());
    };
    if !valid_namespace(&g.namespace) || !valid_entity_id(&g.entity_id) {
        return Err("invalid thread group reference".into());
    }
    if !valid_namespace(&root.namespace) || !valid_id(&root.message_id) {
        return Err("invalid thread root reference".into());
    }
    let same = |e: &mp::EntityRef| {
        group.is_some_and(|q| q.namespace == e.namespace && q.entity_id == e.entity_id)
    };
    if !same(g) {
        return Err("a record's thread is in another group".into());
    }
    if r.id
        .as_ref()
        .is_some_and(|id| id.namespace == root.namespace && id.message_id == root.message_id)
    {
        return Err("a record cannot be its own thread root".into());
    }
    if r.original_sender
        .as_ref()
        .and_then(|s| s.entity.as_ref())
        .is_some_and(same)
    {
        return Err("a notice has no thread".into());
    }
    Ok(())
}

/// Hub's `InfoPages`: a group's whole `GroupInfo` answer as its pages come,
/// each of which passed [`check_result`]. Entries stay in order across
/// pages, and at most 256 are members and 256 hold write grants, so a home
/// can't make a requester follow pages without end.
#[derive(Default)]
pub struct InfoPages {
    last: Option<(String, String)>,
    members: u32,
    grants: u32,
}

impl InfoPages {
    /// Check one more page.
    pub fn add(&mut self, info: &mp::GroupInfo) -> Result<(), String> {
        for p in &info.parties {
            let e = p.entity.as_ref().ok_or("party is required")?;
            let k = (e.namespace.clone(), e.entity_id.clone());
            if self.last.as_ref().is_some_and(|l| *l >= k) {
                return Err("parties are not in (namespace, entity) order across pages".into());
            }
            self.last = Some(k);
            self.members += u32::from(p.member);
            self.grants += u32::from(p.write);
            if self.members > MAX_GROUP_MEMBERS || self.grants > MAX_GROUP_MEMBERS {
                return Err(format!(
                    "a group has at most {MAX_GROUP_MEMBERS} members and {MAX_GROUP_MEMBERS} write grants"
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
