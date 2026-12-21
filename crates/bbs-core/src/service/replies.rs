//! Replies with cc (D138 items 6 and 7), as Hub's `PlanReply`: reply-all,
//! the checks before a threaded reply-all, and the quote a reply adds for
//! a cc who never received the message it answers. Nothing is sent here:
//! the plan says what to send, and the client sends it with `Send` or
//! `HubGroupPost`.
//!
//! Planning runs in steps under the database lock. Between them the server
//! asks the candidate group's home Directory whether it is a group, and for
//! a threaded reply-all the group's home whether it admitted the root and
//! whether the caller may post.

use anyhow::{Result, bail};
use rusqlite::Connection;

use super::cc::{native_ref, resolve};
use super::integration::{InvalidRequest, RemoteQuery, remote_directory_query};
use super::{Caller, Ctx, with_ctx};
use crate::cc::{MAX, same_address};
use crate::db;
use crate::entity::{self, remote_display};
use crate::hub_proto::msgproto_v1 as mp;
use crate::proto;

/// Quote limits: a quote is a header line and at most this many lines and
/// bytes of the message's text (Hub's `quoteLines` and `quoteBytes`).
const QUOTE_LINES: usize = 4;
const QUOTE_BYTES: usize = 300;

/// Where a plan stands after a step.
// One per call, so the larger variant costs nothing worth boxing.
#[allow(clippy::large_enum_variant)]
pub enum Step {
    /// The plan, ready for the client.
    Done(proto::PlanReplyResponse),
    /// Reply-all of a message whose candidate group is in another
    /// namespace: ask its home's Directory for its kind, as the caller
    /// ([`kind_query`]), then go on with [`after_directory`].
    Kind(Pending),
    /// A threaded reply-all: make the follow-up checks.
    Group(GroupChecks),
}

/// A reply-all waiting for its candidate group's kind.
pub struct Pending {
    m: mp::Message,
    /// A complete member copy: its signed sender is the candidate group.
    copy: bool,
    candidate: mp::AddressRef,
    /// The sender to reply to.
    to: mp::AddressRef,
    to_shown: String,
    in_reply_to: mp::MessageRef,
    replier: mp::AddressRef,
    without: Vec<mp::EntityRef>,
    added: Vec<mp::AddressRef>,
    /// The plain reply offered when reply-all can't be sent as asked.
    plain: proto::PlanReplyResponse,
}

/// A threaded reply-all and the checks it needs before it is offered.
pub struct GroupChecks {
    pub group: proto::HubEntity,
    /// The root to look up in the group's history, when the message is a
    /// cc'd copy, which is unverified (D138 item 4).
    pub root_lookup: Option<String>,
    /// The caller's BBS name, as group reads offer senders.
    replier: String,
    plan: proto::PlanReplyResponse,
    plain: proto::PlanReplyResponse,
}

/// Plan a reply as the caller. Reply-all of a message whose candidate
/// group is elsewhere needs Directory next.
pub fn plan(conn: &mut Connection, caller: &Caller, req: &proto::PlanReplyRequest) -> Result<Step> {
    with_ctx(conn, caller, |ctx| plan_in(ctx, req))
}

/// [`plan`] on a board with no Hub integration: Directory can't answer, so
/// a reply-all whose group is elsewhere offers the plain reply.
pub fn plan_here(
    conn: &mut Connection,
    caller: &Caller,
    req: &proto::PlanReplyRequest,
) -> Result<proto::PlanReplyResponse> {
    match plan(conn, caller, req)? {
        Step::Done(r) => Ok(r),
        Step::Kind(p) => Ok(unknown_kind(p, "a local board has no Hub integration")),
        Step::Group(_) => unreachable!("a group's kind comes from Directory"),
    }
}

/// The directory query for a reply-all's candidate group, as the caller.
pub fn kind_query(
    conn: &mut Connection,
    caller: &Caller,
    candidate: &mp::AddressRef,
) -> Result<RemoteQuery> {
    let e = candidate.entity.clone().unwrap_or_default();
    remote_directory_query(
        conn,
        caller,
        &proto::RemoteDirectoryRequest {
            namespace: e.namespace,
            entity_id: e.entity_id,
            ..Default::default()
        },
    )
}

impl Pending {
    /// The address whose kind decides whether the message was sent to a
    /// group.
    pub fn candidate(&self) -> &mp::AddressRef {
        &self.candidate
    }
}

fn plan_in(ctx: &Ctx, req: &proto::PlanReplyRequest) -> Result<Step> {
    let me = ctx.actor()?;
    let id = req.message_id;
    if !req.without.is_empty() && !req.all {
        return Err(InvalidRequest("without trims a reply-all; set all".into()).into());
    }
    let source = match db::reply_source(ctx.conn, &me, "", id)? {
        Some(s) if s.mine && s.delivered => {
            bail!("message {id} is a notice to you; it can't be answered")
        }
        Some(s) if s.mine => bail!("you sent message {id}; send to its recipient instead"),
        Some(s) if s.delivered => s,
        Some(_) => bail!("message {id} was not delivered to you, so you can't reply to it"),
        None => bail!("no message {id}"),
    };
    let Some(m) = db::cc::common(ctx.conn, id)? else {
        bail!("no message {id}");
    };
    let copy = complete_copy(&m);
    let to_shown = match &source.target {
        db::ReplyTarget::GroupNotice if req.all => bail!(
            "reply-all is not offered on message {id}: it is a notice from group {}",
            shown(m.sender.as_ref())
        ),
        db::ReplyTarget::GroupNotice => bail!("a group notice has no sender to reply to"),
        db::ReplyTarget::Native(p, run) if run.is_empty() => p.name.clone(),
        db::ReplyTarget::Native(p, run) => format!("{}#{run}", p.name),
        db::ReplyTarget::Remote(r) => r.clone(),
    };
    let to = if copy {
        m.group_copy
            .as_ref()
            .and_then(|g| g.original_sender.clone())
    } else {
        m.sender.clone()
    }
    .unwrap_or_default();
    let in_reply_to = mp::MessageRef {
        namespace: source.answers.0.clone(),
        message_id: source.answers.1.clone(),
    };
    let replier = native_ref(ctx, &me)?;
    let added: Vec<mp::AddressRef> = resolve(ctx, &req.cc)?
        .into_iter()
        .map(|r| r.address)
        .collect();
    if !req.all {
        let plan = with_quote(
            proto::PlanReplyResponse {
                to: to_shown,
                cc: targets(ctx, &added)?,
                ..Default::default()
            },
            &m,
            &added,
        );
        return Ok(Step::Done(plan));
    }
    let without = req
        .without
        .iter()
        .map(|w| without_entity(ctx, w))
        .collect::<Result<Vec<_>>>()?;
    let orig_cc = original_cc(&m);
    let plain_cc = trim(
        &[orig_cc.as_slice(), &added].concat(),
        &replier,
        Some(&to),
        &without,
    );
    let plain = with_quote(
        proto::PlanReplyResponse {
            to: to_shown.clone(),
            cc: targets(ctx, &plain_cc)?,
            ..Default::default()
        },
        &m,
        &plain_cc,
    );
    // Whether the message was sent to a group is read from Directory,
    // never from where it was delivered: a member copy's signed sender,
    // otherwise the signed recipient.
    let candidate = if copy {
        m.sender.clone()
    } else {
        m.recipient.clone()
    }
    .unwrap_or_default();
    let pending = Pending {
        m,
        copy,
        candidate: candidate.clone(),
        to,
        to_shown,
        in_reply_to,
        replier,
        without,
        added,
        plain,
    };
    let ns = candidate
        .entity
        .as_ref()
        .map(|e| e.namespace.clone())
        .unwrap_or_default();
    if ns != db::namespace(ctx.conn)? {
        return Ok(Step::Kind(pending));
    }
    // Here: a human or agent, or one of this BBS's own groups, which have
    // no threads.
    let entity_id = candidate
        .entity
        .as_ref()
        .map(|e| e.entity_id.as_str())
        .unwrap_or_default();
    let kind = match db::local_entity(ctx.conn, entity_id, &candidate.address_id)? {
        Some(e) if e.principal.is_none() => {
            let name = local_group_name(ctx.conn, entity_id)?
                .map_or_else(|| shown(Some(&candidate)), |n| format!("@{n}"));
            return Ok(Step::Done(offer(
                pending.plain,
                format!(
                    "reply-all is not offered: {name} is a group of this BBS, whose messages \
                     have no threads"
                ),
            )));
        }
        Some(_) => Ok(Some("agent".to_string())),
        None => Ok(None),
    };
    after_kind_in(ctx, pending, kind)
}

/// The candidate group's kind from its home's directory: `Ok(None)` when it
/// has no active entry, `Err` when Directory could not answer.
pub fn kind_of(
    r: Result<mp::DirectoryResult, String>,
    candidate: &mp::AddressRef,
) -> Result<Option<String>, String> {
    let r = r?;
    if !r.error_code.is_empty() {
        return Err(format!("{}: {}", r.error_code, r.detail));
    }
    let e = candidate.entity.as_ref();
    Ok(r.entities
        .iter()
        .find(|d| d.entity.as_ref() == e)
        .filter(|d| d.lifecycle == mp::Lifecycle::Active as i32)
        .map(|d| d.kind.clone()))
}

/// The next step once Directory has answered for the candidate group, or
/// failed to: the directory result itself, so a group's thread-reply
/// preflight reads the same answer.
pub fn after_directory(
    conn: &mut Connection,
    caller: &Caller,
    p: Pending,
    r: Result<mp::DirectoryResult, String>,
) -> Result<Step> {
    let kind = kind_of(r.clone(), &p.candidate);
    let step = with_ctx(conn, caller, |ctx| after_kind_in(ctx, p, kind))?;
    // D133's preflight, on the same answer: the group is active and its
    // default address takes thread replies.
    if let (Step::Group(g), Ok(r)) = (&step, &r)
        && let Err(e) = super::hub_groups::check_thread_reply(r, &g.group)
    {
        let Step::Group(g) = step else { unreachable!() };
        return Ok(Step::Done(offer(
            g.plain,
            format!("reply-all is not sent as a thread follow-up: {e}"),
        )));
    }
    Ok(step)
}

fn unknown_kind(p: Pending, why: &str) -> proto::PlanReplyResponse {
    let what = shown(Some(&p.candidate));
    offer(
        p.plain,
        format!("reply-all is not offered: could not tell whether {what} is a group ({why})"),
    )
}

fn after_kind_in(ctx: &Ctx, p: Pending, kind: Result<Option<String>, String>) -> Result<Step> {
    let what = shown(Some(&p.candidate));
    let kind = match kind {
        Err(e) => return Ok(Step::Done(unknown_kind(p, &e))),
        // No active entry (unlisted or retired): it may have been a group.
        Ok(None) => return Ok(Step::Done(unknown_kind(p, "no active directory entry"))),
        Ok(Some(k)) => k,
    };
    match kind.as_str() {
        "group" | "human" | "agent" | "service" => {}
        _ => {
            return Ok(Step::Done(unknown_kind(
                p,
                &format!("unknown kind {kind:?}"),
            )));
        }
    }
    if kind != "group" {
        if p.copy {
            return Ok(Step::Done(offer(
                p.plain,
                format!("reply-all is not offered: the copy's sender {what} is not a group"),
            )));
        }
        let list = trim(
            &[
                std::slice::from_ref(&p.candidate),
                p.m.cc.as_slice(),
                p.added.as_slice(),
            ]
            .concat(),
            &p.replier,
            Some(&p.to),
            &p.without,
        );
        too_many(ctx, &list)?;
        let plan = with_quote(
            proto::PlanReplyResponse {
                to: p.to_shown,
                cc: targets(ctx, &list)?,
                ..Default::default()
            },
            &p.m,
            &list,
        );
        return Ok(Step::Done(plan));
    }

    // A message in a group: a thread follow-up under its root, with cc the
    // original sender and cc, so a writer who is not a member still hears.
    let group = p.candidate.entity.clone().unwrap_or_default();
    let root = match (&p.m.thread, &p.m.group_copy) {
        (Some(t), _) => t.root.clone(),
        (None, Some(gc)) if p.copy => gc.original.clone(),
        _ => p.m.id.clone(),
    }
    .unwrap_or_default();
    let list = trim(
        &[
            std::slice::from_ref(&p.to),
            original_cc(&p.m).as_slice(),
            p.added.as_slice(),
        ]
        .concat(),
        &p.replier,
        None,
        &p.without,
    );
    too_many(ctx, &list)?;
    let root_text = format!("{}:{}", root.namespace, root.message_id);
    let parent = format!("{}:{}", p.in_reply_to.namespace, p.in_reply_to.message_id);
    let plan = proto::PlanReplyResponse {
        to: format!("{}@{}", group.entity_id, group.namespace),
        cc: targets(ctx, &list)?,
        group: Some(proto::HubEntity {
            namespace: group.namespace.clone(),
            entity_id: group.entity_id.clone(),
        }),
        in_reply_to: if parent == root_text {
            String::new()
        } else {
            parent
        },
        thread_root: root_text.clone(),
        ..Default::default()
    };
    let me = ctx.actor()?;
    Ok(Step::Group(GroupChecks {
        group: plan.group.clone().unwrap_or_default(),
        root_lookup: cc_copy(&p.m, &p.replier).then_some(root_text),
        replier: me.name,
        plan,
        plain: p.plain,
    }))
}

impl GroupChecks {
    /// The group as `ENTITY@NAMESPACE`.
    fn group_shown(&self) -> String {
        format!("{}@{}", self.group.entity_id, self.group.namespace)
    }

    /// The caller's BBS name.
    pub fn replier(&self) -> &str {
        &self.replier
    }

    /// Finish with the root lookup's answer (when one was needed) and the
    /// senders the group's info pages allow for a thread reply. A check
    /// that failed or could not be answered offers the plain reply.
    pub fn finish(
        self,
        root: Option<Result<proto::HubGroupHistoryResponse>>,
        senders: Result<proto::HubGroupResponse>,
    ) -> proto::PlanReplyResponse {
        match self.check(root, senders) {
            Ok(()) => self.plan,
            Err(e) => offer(
                self.plain,
                format!("reply-all is not sent as a thread follow-up: {e}"),
            ),
        }
    }

    fn check(
        &self,
        root: Option<Result<proto::HubGroupHistoryResponse>>,
        senders: Result<proto::HubGroupResponse>,
    ) -> Result<(), String> {
        let g = self.group_shown();
        let root_id = &self.plan.thread_root;
        if let Some(r) = root {
            let failed =
                |why: String| format!("could not check that {g} admitted root {root_id} ({why})");
            let r = r.map_err(|e| failed(format!("{e:#}")))?;
            if !r.error_code.is_empty() {
                return Err(failed(format!("{}: {}", r.error_code, r.detail)));
            }
            let Some(rec) = r.records.first() else {
                return Err(format!("{g} did not admit root {root_id}"));
            };
            let notice = rec.sender.as_ref().is_some_and(|s| {
                s.namespace == self.group.namespace && s.entity_id == self.group.entity_id
            });
            if notice {
                return Err(format!(
                    "root {root_id} is a notice from {g}, which has no thread"
                ));
            }
            if !rec.thread_root_id.is_empty() {
                return Err(format!("root {root_id} is a follow-up, not a thread root"));
            }
            if rec.thread_unknown {
                return Err(format!("root {root_id}'s thread is unknown to {g}"));
            }
        }
        let who = &self.replier;
        let s =
            senders.map_err(|e| format!("could not check that {who} may post in {g} ({e:#})"))?;
        if !s.error_code.is_empty() {
            return Err(format!(
                "could not check that {who} may post in {g} ({}: {})",
                s.error_code, s.detail
            ));
        }
        if !s.senders_complete {
            return Err(format!(
                "could not check that {who} may post in {g} ({})",
                s.detail
            ));
        }
        if s.senders.iter().any(|n| n.eq_ignore_ascii_case(who)) {
            return Ok(());
        }
        Err(format!(
            "{who} may not post in {g}'s threads: it holds no write grant and thread replies \
             are closed"
        ))
    }
}

/// The name of this installation's group with entity ID `entity_id`.
fn local_group_name(conn: &Connection, entity_id: &str) -> Result<Option<String>> {
    use rusqlite::OptionalExtension as _;
    Ok(conn
        .query_row(
            "SELECT g.name FROM entities e
             JOIN entity_local_bindings b ON b.entity_id = e.id
             JOIN bbs_groups g ON g.id = b.group_id
             WHERE e.entity_id = ?1 AND e.namespace = ?2",
            [entity_id, &db::namespace(conn)?],
            |r| r.get(0),
        )
        .optional()?)
}

/// The plain reply offered instead, with why reply-all was not.
fn offer(mut plain: proto::PlanReplyResponse, why: String) -> proto::PlanReplyResponse {
    plain.offer = why;
    plain
}

/// A member copy that names its original and sender.
fn complete_copy(m: &mp::Message) -> bool {
    m.group_copy
        .as_ref()
        .is_some_and(|g| g.original.is_some() && g.original_sender.is_some())
}

/// The original's cc: a complete copy's `original_cc`, else the message's.
fn original_cc(m: &mp::Message) -> Vec<mp::AddressRef> {
    match &m.group_copy {
        Some(gc) if complete_copy(m) => gc.original_cc.clone(),
        _ => m.cc.clone(),
    }
}

fn same_entity(a: &mp::AddressRef, e: Option<&mp::EntityRef>) -> bool {
    a.entity.is_some() && a.entity.as_ref() == e
}

/// An original that names the replier in its cc and that the replier did
/// not send: the replier received it as a cc, so its thread is unverified.
fn cc_copy(m: &mp::Message, replier: &mp::AddressRef) -> bool {
    let me = replier.entity.as_ref();
    m.group_copy.is_none()
        && !m.sender.as_ref().is_some_and(|s| same_entity(s, me))
        && m.cc.iter().any(|a| same_entity(a, me))
}

/// `list` without the replier's entity, `except`, the trimmed entities and
/// duplicates, in order.
fn trim(
    list: &[mp::AddressRef],
    replier: &mp::AddressRef,
    except: Option<&mp::AddressRef>,
    without: &[mp::EntityRef],
) -> Vec<mp::AddressRef> {
    let mut out: Vec<mp::AddressRef> = Vec::new();
    for a in list {
        let drop = same_entity(a, replier.entity.as_ref())
            || except.is_some_and(|x| same_address(a, x))
            || without.iter().any(|w| same_entity(a, Some(w)))
            || out.iter().any(|b| same_address(a, b));
        if !drop {
            out.push(a.clone());
        }
    }
    out
}

/// Refuse a reply-all naming more than [`MAX`] cc, listing them, so the
/// caller trims the list: nothing is truncated silently.
fn too_many(ctx: &Ctx, list: &[mp::AddressRef]) -> Result<()> {
    if list.len() > MAX {
        return Err(InvalidRequest(format!(
            "reply-all would name {} cc, more than {MAX}: {}; trim the list with without and \
             reply again",
            list.len(),
            targets(ctx, list)?.join(", ")
        ))
        .into());
    }
    Ok(())
}

/// An address as `SendRequest.cc` takes it, exactly: `id:ENTITY@NAMESPACE`
/// with its address and run. A native address has no runs, so a native
/// human's reply mailbox is its persistent address.
fn targets(ctx: &Ctx, list: &[mp::AddressRef]) -> Result<Vec<String>> {
    let local = db::namespace(ctx.conn)?;
    Ok(list
        .iter()
        .map(|a| {
            let e = a.entity.clone().unwrap_or_default();
            let run = match e.namespace == local {
                true => "",
                false => a.run_id.as_deref().unwrap_or(""),
            };
            remote_display(&e.namespace, &e.entity_id, &a.address_id, run)
        })
        .collect())
}

/// An address as a quote's header names it: `ENTITY@NAMESPACE[#RUN]`.
fn shown(a: Option<&mp::AddressRef>) -> String {
    let Some(a) = a else {
        return "?".into();
    };
    let e = a.entity.clone().unwrap_or_default();
    remote_display(
        &e.namespace,
        &e.entity_id,
        &a.address_id,
        a.run_id.as_deref().unwrap_or(""),
    )
    .trim_start_matches("id:")
    .to_string()
}

/// A `without` entry as an entity: a name or `id:` address as cc takes it,
/// else `ENTITY@NAMESPACE`. A run names its entity.
fn without_entity(ctx: &Ctx, w: &str) -> Result<mp::EntityRef> {
    let w = w.trim();
    let w = w.split_once('#').map_or(w, |(e, _)| e);
    if let Ok(found) = resolve(ctx, &[w.to_string()])
        && let Some(e) = found.into_iter().next().and_then(|r| r.address.entity)
    {
        return Ok(e);
    }
    let bare = w.strip_prefix("id:").unwrap_or(w);
    if let Some((entity_id, namespace)) = bare.rsplit_once('@')
        && entity::valid_entity_id(entity_id)
        && db::validate_namespace(namespace.split(':').next().unwrap_or("")).is_ok()
    {
        return Ok(mp::EntityRef {
            namespace: namespace.split(':').next().unwrap_or("").to_string(),
            entity_id: entity_id.to_string(),
        });
    }
    Err(InvalidRequest(format!(
        "without {w:?}: not a human or agent here, an id: address or ENTITY@NAMESPACE"
    ))
    .into())
}

/// Put [`quote`]'s quote of `m` ahead of the plan's text, when `cc` names
/// someone who never received `m`.
fn with_quote(
    mut plan: proto::PlanReplyResponse,
    m: &mp::Message,
    cc: &[mp::AddressRef],
) -> proto::PlanReplyResponse {
    plan.quote = quote(m, cc);
    plan
}

/// The short quote of `m` a reply that is not a thread follow-up puts at
/// the top of its body when it names a cc who was neither `m`'s author nor
/// one of its receivers (its signed recipient and cc, plus `original_cc` on
/// a member copy), so that cc can read what is answered (D138 item 7), as
/// Hub's `Quote`. Otherwise it is empty. The format:
///
/// ```text
/// > ann@work wrote (work:7Hq2LbX1pQ9sWm3TzR8vYc):
/// > the first lines of the text, at most 4 lines and 300 bytes, then …
///
/// ```
pub fn quote(m: &mp::Message, cc: &[mp::AddressRef]) -> String {
    let (author, id) = match &m.group_copy {
        Some(gc) if complete_copy(m) => (gc.original_sender.as_ref(), gc.original.as_ref()),
        _ => (m.sender.as_ref(), m.id.as_ref()),
    };
    let mut known: Vec<&mp::AddressRef> = m.recipient.iter().chain(&m.cc).collect();
    if complete_copy(m)
        && let Some(gc) = &m.group_copy
    {
        known.extend(&gc.original_cc);
    }
    known.extend(author);
    let fresh = cc
        .iter()
        .any(|a| !known.iter().any(|k| same_entity(a, k.entity.as_ref())));
    if !fresh {
        return String::new();
    }
    let mut text = String::from_utf8_lossy(&m.body).into_owned();
    let mut cut = false;
    let lines: Vec<&str> = text.split('\n').collect();
    if lines.len() > QUOTE_LINES {
        text = lines[..QUOTE_LINES].join("\n");
        cut = true;
    }
    if text.len() > QUOTE_BYTES {
        let mut end = QUOTE_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        cut = true;
    }
    if cut {
        text.push_str(" …");
    }
    let id = id.map_or_else(
        || "?".into(),
        |r| format!("{}:{}", r.namespace, r.message_id),
    );
    let mut out = format!("> {} wrote ({id}):\n", shown(author));
    for line in text.split('\n') {
        out.push_str(format!("> {line}").trim_end_matches(' '));
        out.push('\n');
    }
    out.push('\n');
    out
}

#[cfg(test)]
mod tests;
