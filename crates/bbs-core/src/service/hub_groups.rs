//! D134: Hub groups, for BBS people and agents. BBS keeps no view of them:
//! each call asks the groups' homes, as this installation (the namespace's
//! home requester), through the integration that reaches them, as find
//! does. What a home shares is its own policy, so every caller sees the same
//! groups; a person posts as themself or one of their agents, an agent only
//! as itself.
//!
//! Planning runs here under the database lock; the server asks the
//! adapters, then shapes each checked answer here for the web UI.

use std::collections::HashMap;

use anyhow::Result;
use rusqlite::{Connection, params_from_iter};

use super::find::{Enrolled, RELAY_UNAVAILABLE};
use super::integration::{InvalidRequest, Reach, reach};
use super::{Caller, Ctx, with_ctx};
use crate::db::{self, integration as store};
use crate::entity::EntityKind;
use crate::groupread::{self, InfoPages};
use crate::hub_proto::msgproto_v1 as mp;
use crate::proto;
use mp::group_query::Query;
use mp::group_result::Result as R;
use proto::FindOutcome as O;

/// The most namespaces one `HubGroups` call asks.
pub const MAX_NAMESPACES: usize = 8;
/// How long a group's home has to answer (Hub's `GroupDeadline`).
pub const DEADLINE: chrono::Duration = chrono::Duration::seconds(10);
/// The most posts whose states one call reads.
pub const MAX_POST_STATES: usize = 50;

fn bad(detail: impl Into<String>) -> anyhow::Error {
    InvalidRequest(detail.into()).into()
}

/// The caller: a person or an agent. Every caller sees the same groups.
fn caller_of(ctx: &Ctx) -> Result<db::Principal> {
    ctx.actor()
}

/// The entities the caller may post as, each with its BBS name: a person
/// and each of their agents, or an agent itself.
pub type Mine = HashMap<String, String>;

fn mine(ctx: &Ctx, me: &db::Principal) -> Result<Mine> {
    let mut out = Mine::new();
    if me.kind != db::Kind::Human {
        if let Some(id) = db::native_entity_id(ctx.conn, EntityKind::Agent, me.id)? {
            out.insert(id, me.name.clone());
        }
        return Ok(out);
    }
    if let Some(id) = db::native_entity_id(ctx.conn, EntityKind::Human, me.id)? {
        out.insert(id, me.name.clone());
    }
    for a in db::owned_live_agents(ctx.conn, me.id)? {
        if let Some(id) = db::native_entity_id(ctx.conn, EntityKind::Agent, a.id)? {
            out.insert(id, a.name);
        }
    }
    Ok(out)
}

// ---- page tokens ------------------------------------------------------------
//
// A home's page token is opaque bytes; the web UI gets it as base64url
// text. A listing's token also carries the last group ID of its page, so
// the next page is checked against it (Hub's `ListPages`) with no state
// kept here. `.` never occurs in an entity ID, so it separates the two.

fn b64(b: &[u8]) -> String {
    data_encoding::BASE64URL_NOPAD.encode(b)
}

fn unb64(s: &str) -> Result<Vec<u8>> {
    let b = data_encoding::BASE64URL_NOPAD
        .decode(s.as_bytes())
        .map_err(|_| bad("page_token is not one this server gave"))?;
    if b.len() > groupread::MAX_TOKEN_BYTES {
        return Err(bad("page_token is not one this server gave"));
    }
    Ok(b)
}

fn list_token(last: &str, token: &[u8]) -> String {
    format!("{last}.{}", b64(token))
}

fn parse_list_token(s: &str) -> Result<(String, Vec<u8>)> {
    let (last, token) = s
        .split_once('.')
        .ok_or_else(|| bad("page_token is not one this server gave"))?;
    if !groupread::valid_entity_id(last) {
        return Err(bad("page_token is not one this server gave"));
    }
    Ok((last.to_string(), unb64(token)?))
}

/// Hub's `ListPages`: group IDs keep rising across a listing's pages, so a
/// home can't repeat groups or go back between pages.
#[derive(Default)]
pub struct ListPages {
    last: String,
}

impl ListPages {
    /// Pages after one that ended with group `last`.
    pub fn after(last: String) -> Self {
        ListPages { last }
    }

    /// Check one more page.
    pub fn add(&mut self, l: &mp::GroupList) -> Result<(), String> {
        for g in &l.groups {
            let id = g
                .group
                .as_ref()
                .and_then(|d| d.entity.as_ref())
                .map(|e| e.entity_id.as_str())
                .unwrap_or_default();
            if id <= self.last.as_str() {
                return Err("groups are not in group ID order across pages".into());
            }
            self.last = id.to_string();
        }
        Ok(())
    }
}

// ---- routing ----------------------------------------------------------------

/// How a namespace is reached: through an integration, or not, with the
/// outcome, code and detail to report. A home requester names no entity, so
/// an integration that doesn't publish this installation's entities still
/// carries group reads.
fn route(
    conn: &Connection,
    namespace: &str,
    listed: Option<&str>,
) -> Result<Result<String, (O, String, String)>> {
    Ok(match reach(conn, namespace, listed)? {
        Reach::Via(i) | Reach::NotPublishing(i) => Ok(i),
        Reach::NoIntegration => Err((
            O::Error,
            "namespace_unknown".into(),
            format!("namespace {namespace} is not reached: no integration is enabled"),
        )),
        Reach::Several => Err((
            O::Error,
            "namespace_unknown".into(),
            format!("namespace {namespace} is not reached: several integrations are enabled"),
        )),
        Reach::Unusable(i) => Err((
            O::Offline,
            RELAY_UNAVAILABLE.into(),
            format!(
                "integration {i}, which reaches namespace {namespace}, is disabled or has no credential"
            ),
        )),
    })
}

fn query(ctx: &Ctx, local: &str, namespace: &str, q: Query) -> mp::GroupQuery {
    mp::GroupQuery {
        query_id: db::new_message_id(),
        requester: Some(mp::HomeRequester {
            namespace: local.to_string(),
        }),
        namespace: namespace.to_string(),
        deadline_unix_micros: (ctx.now + DEADLINE).timestamp_micros(),
        query: Some(q),
    }
}

/// The outcome of an answer's error code, as find's: codes from the way
/// there say why no home answered; a home's own refusal is its outcome.
pub fn error_outcome(code: &str) -> O {
    match code {
        groupread::UNSUPPORTED => O::Unsupported,
        "home_offline" | RELAY_UNAVAILABLE => O::Offline,
        groupread::TIMEOUT => O::TimedOut,
        groupread::NOT_EXPOSED => O::NotExposed,
        _ => O::Error,
    }
}

/// `r` checked against `q` as BBS reads `remote_group_result`: Hub's
/// `CheckResult`, also accepting the relay's codes. A result that fails is
/// replaced by an `invalid_message` error.
pub fn checked(q: &mp::GroupQuery, r: mp::GroupResult) -> mp::GroupResult {
    match groupread::check_result(q, &r, true) {
        Ok(()) => r,
        Err(e) => failed(
            q,
            "invalid_message",
            format!("the answer is malformed: {e}"),
        ),
    }
}

/// A failed result for `q`.
pub fn failed(q: &mp::GroupQuery, code: &str, detail: String) -> mp::GroupResult {
    mp::GroupResult {
        query_id: q.query_id.clone(),
        error_code: code.to_string(),
        detail,
        ..Default::default()
    }
}

fn hub_entity(e: Option<&mp::EntityRef>) -> Option<proto::HubEntity> {
    e.map(|e| proto::HubEntity {
        namespace: e.namespace.clone(),
        entity_id: e.entity_id.clone(),
    })
}

fn party(p: &mp::GroupParty, local: &str, mine: &Mine) -> proto::HubParty {
    let sender = p
        .entity
        .as_ref()
        .filter(|e| e.namespace == local)
        .and_then(|e| mine.get(&e.entity_id))
        .cloned()
        .unwrap_or_default();
    proto::HubParty {
        entity: hub_entity(p.entity.as_ref()),
        member: p.member,
        write: p.write,
        sender,
    }
}

fn summary(
    d: Option<&mp::EntityDescriptor>,
    member_count: u32,
    members: &[mp::GroupParty],
    local: &str,
    mine: &Mine,
) -> proto::HubGroupSummary {
    proto::HubGroupSummary {
        group: hub_entity(d.and_then(|d| d.entity.as_ref())),
        display_name: d.map(|d| d.display_name.clone()).unwrap_or_default(),
        description: d.map(|d| d.description.clone()).unwrap_or_default(),
        member_count,
        bbs_members: members.iter().map(|p| party(p, local, mine)).collect(),
    }
}

// ---- HubGroups --------------------------------------------------------------

/// One namespace to ask.
#[derive(Debug)]
pub struct Ask {
    pub slot: usize,
    pub integration: String,
    pub query: mp::GroupQuery,
    /// The last group ID of the page before, for a next page.
    pub after: Option<String>,
}

/// A checked `HubGroups` call: the response with the namespaces not asked
/// already filled, and the queries to ask.
pub struct GroupsPlan {
    pub response: proto::HubGroupsResponse,
    pub asks: Vec<Ask>,
    pub local: String,
    pub mine: Mine,
    /// The caller's BBS name.
    pub me: String,
}

pub fn groups_plan(
    conn: &mut Connection,
    caller: &Caller,
    req: &proto::HubGroupsRequest,
    enrolled: &Enrolled,
) -> Result<GroupsPlan> {
    with_ctx(conn, caller, |ctx| {
        let me = caller_of(ctx)?;
        let local = db::namespace(ctx.conn)?;
        let mut response = proto::HubGroupsResponse::default();
        // (namespace, Hub page token, last group ID before it)
        let mut names: Vec<(String, Vec<u8>, Option<String>)> = Vec::new();
        if !req.namespace.is_empty() || !req.page_token.is_empty() {
            if req.namespace.is_empty() || req.page_token.is_empty() || !req.after.is_empty() {
                return Err(bad(
                    "a next page needs namespace and page_token, and no after",
                ));
            }
            if !groupread::valid_namespace(&req.namespace) || req.namespace == local {
                return Err(bad(format!("{:?} is not another namespace", req.namespace)));
            }
            let (last, token) = parse_list_token(&req.page_token)?;
            names.push((req.namespace.clone(), token, Some(last)));
        } else {
            if !req.after.is_empty() && !groupread::valid_namespace(&req.after) {
                return Err(bad(format!("after {:?} is not a namespace", req.after)));
            }
            let mut rest = enrolled
                .listed
                .keys()
                .filter(|n| **n != local && n.as_str() > req.after.as_str());
            for n in rest.by_ref().take(MAX_NAMESPACES) {
                names.push((n.clone(), Vec::new(), None));
            }
            if rest.next().is_some() {
                response.next_after = names.last().map(|n| n.0.clone()).unwrap_or_default();
            }
            let usable = db::integration::usable(ctx.conn)?;
            response.enrolled_unknown = enrolled
                .unlisted
                .iter()
                .filter(|i| usable.iter().any(|(u, _)| u == *i))
                .cloned()
                .collect();
        }
        let mut asks = Vec::new();
        for (slot, (n, token, after)) in names.into_iter().enumerate() {
            let mut out = proto::HubGroupsNamespace {
                namespace: n.clone(),
                ..Default::default()
            };
            let listed = enrolled.listed.get(&n).map(String::as_str);
            match route(ctx.conn, &n, listed)? {
                Ok(integration) => {
                    // Until its answer comes; left only if the read itself failed.
                    out.set_outcome(O::Error);
                    out.error_code = INTERNAL.into();
                    out.detail = "this server's read failed".into();
                    let q = query(
                        ctx,
                        &local,
                        &n,
                        Query::Groups(mp::GroupsQuery {
                            member_namespace: None,
                            page_token: token,
                        }),
                    );
                    asks.push(Ask {
                        slot,
                        integration,
                        query: q,
                        after,
                    });
                }
                Err((outcome, code, detail)) => {
                    out.set_outcome(outcome);
                    out.error_code = code;
                    out.detail = detail;
                }
            }
            response.namespaces.push(out);
        }
        Ok(GroupsPlan {
            response,
            asks,
            mine: mine(ctx, &me)?,
            local,
            me: me.name,
        })
    })
}

/// Fill a namespace's slot with its home's answer to `ask`.
pub fn fill_groups(
    slot: &mut proto::HubGroupsNamespace,
    ask: &Ask,
    r: mp::GroupResult,
    local: &str,
    mine: &Mine,
) {
    let mut r = checked(&ask.query, r);
    if let (Some(R::Groups(l)), Some(after)) = (&r.result, &ask.after)
        && let Err(e) = ListPages::after(after.clone()).add(l)
    {
        r = failed(
            &ask.query,
            "invalid_message",
            format!("the answer is malformed: {e}"),
        );
    }
    slot.error_code = r.error_code.clone();
    slot.detail = r.detail.clone();
    slot.groups.clear();
    slot.next_page_token.clear();
    if !r.error_code.is_empty() {
        slot.set_outcome(error_outcome(&r.error_code));
        return;
    }
    let Some(R::Groups(l)) = r.result else {
        slot.set_outcome(O::Error);
        return;
    };
    slot.groups = l
        .groups
        .iter()
        .map(|g| {
            summary(
                g.group.as_ref(),
                g.member_count,
                &g.requester_members,
                local,
                mine,
            )
        })
        .collect();
    let last = l
        .groups
        .last()
        .and_then(|g| g.group.as_ref())
        .and_then(|d| d.entity.as_ref());
    match last {
        Some(last) if !r.next_page_token.is_empty() => {
            slot.next_page_token = list_token(&last.entity_id, &r.next_page_token);
            slot.set_outcome(O::More);
        }
        _ => slot.set_outcome(O::Complete),
    }
}

// ---- HubGroup and HubGroupHistory -----------------------------------------

/// A checked per-group read: the integration to ask and the query, or why
/// it can't be asked.
// One per call, so the larger variant costs nothing worth boxing.
#[allow(clippy::large_enum_variant)]
pub enum GroupPlan {
    Ask {
        integration: String,
        query: mp::GroupQuery,
        local: String,
        mine: Mine,
        /// The caller's BBS name.
        me: String,
    },
    No(O, String, String),
}

fn group_ref(g: Option<&proto::HubEntity>, local: &str) -> Result<mp::EntityRef> {
    let Some(g) = g else {
        return Err(bad("group is required"));
    };
    if !groupread::valid_namespace(&g.namespace) || !groupread::valid_entity_id(&g.entity_id) {
        return Err(bad(format!(
            "{}@{} is not a valid group",
            g.entity_id, g.namespace
        )));
    }
    if g.namespace == local {
        return Err(bad(format!(
            "{}@{} is in this installation's namespace; BBS groups are not Hub groups",
            g.entity_id, g.namespace
        )));
    }
    Ok(mp::EntityRef {
        namespace: g.namespace.clone(),
        entity_id: g.entity_id.clone(),
    })
}

fn group_plan(
    conn: &mut Connection,
    caller: &Caller,
    enrolled: &Enrolled,
    group: Option<&proto::HubEntity>,
    make: impl FnOnce(mp::EntityRef) -> Result<Query>,
) -> Result<GroupPlan> {
    with_ctx(conn, caller, |ctx| {
        let me = caller_of(ctx)?;
        let local = db::namespace(ctx.conn)?;
        let g = group_ref(group, &local)?;
        let ns = g.namespace.clone();
        let q = make(g)?;
        let listed = enrolled.listed.get(&ns).map(String::as_str);
        Ok(match route(ctx.conn, &ns, listed)? {
            Ok(integration) => GroupPlan::Ask {
                integration,
                query: query(ctx, &local, &ns, q),
                mine: mine(ctx, &me)?,
                local,
                me: me.name,
            },
            Err((o, code, detail)) => GroupPlan::No(o, code, detail),
        })
    })
}

fn token(s: &str) -> Result<Vec<u8>> {
    if s.is_empty() {
        Ok(Vec::new())
    } else {
        unb64(s)
    }
}

pub fn group_info_plan(
    conn: &mut Connection,
    caller: &Caller,
    req: &proto::HubGroupRequest,
    enrolled: &Enrolled,
) -> Result<GroupPlan> {
    if req.senders && !req.page_token.is_empty() {
        return Err(bad("senders reads from the first page: send no page_token"));
    }
    group_plan(conn, caller, enrolled, req.group.as_ref(), |g| {
        Ok(Query::Info(mp::GroupInfoQuery {
            group: Some(g),
            page_token: token(&req.page_token)?,
        }))
    })
}

pub fn history_plan(
    conn: &mut Connection,
    caller: &Caller,
    req: &proto::HubGroupHistoryRequest,
    enrolled: &Enrolled,
) -> Result<GroupPlan> {
    if req.page_size > groupread::MAX_PAGE_SIZE {
        return Err(bad(format!(
            "page_size is at most {}",
            groupread::MAX_PAGE_SIZE
        )));
    }
    group_plan(conn, caller, enrolled, req.group.as_ref(), |g| {
        Ok(Query::History(mp::GroupHistoryQuery {
            group: Some(g),
            page_size: req.page_size,
            page_token: token(&req.page_token)?,
            message: None,
        }))
    })
}

/// Everything the caller may post as: the caller, then their own agents by
/// name.
fn everyone(mine: &Mine, me: &str) -> Vec<String> {
    let mut all: Vec<String> = mine.values().filter(|n| *n != me).cloned().collect();
    all.sort_by_key(|n| n.to_lowercase());
    all.insert(0, me.to_string());
    all
}

/// A group page for the web UI from its home's answer to `q`.
pub fn info_response(
    q: &mp::GroupQuery,
    r: mp::GroupResult,
    local: &str,
    mine: &Mine,
) -> proto::HubGroupResponse {
    let r = checked(q, r);
    let mut out = proto::HubGroupResponse {
        error_code: r.error_code.clone(),
        detail: r.detail.clone(),
        ..Default::default()
    };
    if !r.error_code.is_empty() {
        out.set_outcome(error_outcome(&r.error_code));
        return out;
    }
    if let Some(R::Info(info)) = r.result {
        out.open_thread_replies = info.open_thread_replies;
        out.group = info
            .group
            .as_ref()
            .map(|d| summary(Some(d), 0, &[], local, mine));
        out.parties = info.parties.iter().map(|p| party(p, local, mine)).collect();
    }
    out.next_page_token = if r.next_page_token.is_empty() {
        String::new()
    } else {
        b64(&r.next_page_token)
    };
    out.set_outcome(if out.next_page_token.is_empty() {
        O::Complete
    } else {
        O::More
    });
    out
}

/// A history page for the web UI from its home's answer to `q`.
pub fn history_response(q: &mp::GroupQuery, r: mp::GroupResult) -> proto::HubGroupHistoryResponse {
    let r = checked(q, r);
    let mut out = proto::HubGroupHistoryResponse {
        error_code: r.error_code.clone(),
        detail: r.detail.clone(),
        ..Default::default()
    };
    if !r.error_code.is_empty() {
        out.set_outcome(error_outcome(&r.error_code));
        return out;
    }
    if let Some(R::History(h)) = r.result {
        out.records = h
            .records
            .iter()
            .map(|rec| {
                let id = rec.id.clone().unwrap_or_default();
                let sender = rec.original_sender.as_ref().and_then(|s| s.entity.as_ref());
                let reply = rec.in_reply_to.clone().unwrap_or_default();
                let root = rec
                    .thread
                    .as_ref()
                    .and_then(|t| t.root.clone())
                    .unwrap_or_default();
                proto::HubHistoryRecord {
                    id_namespace: id.namespace,
                    message_id: id.message_id,
                    authored_at_unix_micros: rec.authored_at_unix_micros,
                    sender: hub_entity(sender),
                    reported: sender.is_some_and(|e| e.namespace != q.namespace),
                    content_type: rec.content_type.clone(),
                    body: String::from_utf8_lossy(&rec.body).into_owned(),
                    in_reply_to_namespace: reply.namespace,
                    in_reply_to_id: reply.message_id,
                    thread_root_namespace: root.namespace,
                    thread_root_id: root.message_id,
                    thread_unknown: rec.thread_unknown,
                }
            })
            .collect();
    }
    out.next_page_token = if r.next_page_token.is_empty() {
        String::new()
    } else {
        b64(&r.next_page_token)
    };
    out.set_outcome(if out.next_page_token.is_empty() {
        O::Complete
    } else {
        O::More
    });
    out
}

/// The most info pages the post box reads for write grants, and how long
/// it may take in all.
pub const SENDER_PAGES: usize = 3;
pub const SENDER_WAIT: chrono::Duration = DEADLINE;

/// The query for the info page after `q`'s, with a fresh query ID and the
/// same deadline, so all pages share one budget.
pub fn next_info_query(q: &mp::GroupQuery, page_token: Vec<u8>) -> mp::GroupQuery {
    let mut next = q.clone();
    next.query_id = db::new_message_id();
    if let Some(Query::Info(i)) = &mut next.query {
        i.page_token = page_token;
    }
    next
}

/// Who the caller may post to a group as, read from its info pages (D127
/// rule 3: a sender on another home needs an explicit write grant).
#[derive(Default)]
pub struct Senders {
    pages: InfoPages,
    granted: Vec<String>,
    done: bool,
    failed: Option<String>,
    /// The first page said anyone may reply in the group's threads (D137).
    open_thread_replies: bool,
}

impl Senders {
    /// Add an info page's answer, checked; the next page's token if more
    /// remain.
    pub fn add(
        &mut self,
        q: &mp::GroupQuery,
        r: mp::GroupResult,
        local: &str,
        mine: &Mine,
    ) -> Option<Vec<u8>> {
        let r = checked(q, r);
        let info = match r.result {
            Some(R::Info(info)) if r.error_code.is_empty() => info,
            _ => {
                self.failed = Some(format!("{}: {}", r.error_code, r.detail));
                return None;
            }
        };
        if let Err(e) = self.pages.add(&info) {
            self.failed = Some(format!("invalid_message: {e}"));
            return None;
        }
        // checked() refuses the flag on any page but the first.
        self.open_thread_replies |= info.open_thread_replies;
        for p in &info.parties {
            let p = party(p, local, mine);
            if p.write && !p.sender.is_empty() {
                self.granted.push(p.sender);
            }
        }
        if r.next_page_token.is_empty() {
            self.done = true;
            None
        } else {
            Some(r.next_page_token)
        }
    }

    /// The senders to offer, the caller first, so the web UI's default is the
    /// caller whenever it may post. For a thread reply in a group with open
    /// thread replies (D137), everything the caller may post as, since no
    /// grant is needed. Otherwise those holding a grant when every page was
    /// read; failing that, everything the caller may post as, marked
    /// incomplete, so the group's home decides.
    pub fn response(self, mine: &Mine, me: &str, thread_reply: bool) -> proto::HubGroupResponse {
        let mut out = proto::HubGroupResponse {
            open_thread_replies: self.open_thread_replies,
            ..Default::default()
        };
        if thread_reply && self.open_thread_replies {
            out.senders = everyone(mine, me);
            out.senders_complete = true;
        } else if self.done {
            let mut senders = self.granted;
            senders.sort_by_key(|s| (s != me, s.to_lowercase()));
            out.senders = senders;
            out.senders_complete = true;
        } else {
            out.senders = everyone(mine, me);
            out.detail = self
                .failed
                .unwrap_or_else(|| format!("more than {SENDER_PAGES} pages of members"));
        }
        out.set_outcome(O::Complete);
        out
    }
}

// ---- posting ----------------------------------------------------------------

/// Post to a Hub group as the caller or one of the caller's own agents,
/// over the ordinary remote send path. The group's home checks the grant.
pub fn post(
    conn: &mut Connection,
    caller: &Caller,
    req: proto::HubGroupPostRequest,
) -> Result<proto::HubGroupPostResponse> {
    with_ctx(conn, caller, |ctx| {
        let me = caller_of(ctx)?;
        let local = db::namespace(ctx.conn)?;
        let g = group_ref(req.group.as_ref(), &local)?;
        super::validate_body(&req.body)?;
        let sender = if req.sender.is_empty() || req.sender.eq_ignore_ascii_case(&me.name) {
            me
        } else if me.kind != db::Kind::Human {
            return Err(bad("an agent posts only as itself"));
        } else {
            let Some(agent) = db::live_agent_by_name(ctx.conn, &req.sender)? else {
                return Err(bad(format!("no live agent named {}", req.sender)));
            };
            if db::agent_owner_id(ctx.conn, agent.id)? != Some(me.id) {
                return Err(bad(format!("{} is not your agent", req.sender)));
            }
            agent
        };
        let (thread, in_reply_to) = thread_of(&g, &req.thread_root, &req.in_reply_to)?;
        if !req.mentions.is_empty() && thread.is_none() {
            return Err(bad("mentions go with a thread reply: send thread_root"));
        }
        let mentioned = mentioned_agents(ctx, &sender, &req.mentions)?;
        let parent = in_reply_to
            .as_ref()
            .map(|m| (m.namespace.as_str(), m.message_id.as_str()));
        let reference = format!("{}@{}", g.entity_id, g.namespace);
        let (id, _) = super::integration::send_remote(
            ctx,
            &sender,
            &reference,
            &req.body,
            parent,
            thread,
            &Default::default(),
        )?;
        let root = req.thread_root.trim();
        let mut names = Vec::new();
        for (agent, name) in mentioned {
            let note = mention_note(&sender.name, &reference, root, &req.body);
            super::validate_body(&note)?;
            super::send_direct(ctx, (&sender, ""), (agent, ""), &note, None)?;
            names.push(name);
        }
        let state = db::integration::outbox_state(ctx.conn, id)?
            .map(|(s, _)| shown_state(&s))
            .unwrap_or_else(|| "pending".into());
        Ok(proto::HubGroupPostResponse {
            message_id: id,
            state,
            mentioned: names,
        })
    })
}

/// The most agents one post may mention (D136).
pub const MAX_MENTIONS: usize = 10;

/// A post's mentions (D136), each `NAME`, `NAME@OWNER` or `OWNER/NAME`, as
/// live agents of this BBS with the names the sender's owner knows them by:
/// bare for the same owner's agents, else `NAME@OWNER`. Duplicates and the
/// sender itself are dropped; an unknown name refuses the post.
fn mentioned_agents(
    ctx: &Ctx,
    sender: &db::Principal,
    mentions: &[String],
) -> Result<Vec<(db::Principal, String)>> {
    if mentions.len() > MAX_MENTIONS {
        return Err(bad(format!("at most {MAX_MENTIONS} mentions")));
    }
    let owner = match sender.kind {
        db::Kind::Human => Some(sender.name.clone()),
        _ => db::agent_owner_name(ctx.conn, sender.id)?,
    };
    let mut out: Vec<(db::Principal, String)> = Vec::new();
    for m in mentions {
        let m = m.trim().trim_start_matches('@');
        let name = match m.split_once('/') {
            Some((o, n)) if !m.contains('@') => format!("{n}@{o}"),
            _ => m.to_string(),
        };
        let Some(agent) = db::live_agent_by_name(ctx.conn, &name)? else {
            return Err(bad(format!("no live agent named {m} to mention")));
        };
        if (sender.kind == db::Kind::Agent && agent.id == sender.id)
            || out.iter().any(|(a, _)| a.id == agent.id)
        {
            continue;
        }
        let shown = match db::agent_owner_name(ctx.conn, agent.id)? {
            Some(o) if Some(&o) != owner.as_ref() => format!("{}@{o}", agent.name),
            _ => agent.name.clone(),
        };
        out.push((agent, shown));
    }
    Ok(out)
}

/// The most of a post's body a mention note quotes; the thread has it all.
const MENTION_QUOTE_BYTES: usize = 8 * 1024;

/// What a mentioned agent is sent (D136): the post, its thread, and how to
/// read and answer the thread.
fn mention_note(sender: &str, group: &str, root: &str, body: &str) -> String {
    let body = if body.len() <= MENTION_QUOTE_BYTES {
        body.to_string()
    } else {
        let mut end = MENTION_QUOTE_BYTES;
        while !body.is_char_boundary(end) {
            end -= 1;
        }
        format!(
            "{}…\n(cut here; read the thread for the rest)",
            &body[..end]
        )
    };
    format!(
        "{sender} mentioned you in a thread of {group}:\n\n{body}\n\n\
         Thread root: {root}. Read the whole thread: `bbs hub-group thread {group} {root}` \
         (tool bbs_hub_group_thread). Answer in the thread: \
         `bbs hub-group post {group} --thread-root {root} BODY` (tool bbs_hub_group_post \
         with thread_root). An answer sent only to {sender} does not reach the thread."
    )
}

/// A message reference written `NAMESPACE:ID`, as history records show it.
fn message_ref(what: &str, s: &str) -> Result<mp::MessageRef> {
    match s.trim().split_once(':') {
        Some((ns, id)) if groupread::valid_namespace(ns) && groupread::valid_id(id) => {
            Ok(mp::MessageRef {
                namespace: ns.to_string(),
                message_id: id.to_string(),
            })
        }
        _ => Err(bad(format!("{what} {s:?} is not NAMESPACE:ID"))),
    }
}

/// A post's thread (D133) and immediate parent: `thread_root` alone
/// answers the root itself, and `in_reply_to` needs `thread_root`.
fn thread_of(
    group: &mp::EntityRef,
    thread_root: &str,
    in_reply_to: &str,
) -> Result<(Option<mp::ThreadRef>, Option<mp::MessageRef>)> {
    if thread_root.trim().is_empty() {
        if !in_reply_to.trim().is_empty() {
            return Err(bad(
                "in_reply_to needs thread_root: a Hub group post replies only in a thread",
            ));
        }
        return Ok((None, None));
    }
    let root = message_ref("thread_root", thread_root)?;
    let parent = if in_reply_to.trim().is_empty() {
        root.clone()
    } else {
        message_ref("in_reply_to", in_reply_to)?
    };
    let thread = mp::ThreadRef {
        group: Some(group.clone()),
        root: Some(root),
    };
    Ok((Some(thread), Some(parent)))
}

/// A thread reply's references, checked before the directory is asked.
pub fn check_thread_args(thread_root: &str, in_reply_to: &str) -> Result<(), String> {
    let group = mp::EntityRef::default();
    thread_of(&group, thread_root, in_reply_to)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// The preflight a thread reply needs (D133): in a fresh directory result,
/// the group is active and its default address supports thread replies.
pub fn check_thread_reply(r: &mp::DirectoryResult, group: &proto::HubEntity) -> Result<(), String> {
    let d = r
        .entities
        .iter()
        .find(|d| {
            d.entity
                .as_ref()
                .is_some_and(|e| e.namespace == group.namespace && e.entity_id == group.entity_id)
        })
        .ok_or_else(|| {
            format!(
                "{}@{} is not in its home's directory",
                group.entity_id, group.namespace
            )
        })?;
    if d.lifecycle != mp::Lifecycle::Active as i32 {
        return Err(format!(
            "{}@{} is not active",
            group.entity_id, group.namespace
        ));
    }
    let thread_reply = d.addresses.iter().any(|a| {
        a.is_default
            && a.supported_operations
                .contains(&(mp::Operation::ThreadReply as i32))
    });
    if !thread_reply {
        return Err(format!(
            "{}@{}'s home doesn't support thread replies; post without a thread",
            group.entity_id, group.namespace
        ));
    }
    Ok(())
}

/// Not a Hub code: this server's own read failed, so no home said anything.
pub const INTERNAL: &str = "internal_error";

/// A handoff state as the group page shows it: attempted is pending.
fn shown_state(s: &str) -> String {
    match s {
        "attempted" => "pending".into(),
        s => s.into(),
    }
}

/// The send states of the caller's own posts: messages sent by the caller
/// or one of the caller's agents to another namespace. Others' messages
/// are left out.
pub fn post_states(
    conn: &mut Connection,
    caller: &Caller,
    req: proto::HubPostStatesRequest,
) -> Result<proto::HubPostStatesResponse> {
    if req.message_ids.len() > MAX_POST_STATES {
        return Err(bad(format!("at most {MAX_POST_STATES} message IDs")));
    }
    with_ctx(conn, caller, |ctx| {
        let me = caller_of(ctx)?;
        let address = |kind, id| -> Result<Option<i64>> {
            Ok(ctx.conn.query_row(
                &format!("SELECT {}", db::address_sql(kind, "?1")),
                [id],
                |r| r.get(0),
            )?)
        };
        let mut senders: Vec<i64> = Vec::new();
        if me.kind == db::Kind::Human {
            senders.extend(address(EntityKind::Human, me.id)?);
            for a in db::owned_live_agents(ctx.conn, me.id)? {
                senders.extend(address(EntityKind::Agent, a.id)?);
            }
        } else {
            senders.extend(address(EntityKind::Agent, me.id)?);
        }
        if senders.is_empty() {
            return Ok(proto::HubPostStatesResponse::default());
        }
        let mut states = Vec::new();
        let marks = vec!["?"; senders.len()].join(",");
        let sql =
            format!("SELECT 1 FROM messages m WHERE m.id = ? AND m.sender_address_id IN ({marks})");
        let mut mine = ctx.conn.prepare(&sql)?;
        for id in &req.message_ids {
            let mut args = vec![*id];
            args.extend(&senders);
            if !mine.exists(params_from_iter(args))? {
                continue;
            }
            // D138: the scalar is the recipient's destination; every
            // destination is listed beside it.
            let Some((state, detail)) = store::outbox_state(ctx.conn, *id)? else {
                continue;
            };
            let destinations = store::outbox_destinations(ctx.conn, *id)?
                .into_iter()
                .map(|d| proto::HubDestinationState {
                    namespace: d.namespace,
                    state: shown_state(&d.state),
                    detail: d.detail.unwrap_or_default(),
                    refused: d
                        .refused
                        .iter()
                        .filter_map(|r| {
                            let a = super::integration::shown_address(r.address.as_ref()?)?;
                            Some(format!("{a}: {}", r.reason))
                        })
                        .collect(),
                })
                .collect();
            states.push(proto::HubPostState {
                message_id: *id,
                state: shown_state(&state),
                detail: detail.unwrap_or_default(),
                destinations,
            });
        }
        Ok(proto::HubPostStatesResponse { states })
    })
}

#[cfg(test)]
mod tests;
