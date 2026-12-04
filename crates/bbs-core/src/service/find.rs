//! `bbs_find` (D130 step 6): a BBS caller's find across namespaces. This
//! installation's namespace is searched here, with no switch (local find is
//! unaffected by the integration's find and publication switches); every
//! other namespace is asked through the integration that reaches it, as
//! remote directory queries are, with the caller's own entity as the
//! requester. Each namespace is reported separately, as Hub's `Find` does.
//!
//! Which namespaces BBS knows: its own, and those each connected
//! integration's adapter lists as enrolled with its relay (`namespaces.v1`),
//! as Hub's `Namespaces` lists them. A listed namespace is asked through the
//! integration that listed it, unless it is bound to another. A valid name
//! nobody lists is still asked when it is bound or exactly one integration
//! is usable, and the relay or home answers for it.

use anyhow::Result;
use chrono::{DateTime, Utc};
use prost::Message as _;
use rusqlite::{Connection, OptionalExtension as _};

use super::integration::InvalidRequest;
use super::{Caller, with_ctx};
use crate::db;
use crate::find::{self, Search};
use crate::hub_proto::msgproto_v1 as mp;
use crate::proto;

/// The most namespaces one call asks; later known ones are skipped.
pub const MAX_NAMESPACES: usize = 8;
/// The largest encoded request, as Hub's `find.MaxQueryBytes`.
pub const MAX_REQUEST_BYTES: usize = 12 << 10;
/// How long another namespace has to answer: Hub's `FindDeadline`.
pub const REMOTE_DEADLINE: chrono::Duration = chrono::Duration::seconds(10);
/// The longest this installation's own search runs for one page; a search
/// cut short returns what it has with a page token.
pub const LOCAL_DEADLINE: chrono::Duration = chrono::Duration::seconds(5);

/// Error codes this side reports for a namespace it could not ask.
pub const RELAY_UNAVAILABLE: &str = "relay_unavailable";
pub const PERMISSION_DENIED: &str = "permission_denied";

/// Where one namespace's query goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// This installation: searched here.
    Local,
    /// Another namespace, through this integration.
    Remote(String),
}

/// One namespace to ask, and the slot its answer fills.
#[derive(Debug)]
pub struct Ask {
    pub slot: usize,
    pub target: Target,
    pub query: mp::FindQuery,
}

/// A checked find: a slot per namespace, in order, with those not asked
/// already filled, and the queries to ask.
#[derive(Debug)]
pub struct Plan {
    pub slots: Vec<proto::NamespaceFind>,
    pub asks: Vec<Ask>,
    /// Connected, usable integrations that have sent no enrolled list.
    pub enrolled_unknown: Vec<String>,
}

/// A checked context read: either its answer already (a namespace that
/// cannot be asked), or where to ask it.
#[derive(Debug)]
pub enum ContextPlan {
    Done(proto::FindContextResponse),
    Ask(Target, mp::FindContextQuery),
}

fn bad(detail: impl Into<String>) -> anyhow::Error {
    InvalidRequest(detail.into()).into()
}

/// How a namespace is reached, or why it is not asked.
enum Route {
    Ask(Target),
    /// Not asked: the outcome and the result's error code and detail.
    No(proto::FindOutcome, &'static str, String),
}

/// What connected adapters say is enrolled with their relays.
#[derive(Debug, Clone, Default)]
pub struct Enrolled {
    /// Each namespace listed, with the integration that listed it.
    pub listed: std::collections::BTreeMap<String, String>,
    /// Connected integrations with no list in effect: the adapter lacks
    /// namespaces.v1, the first list has not arrived, or the last list was
    /// dropped for over_limit or a rejection.
    pub unlisted: Vec<String>,
}

fn route(conn: &Connection, local: &str, namespace: &str, enrolled: &Enrolled) -> Result<Route> {
    use super::integration::{Reach, reach};
    if namespace == local {
        return Ok(Route::Ask(Target::Local));
    }
    let listed = enrolled.listed.get(namespace).map(String::as_str);
    let unknown = |why: &str| {
        Route::No(
            proto::FindOutcome::Error,
            find::NAMESPACE_UNKNOWN,
            format!("namespace {namespace} is not this installation's, and {why}"),
        )
    };
    Ok(match reach(conn, namespace, listed)? {
        Reach::Via(integration) => Route::Ask(Target::Remote(integration)),
        Reach::NoIntegration => unknown("no integration is enabled to reach it"),
        Reach::Several => unknown("several integrations are enabled and none reaches it yet"),
        // As for remote sends and directories: the requester is named to
        // the other side, so this installation must publish its entities.
        Reach::NotPublishing(integration) => Route::No(
            proto::FindOutcome::Error,
            PERMISSION_DENIED,
            format!(
                "remote find is off: integration {integration} does not publish this \
                 installation's entities; an administrator turns that on with `bbs admin \
                 integration publish {integration} on`"
            ),
        ),
        Reach::Unusable(integration) => Route::No(
            proto::FindOutcome::Offline,
            RELAY_UNAVAILABLE,
            format!(
                "integration {integration}, which reaches namespace {namespace}, is disabled \
                 or has no credential"
            ),
        ),
    })
}

fn check_names(names: &[String]) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    for n in names {
        if db::validate_namespace(n).is_err() {
            return Err(bad(format!(
                "invalid namespace {n:?}: expected [a-z][a-z0-9-]*"
            )));
        }
        if !seen.insert(n.as_str()) {
            return Err(bad(format!("namespace {n} is named twice")));
        }
    }
    Ok(())
}

/// The caller's requester: its own entity, if it has an address. Admin
/// grants never travel.
fn requester(ctx: &super::Ctx) -> Result<Option<mp::Requester>> {
    let me = ctx.actor()?;
    Ok(
        db::native_address(ctx.conn, me.kind.into(), me.id)?.map(|address| mp::Requester {
            entity: Some(mp::EntityRef {
                namespace: address.entity.namespace,
                entity_id: address.entity.entity_id,
            }),
            run_id: None,
        }),
    )
}

/// The participants as entities. One with a namespace is that entity; one
/// without is as the caller wrote it, resolved here: an entity ID of this
/// namespace; else a human, agent or group name (a leading `@` dropped,
/// retired agents and archived groups included, an agent of the caller's
/// owner first when names repeat), or an agent as `NAME@OWNER`; else
/// `ENTITY@NAMESPACE`. An unknown local name is refused rather than
/// matching nothing. A group's broadcasts have it as their recipient.
fn participants(
    ctx: &super::Ctx,
    local: &str,
    given: &[proto::FindEntity],
) -> Result<Vec<mp::EntityRef>> {
    let here = |entity_id: String| mp::EntityRef {
        namespace: local.to_string(),
        entity_id,
    };
    let mut out = Vec::new();
    for p in given {
        if !p.namespace.is_empty() {
            out.push(mp::EntityRef {
                namespace: p.namespace.clone(),
                entity_id: p.entity_id.clone(),
            });
            continue;
        }
        let raw = p.entity_id.trim();
        let raw = raw.strip_prefix('@').unwrap_or(raw);
        if raw.is_empty() {
            return Err(bad("a participant is empty"));
        }
        let named = local_named(ctx, raw)?;
        if !named.is_empty() {
            out.extend(named.into_iter().map(here));
            continue;
        }
        match raw.rsplit_once('@') {
            Some((entity_id, namespace)) if !entity_id.is_empty() && namespace != local => out
                .push(mp::EntityRef {
                    namespace: namespace.to_string(),
                    entity_id: entity_id.to_string(),
                }),
            Some((entity_id, _)) if !local_named(ctx, entity_id)?.is_empty() => {
                out.extend(local_named(ctx, entity_id)?.into_iter().map(here));
            }
            _ => {
                return Err(bad(format!(
                    "no agent, human or group named {raw:?} here; name another \
                     namespace's entity as ENTITY@NAMESPACE"
                )));
            }
        }
    }
    Ok(out)
}

/// The entity IDs `name` names in this namespace: an entity ID, a human, an
/// agent (`NAME` or `NAME@OWNER`) or a group. Empty when none.
fn local_named(ctx: &super::Ctx, name: &str) -> Result<Vec<String>> {
    use crate::entity::EntityKind;
    let conn = ctx.conn;
    let ids = |sql: &str, a: &str, b: Option<&str>| -> Result<Vec<(i64, Option<i64>)>> {
        Ok(conn
            .prepare(sql)?
            .query_map(rusqlite::params![a, b], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?)
    };
    let entity = |kind: EntityKind, id: i64| db::native_entity_id(conn, kind, id);
    // An entity ID: exact, ignoring case.
    let exact: Option<String> = conn
        .query_row(
            "SELECT entity_id FROM entities WHERE namespace = ?1 AND lower(entity_id) = lower(?2)
             LIMIT 1",
            rusqlite::params![db::namespace(conn)?, name],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(id) = exact {
        return Ok(vec![id]);
    }
    if let Some(h) = db::find_human(conn, name)? {
        return Ok(entity(EntityKind::Human, h.id)?.into_iter().collect());
    }
    let (agent, owner) = match name.split_once('@') {
        Some((a, o)) => (a, Some(o)),
        None => (name, None),
    };
    let agents = ids(
        "SELECT a.id, o.human_id FROM agents a
         LEFT JOIN agent_owners o ON o.agent_id = a.id
         LEFT JOIN humans h ON h.id = o.human_id
         WHERE lower(a.name) = lower(?1) AND (?2 IS NULL OR lower(h.name) = lower(?2))",
        agent,
        owner,
    )?;
    if !agents.is_empty() {
        // The caller's owner's agent, when the name repeats across owners.
        let mine = match ctx.actor() {
            Ok(me) if me.kind == db::Kind::Human => Some(me.id),
            Ok(me) => db::agent_owner_id(conn, me.id)?,
            Err(_) => None,
        };
        let preferred: Vec<_> = agents
            .iter()
            .filter(|(_, o)| mine.is_some() && *o == mine)
            .collect();
        let chosen = if preferred.is_empty() {
            agents.iter().collect()
        } else {
            preferred
        };
        let mut out = Vec::new();
        for (id, _) in chosen {
            out.extend(entity(EntityKind::Agent, *id)?);
        }
        return Ok(out);
    }
    if owner.is_some() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for (id, _) in ids(
        "SELECT id, NULL FROM bbs_groups WHERE lower(name) = lower(?1) AND ?2 IS NULL",
        name,
        None,
    )? {
        out.extend(entity(EntityKind::Group, id)?);
    }
    Ok(out)
}

/// Code and detail for another namespace asked by a caller with no address.
pub const SCOPE_DENIED: &str = "scope_denied";
const NO_ADDRESS: &str =
    "another namespace is asked as the caller's own entity, and this caller has no address";

/// Check `q`'s bounds as Hub does; a caller with no address is checked as
/// if it had one, since only other namespaces need it.
fn check(q: &mp::FindQuery, local: &str) -> Result<()> {
    let mut q = q.clone();
    q.requester.get_or_insert_with(|| placeholder(local));
    find::check_query(&q).map_err(|f| bad(f.detail))
}

fn placeholder(local: &str) -> mp::Requester {
    mp::Requester {
        entity: Some(mp::EntityRef {
            namespace: local.to_string(),
            entity_id: "caller".into(),
        }),
        run_id: None,
    }
}

/// A result for a namespace that was not asked.
pub fn not_asked(code: &str, detail: String) -> mp::FindResult {
    mp::FindResult {
        error_code: code.to_string(),
        detail,
        ..Default::default()
    }
}

/// The outcome of a namespace's answer. Codes from the integration's way
/// there (no find.v1, unreachable, late) say why no home answered, as Hub's
/// `remoteOutcome` does; any other code is the home's error.
pub fn outcome(r: &mp::FindResult) -> proto::FindOutcome {
    if !r.error_code.is_empty() {
        return error_outcome(&r.error_code);
    }
    if r.next_page_token.is_empty() {
        proto::FindOutcome::Complete
    } else {
        proto::FindOutcome::More
    }
}

/// Fill `slot` with a namespace's answer.
pub fn fill(slot: &mut proto::NamespaceFind, r: &mp::FindResult) {
    slot.set_outcome(outcome(r));
    slot.result = r.encode_to_vec();
}

/// A context answer for the client.
pub fn context_response(r: &mp::FindContextResult) -> proto::FindContextResponse {
    let mut out = proto::FindContextResponse {
        result: r.encode_to_vec(),
        ..Default::default()
    };
    out.set_outcome(context_outcome(r));
    out
}

/// A namespace's answer as the client receives it; a skipped namespace has
/// an empty one.
pub fn result_of(slot: &proto::NamespaceFind) -> mp::FindResult {
    mp::FindResult::decode(slot.result.as_slice()).unwrap_or_default()
}

/// A context answer as the client receives it.
pub fn context_result_of(r: &proto::FindContextResponse) -> mp::FindContextResult {
    mp::FindContextResult::decode(r.result.as_slice()).unwrap_or_default()
}

/// The outcome of a context answer: MORE when a cursor is set.
pub fn context_outcome(r: &mp::FindContextResult) -> proto::FindOutcome {
    if !r.error_code.is_empty() {
        return error_outcome(&r.error_code);
    }
    if r.older_cursor.is_empty() && r.newer_cursor.is_empty() {
        proto::FindOutcome::Complete
    } else {
        proto::FindOutcome::More
    }
}

pub fn error_outcome(code: &str) -> proto::FindOutcome {
    match code {
        "find_unsupported" => proto::FindOutcome::Unsupported,
        "home_offline" | RELAY_UNAVAILABLE => proto::FindOutcome::Offline,
        "find_timeout" => proto::FindOutcome::TimedOut,
        find::NOT_EXPOSED => proto::FindOutcome::NotExposed,
        _ => proto::FindOutcome::Error,
    }
}

/// Check the caller's find and plan it: which namespaces, in which order,
/// each with its own query and an even share of the 8 KiB of text. Writes
/// nothing.
pub fn plan(
    conn: &mut Connection,
    caller: &Caller,
    req: &proto::FindRequest,
    enrolled: &Enrolled,
) -> Result<Plan> {
    if req.encoded_len() > MAX_REQUEST_BYTES {
        return Err(bad(format!(
            "an encoded request is at most {MAX_REQUEST_BYTES} bytes"
        )));
    }
    check_names(&req.namespaces)?;
    if !req.page_token.is_empty() && req.namespaces.len() != 1 {
        return Err(bad(
            "page_token needs exactly one namespace: the one whose answer held it",
        ));
    }
    with_ctx(conn, caller, |ctx| {
        let local = db::namespace(ctx.conn)?;
        let requester = requester(ctx)?;
        let base = mp::FindQuery {
            query_id: db::new_message_id(),
            requester: requester.clone(),
            terms: req.terms.clone(),
            participants: participants(ctx, &local, &req.participants)?,
            since_unix_micros: req.since_unix_micros,
            until_unix_micros: req.until_unix_micros,
            page_size: req.page_size,
            page_token: req.page_token.clone(),
            deadline_unix_micros: (ctx.now + REMOTE_DEADLINE).timestamp_micros(),
            ..Default::default()
        };
        check(&base, &local)?;
        let names = if req.namespaces.is_empty() {
            let mut names = vec![local.clone()];
            names.extend(enrolled.listed.keys().filter(|n| **n != local).cloned());
            names
        } else {
            req.namespaces.clone()
        };
        let mut slots = Vec::with_capacity(names.len());
        let mut asks: Vec<Ask> = Vec::new();
        // Known namespaces take a place among the 8, asked or refused; only
        // an unknown one does not.
        let mut placed = 0;
        for n in &names {
            let mut slot = proto::NamespaceFind {
                namespace: n.clone(),
                ..Default::default()
            };
            let refuse = |slot: &mut proto::NamespaceFind,
                          outcome: proto::FindOutcome,
                          code: &str,
                          detail: String| {
                slot.set_outcome(outcome);
                slot.result = not_asked(code, detail).encode_to_vec();
            };
            match route(ctx.conn, &local, n, enrolled)? {
                Route::No(outcome, code @ find::NAMESPACE_UNKNOWN, detail) => {
                    refuse(&mut slot, outcome, code, detail);
                }
                _ if placed == MAX_NAMESPACES => {
                    slot.set_outcome(proto::FindOutcome::Skipped);
                }
                Route::No(outcome, code, detail) => {
                    placed += 1;
                    refuse(&mut slot, outcome, code, detail);
                }
                Route::Ask(Target::Remote(_)) if requester.is_none() => {
                    placed += 1;
                    refuse(
                        &mut slot,
                        proto::FindOutcome::Error,
                        SCOPE_DENIED,
                        NO_ADDRESS.into(),
                    );
                }
                Route::Ask(target) => {
                    placed += 1;
                    asks.push(Ask {
                        slot: slots.len(),
                        target,
                        query: mp::FindQuery {
                            query_id: db::new_message_id(),
                            namespace: n.clone(),
                            ..base.clone()
                        },
                    });
                }
            }
            slots.push(slot);
        }
        let share = find::MAX_TEXT_BYTES / asks.len().max(1);
        for a in &mut asks {
            a.query.max_text_bytes = share as u32;
        }
        // A connected integration with no list may enroll namespaces the
        // default did not ask: say so rather than look complete.
        let usable = db::integration::usable(ctx.conn)?;
        let enrolled_unknown = enrolled
            .unlisted
            .iter()
            .filter(|i| usable.iter().any(|(u, _)| u == *i))
            .cloned()
            .collect();
        Ok(Plan {
            slots,
            asks,
            enrolled_unknown,
        })
    })
}

/// Check the caller's context read and plan it. Writes nothing.
pub fn context_plan(
    conn: &mut Connection,
    caller: &Caller,
    req: &proto::FindContextRequest,
    enrolled: &Enrolled,
) -> Result<ContextPlan> {
    if req.encoded_len() > MAX_REQUEST_BYTES {
        return Err(bad(format!(
            "an encoded request is at most {MAX_REQUEST_BYTES} bytes"
        )));
    }
    check_names(std::slice::from_ref(&req.namespace))?;
    with_ctx(conn, caller, |ctx| {
        let deadline = ctx.now + REMOTE_DEADLINE;
        let local = db::namespace(ctx.conn)?;
        let requester = requester(ctx)?;
        let q = mp::FindContextQuery {
            query_id: db::new_message_id(),
            requester: requester.clone(),
            namespace: req.namespace.clone(),
            cursor: req.cursor.clone(),
            direction: req.direction,
            page_size: req.page_size,
            deadline_unix_micros: deadline.timestamp_micros(),
            max_text_bytes: find::MAX_TEXT_BYTES as u32,
        };
        let mut checked = q.clone();
        checked.requester.get_or_insert_with(|| placeholder(&local));
        if let Err(f) = find::check_context_query(&checked) {
            return Err(bad(f.detail));
        }
        let done = |outcome: proto::FindOutcome, code: &str, detail: String| {
            let mut r = proto::FindContextResponse {
                result: mp::FindContextResult {
                    error_code: code.to_string(),
                    detail,
                    ..Default::default()
                }
                .encode_to_vec(),
                ..Default::default()
            };
            r.set_outcome(outcome);
            ContextPlan::Done(r)
        };
        Ok(match route(ctx.conn, &local, &req.namespace, enrolled)? {
            Route::Ask(Target::Remote(_)) if requester.is_none() => {
                done(proto::FindOutcome::Error, SCOPE_DENIED, NO_ADDRESS.into())
            }
            Route::Ask(target) => ContextPlan::Ask(target, q),
            Route::No(outcome, code, detail) => done(outcome, code, detail),
        })
    })
}

/// Start this installation's search for `q`, which [`plan`] built: a
/// failure is already its answer.
pub fn start(
    q: &mp::FindQuery,
    now: DateTime<Utc>,
) -> std::result::Result<Search, Box<mp::FindResult>> {
    Search::new(q, now).map_err(|f| Box::new(find::failed(&q.query_id, f, q.max_text_bytes)))
}

/// This installation's context read for `q`, which [`context_plan`] built.
/// Local find needs no switch: a board's own users already read its history.
pub fn context_local(conn: &Connection, q: &mp::FindContextQuery) -> mp::FindContextResult {
    find::context(conn, q)
        .unwrap_or_else(|f| find::failed_context(&q.query_id, f, q.max_text_bytes))
}

/// Search this installation for `q` on `conn`, step by step until done or
/// [`LOCAL_DEADLINE`] passes: for a board with no server, which has nothing
/// else to share its database with.
pub fn search_local(conn: &Connection, q: &mp::FindQuery) -> mp::FindResult {
    let now = Utc::now();
    let mut search = match start(q, now) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    let deadline = std::time::Instant::now()
        + LOCAL_DEADLINE
            .to_std()
            .unwrap_or(std::time::Duration::from_secs(5));
    loop {
        match search.step(conn) {
            Ok(true) => break,
            Ok(false) if std::time::Instant::now() >= deadline => break,
            Ok(false) => {}
            Err(e) => {
                return find::failed(
                    &q.query_id,
                    find::Failure {
                        code: find::STORAGE_UNAVAILABLE,
                        detail: e.to_string(),
                    },
                    q.max_text_bytes,
                );
            }
        }
    }
    search.finish()
}

/// The reason a board with no server reports for another namespace.
const NO_SERVER: &str =
    "a local board has no Hub integration; other namespaces need a BBS server with one";

/// Find on a board with no server: its own namespace only; others are
/// reported offline.
pub fn find_here(
    conn: &mut Connection,
    caller: &Caller,
    req: &proto::FindRequest,
) -> Result<proto::FindResponse> {
    let Plan {
        mut slots, asks, ..
    } = plan(conn, caller, req, &Enrolled::default())?;
    for a in asks {
        let result = match a.target {
            Target::Local => search_local(conn, &a.query),
            Target::Remote(_) => not_asked(RELAY_UNAVAILABLE, NO_SERVER.into()),
        };
        fill(&mut slots[a.slot], &result);
    }
    Ok(proto::FindResponse {
        namespaces: slots,
        ..Default::default()
    })
}

/// A context read on a board with no server.
pub fn find_context_here(
    conn: &mut Connection,
    caller: &Caller,
    req: &proto::FindContextRequest,
) -> Result<proto::FindContextResponse> {
    let result = match context_plan(conn, caller, req, &Enrolled::default())? {
        ContextPlan::Done(r) => return Ok(r),
        ContextPlan::Ask(Target::Local, q) => context_local(conn, &q),
        ContextPlan::Ask(Target::Remote(_), _) => mp::FindContextResult {
            error_code: RELAY_UNAVAILABLE.into(),
            detail: NO_SERVER.into(),
            ..Default::default()
        },
    };
    Ok(context_response(&result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service;

    fn board() -> (Connection, Caller) {
        let mut conn = Connection::open_in_memory().unwrap();
        db::migrate(&mut conn).unwrap();
        let human = Caller {
            human: Some("will".into()),
            ..Default::default()
        };
        service::ensure_human(
            &mut conn,
            proto::EnsureHumanRequest {
                name: "will".into(),
            },
        )
        .unwrap();
        let token = service::register(
            &mut conn,
            &human,
            proto::RegisterRequest {
                name: Some("scout".into()),
                ..Default::default()
            },
        )
        .unwrap()
        .token;
        let agent = Caller {
            token: Some(token),
            ..Default::default()
        };
        for body in ["before", "the #7749 hit", "after"] {
            service::send(
                &mut conn,
                &agent,
                proto::SendRequest {
                    to: "will".into(),
                    body: body.into(),
                    control: None,
                    reply_to: None,
                    not_to_owner: false,
                },
            )
            .unwrap();
        }
        (conn, agent)
    }

    fn texts(records: &[mp::FindRecord]) -> Vec<String> {
        records
            .iter()
            .map(|r| r.excerpt.clone().unwrap_or_default().text)
            .collect()
    }

    /// A board with no server searches its own namespace and reports every
    /// other one offline.
    #[test]
    fn a_board_with_no_server_finds_only_its_own() {
        let (mut conn, agent) = board();
        let req = proto::FindRequest {
            namespaces: vec!["bbs".into(), "hub".into()],
            terms: vec!["#7749".into()],
            ..Default::default()
        };
        let r = find_here(&mut conn, &agent, &req).unwrap();
        assert_eq!(r.namespaces[0].outcome(), proto::FindOutcome::Complete);
        let hits: Vec<_> = result_of(&r.namespaces[0])
            .hits
            .into_iter()
            .map(|h| h.record.unwrap())
            .collect();
        assert_eq!(texts(&hits), ["the #7749 hit"]);
        // No integration is enabled, so hub is not a namespace this board knows.
        assert_eq!(r.namespaces[1].outcome(), proto::FindOutcome::Error);
        assert_eq!(result_of(&r.namespaces[1]).error_code, "namespace_unknown");

        let c = find_context_here(
            &mut conn,
            &agent,
            &proto::FindContextRequest {
                namespace: "bbs".into(),
                cursor: hits[0].cursor.clone(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(c.outcome(), proto::FindOutcome::Complete);
        assert_eq!(
            texts(&context_result_of(&c).records),
            ["before", "the #7749 hit", "after"]
        );
    }

    #[test]
    fn outcomes_follow_hubs_mapping() {
        use proto::FindOutcome as O;
        for (code, want) in [
            ("find_unsupported", O::Unsupported),
            ("home_offline", O::Offline),
            ("relay_unavailable", O::Offline),
            ("find_timeout", O::TimedOut),
            ("find_not_exposed", O::NotExposed),
            ("queue_full", O::Error),
        ] {
            assert_eq!(error_outcome(code), want, "{code}");
        }
        let more = mp::FindResult {
            next_page_token: b"t".to_vec(),
            ..Default::default()
        };
        assert_eq!(outcome(&more), O::More);
        assert_eq!(outcome(&mp::FindResult::default()), O::Complete);
    }
}
