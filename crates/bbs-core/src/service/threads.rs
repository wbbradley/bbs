//! Threads (threads.v1): a human writes to an agent they own, and the agent
//! replies with versions of one blocker chain, apart from their chat. What
//! the human writes is an ordinary direct message; blocker versions stay the
//! agent's alone.

use anyhow::{Context, Result, bail};
use rusqlite::Connection;

use super::blockers::{as_proto, may_answer, page, positive, require_row};
use super::{Caller, Ctx, principal, send_direct, validate_body, validate_request_key, with_ctx};
use crate::db::{self, Principal, blockers, threads as store};
use crate::proto;

pub(super) fn require(ctx: &Ctx<'_>, id: i64) -> Result<store::Row> {
    store::get(ctx.conn, id)?.with_context(|| format!("no such thread {id}"))
}

fn message(written: store::Written) -> proto::ThreadMessage {
    proto::ThreadMessage {
        message_id: written.message_id,
        sender: Some(principal(written.sender)),
        body: written.body,
        created_at: written.created_at,
    }
}

/// What was written after version `id`, and the order of the last of it, 0 for
/// none; an answer counts in the order only.
pub(super) fn written_after(
    conn: &Connection,
    id: i64,
) -> Result<(Vec<proto::ThreadMessage>, i64)> {
    let written = store::written_after(conn, id)?;
    let last = written.last().map_or(0, |w| w.id);
    let shown = written.into_iter().filter(|w| !w.answer);
    Ok((shown.map(message).collect(), last))
}

fn thread(ctx: &Ctx<'_>, actor: &Principal, row: store::Row) -> Result<proto::Thread> {
    let current = row
        .root_blocker_id
        .map(|root| as_proto(ctx, actor, blockers::head(ctx.conn, root)?))
        .transpose()?;
    let opening = store::opening(ctx.conn, row.id)?;
    let waiting = match &current {
        Some(current) => current.waiting,
        None => opening.last().is_some_and(|w| w.id > row.dismissed_id),
    };
    let mut agent = principal(row.agent);
    agent.owner = row.agent_owner;
    Ok(proto::Thread {
        id: row.id,
        agent: Some(agent),
        created_at: row.created_at,
        opening: opening.into_iter().map(message).collect(),
        current,
        waiting,
    })
}

fn require_owner(ctx: &Ctx<'_>, me: &Principal, agent: &Principal) -> Result<()> {
    if db::agent_owner_id(ctx.conn, agent.id)? != Some(me.id) {
        bail!(
            "{} is not your agent; only its owner has threads with it",
            agent.name
        );
    }
    Ok(())
}

/// Open a thread, or write in one. An informational version still open is
/// thereby read; a question is answered instead, so its outcome is recorded.
pub fn send_thread(
    conn: &mut Connection,
    caller: &Caller,
    req: proto::SendThreadRequest,
) -> Result<proto::SendThreadResponse> {
    validate_body(&req.body)?;
    validate_request_key(&req.request_key)?;
    let named = [
        req.agent.is_some(),
        req.thread_id.is_some(),
        req.blocker_id.is_some(),
    ];
    if named.into_iter().filter(|n| *n).count() != 1 {
        bail!("name exactly one of an agent, a thread or a blocker");
    }
    with_ctx(conn, caller, |ctx| {
        let me = ctx.human()?;
        super::keyed(ctx, &me, &req.request_key, &hash(&req), || {
            write(ctx, &me, &req)
        })
        .map(|(mut response, replayed)| {
            response.replayed = replayed;
            response
        })
    })
}

/// Unlike any SendRequest's, so one key can't stand for both.
fn hash(req: &proto::SendThreadRequest) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    let mut unkeyed = req.clone();
    unkeyed.request_key.clear();
    Sha256::new()
        .chain_update(b"thread:")
        .chain_update(prost::Message::encode_to_vec(&unkeyed))
        .finalize()
        .to_vec()
}

/// Open a thread with a live agent of `me`'s; returns its id.
pub(super) fn open(ctx: &Ctx<'_>, me: &Principal, agent: String, body: String) -> Result<i64> {
    let req = proto::SendThreadRequest {
        agent: Some(agent),
        body,
        ..Default::default()
    };
    Ok(write(ctx, me, &req)?.thread_id)
}

fn write(
    ctx: &Ctx<'_>,
    me: &Principal,
    req: &proto::SendThreadRequest,
) -> Result<proto::SendThreadResponse> {
    // The thread, its agent, and the chain's current version.
    let (id, agent, head) = if let Some(name) = &req.agent {
        let Some(agent) = db::live_agent_by_name(ctx.conn, name)? else {
            bail!("no live agent named {name:?}");
        };
        require_owner(ctx, me, &agent)?;
        (None, agent, None)
    } else if let Some(id) = req.thread_id {
        positive(id, "thread ID")?;
        let row = require(ctx, id)?;
        require_owner(ctx, me, &row.agent)?;
        let head = row
            .root_blocker_id
            .map(|root| blockers::head(ctx.conn, root))
            .transpose()?;
        (Some(row.id), row.agent, head)
    } else {
        let id = req.blocker_id.expect("checked: one is named");
        positive(id, "ID")?;
        let row = require_row(ctx, id)?;
        if !may_answer(ctx, me, &row)? {
            bail!(
                "only {}'s owner can write in its blockers' threads",
                row.creator.name
            );
        }
        let head = blockers::head(ctx.conn, row.root_id)?;
        let known = store::of_chain(ctx.conn, row.root_id)?.map(|t| t.id);
        (known, row.creator, Some(head))
    };
    if !db::agent_is_live(ctx.conn, agent.id)? {
        bail!("{} is offline (retired)", agent.name);
    }
    if db::agent_is_send_only(ctx.conn, agent.id)? {
        bail!(
            "{} is send-only and never reads mail, so it can't reply in a thread",
            agent.name
        );
    }
    let current = head.as_ref().map_or(0, |h| h.id);
    if req.seen_blocker_id.is_some_and(|seen| seen != current) {
        bail!(
            "not sent: {} has replied since (#{current}); read that, then send this again",
            agent.name
        );
    }
    if let Some(head) = &head
        && head.outcome.is_none()
    {
        if !head.informational {
            bail!("blocker #{} needs your answer; answer it instead", head.id);
        }
        blockers::event(ctx.conn, head.id, "read", me, &ctx.now_s, None, None, None)?;
    }
    let id = match id {
        Some(id) => id,
        None => store::insert(
            ctx.conn,
            agent.id,
            head.as_ref().map(|h| h.root_id),
            &ctx.now_s,
        )?,
    };
    let sent = send_direct(ctx, (me, ""), (agent, ""), &req.body, None)?;
    let message_id = sent.id.context("a direct send has an id")?;
    store::add(ctx.conn, id, message_id, head.map(|h| h.id))?;
    Ok(proto::SendThreadResponse {
        thread_id: id,
        message_id,
        replayed: false,
    })
}

pub fn list_threads(
    conn: &mut Connection,
    caller: &Caller,
    req: proto::ListThreadsRequest,
) -> Result<proto::ListThreadsResponse> {
    let limit = page(req.limit, 100)?;
    if let Some(id) = req.after_id {
        positive(id, "thread cursor")?;
    }
    with_ctx(conn, caller, |ctx| {
        let me = ctx.actor()?;
        let mut rows = store::waiting(ctx.conn, &me, req.after_id.unwrap_or(0), limit + 1)?;
        let has_more = rows.len() > limit;
        rows.truncate(limit);
        Ok(proto::ListThreadsResponse {
            threads: rows
                .into_iter()
                .map(|row| thread(ctx, &me, row))
                .collect::<Result<_>>()?,
            has_more,
        })
    })
}

pub fn get_thread(
    conn: &mut Connection,
    caller: &Caller,
    req: proto::GetThreadRequest,
) -> Result<proto::Thread> {
    positive(req.id, "thread ID")?;
    with_ctx(conn, caller, |ctx| {
        let me = ctx.actor()?;
        thread(ctx, &me, require(ctx, req.id)?)
    })
}

pub fn dismiss_thread(
    conn: &mut Connection,
    caller: &Caller,
    req: proto::DismissThreadRequest,
) -> Result<proto::Thread> {
    positive(req.id, "thread ID")?;
    with_ctx(conn, caller, |ctx| {
        let me = ctx.human()?;
        let row = require(ctx, req.id)?;
        require_owner(ctx, &me, &row.agent)?;
        let through = req
            .through_message_id
            .map(|m| {
                store::row_of(ctx.conn, row.id, m)?
                    .with_context(|| format!("message {m} is not in thread {}", row.id))
            })
            .transpose()?;
        store::dismiss(ctx.conn, row.id, through)?;
        thread(ctx, &me, require(ctx, req.id)?)
    })
}

pub fn read_blocker(
    conn: &mut Connection,
    caller: &Caller,
    req: proto::ReadBlockerRequest,
) -> Result<proto::Blocker> {
    positive(req.id, "ID")?;
    with_ctx(conn, caller, |ctx| {
        let me = ctx.human()?;
        let row = require_row(ctx, req.id)?;
        if !may_answer(ctx, &me, &row)? {
            bail!(
                "only {}'s owner can mark its blockers read",
                row.creator.name
            );
        }
        if !row.informational {
            bail!(
                "blocker #{} needs an answer; reading it does not close it",
                row.id
            );
        }
        if row.outcome.is_none() {
            blockers::event(ctx.conn, row.id, "read", &me, &ctx.now_s, None, None, None)?;
        }
        as_proto(ctx, &me, require_row(ctx, req.id)?)
    })
}

#[cfg(test)]
#[path = "threads/tests.rs"]
mod tests;
