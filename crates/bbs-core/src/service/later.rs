//! A human's "Later" queue (later-queue.v1): messages saved for an agent, to
//! send when it is free. The human is always the authenticated caller; no
//! request field names one. A saved message is not mail: no agent sees it
//! until it is sent.

use anyhow::{Result, bail};
use rusqlite::Connection;

use super::{Caller, send_direct, threads, validate_body, with_ctx};
use crate::db::{self, later as store};
use crate::proto;

/// The most messages one human may keep for one agent, and for none.
pub const MAX_LATER_PER_AGENT: i64 = 50;

fn message(row: store::Row) -> proto::LaterMessage {
    proto::LaterMessage {
        id: row.id,
        agent_id: row.agent_id.unwrap_or(0),
        agent: row.agent,
        retired: row.retired,
        body: row.body,
        created_at: row.created_at,
    }
}

/// Every message the caller has saved, retired agents' included.
pub fn list_later(
    conn: &mut Connection,
    caller: &Caller,
    _req: proto::ListLaterRequest,
) -> Result<proto::ListLaterResponse> {
    with_ctx(conn, caller, |ctx| {
        let me = ctx.human()?;
        Ok(proto::ListLaterResponse {
            messages: store::list(ctx.conn, me.id)?
                .into_iter()
                .map(message)
                .collect(),
            revision: store::revision(ctx.conn, me.id)? as u64,
        })
    })
}

/// The agent a request names, 0 for none, after refusing to save another
/// message for one that is not live or that has the most already.
fn check_agent(conn: &Connection, human: i64, agent_id: i64) -> Result<Option<i64>> {
    let agent = (agent_id != 0).then_some(agent_id);
    if agent.is_some() && !db::agent_is_live(conn, agent_id)? {
        bail!("a message for later needs a live agent; this one is unknown or retired");
    }
    if store::count(conn, human, agent)? >= MAX_LATER_PER_AGENT {
        let whose = if agent.is_some() {
            "for this agent"
        } else {
            "without an agent"
        };
        bail!(
            "you already have {MAX_LATER_PER_AGENT} messages saved {whose}; \
             send or discard one first"
        );
    }
    Ok(agent)
}

/// Save a message for one live agent, or for none yet.
pub fn add_later(
    conn: &mut Connection,
    caller: &Caller,
    req: proto::AddLaterRequest,
) -> Result<proto::LaterChange> {
    validate_body(&req.body)?;
    with_ctx(conn, caller, |ctx| {
        let me = ctx.human()?;
        let agent = check_agent(ctx.conn, me.id, req.agent_id)?;
        let (id, revision) = store::add(ctx.conn, me.id, agent, &req.body, &ctx.now_s)?;
        let row = store::get(ctx.conn, me.id, id)?.expect("just saved");
        Ok(proto::LaterChange {
            message: Some(message(row)),
            revision: revision as u64,
        })
    })
}

/// Replace the text of one of the caller's saved messages. The same text
/// again changes nothing, the revision included.
pub fn update_later(
    conn: &mut Connection,
    caller: &Caller,
    req: proto::UpdateLaterRequest,
) -> Result<proto::LaterChange> {
    validate_body(&req.body)?;
    with_ctx(conn, caller, |ctx| {
        let me = ctx.human()?;
        let Some(mut row) = store::get(ctx.conn, me.id, req.id)? else {
            bail!(
                "no saved message {}; it was already sent or discarded",
                req.id
            );
        };
        if row.retired {
            bail!("{} retired; discard the message instead", row.agent);
        }
        let revision = if row.body == req.body {
            store::revision(ctx.conn, me.id)?
        } else {
            store::update(ctx.conn, me.id, row.id, &req.body)?
        };
        row.body = req.body;
        Ok(proto::LaterChange {
            message: Some(message(row)),
            revision: revision as u64,
        })
    })
}

/// Save one of the caller's messages for another live agent, or for none,
/// instead. The same agent again changes nothing, the revision included.
pub fn move_later(
    conn: &mut Connection,
    caller: &Caller,
    req: proto::MoveLaterRequest,
) -> Result<proto::LaterChange> {
    with_ctx(conn, caller, |ctx| {
        let me = ctx.human()?;
        let Some(row) = store::get(ctx.conn, me.id, req.id)? else {
            bail!(
                "no saved message {}; it was already sent or discarded",
                req.id
            );
        };
        let revision = if row.agent_id.unwrap_or(0) == req.agent_id {
            store::revision(ctx.conn, me.id)?
        } else {
            let agent = check_agent(ctx.conn, me.id, req.agent_id)?;
            store::set_agent(ctx.conn, me.id, row.id, agent)?
        };
        let row = store::get(ctx.conn, me.id, row.id)?.expect("read above");
        Ok(proto::LaterChange {
            message: Some(message(row)),
            revision: revision as u64,
        })
    })
}

/// Discard one of the caller's saved messages.
pub fn delete_later(
    conn: &mut Connection,
    caller: &Caller,
    req: proto::DeleteLaterRequest,
) -> Result<proto::LaterChange> {
    with_ctx(conn, caller, |ctx| {
        let me = ctx.human()?;
        let Some(revision) = store::remove(ctx.conn, me.id, req.id)? else {
            bail!(
                "no saved message {}; it was already sent or discarded",
                req.id
            );
        };
        Ok(proto::LaterChange {
            message: None,
            revision: revision as u64,
        })
    })
}

/// Send one of the caller's saved messages to its agent, as an ordinary
/// direct message or in a new thread, and remove it in the same transaction, so a repeated
/// request finds it gone rather than sending it twice.
pub fn send_later(
    conn: &mut Connection,
    caller: &Caller,
    req: proto::SendLaterRequest,
) -> Result<proto::SendLaterResponse> {
    with_ctx(conn, caller, |ctx| {
        let me = ctx.human()?;
        let Some(row) = store::get(ctx.conn, me.id, req.id)? else {
            bail!(
                "no saved message {}; it was already sent or discarded",
                req.id
            );
        };
        if row.retired {
            bail!("{} retired; discard the message instead", row.agent);
        }
        let Some(agent_id) = row.agent_id else {
            bail!("not sent: this message is for no agent yet; pick one first");
        };
        if req.agent_id.is_some_and(|seen| seen != agent_id) {
            bail!("not sent: this message is for {} now", row.agent);
        }
        let (sent, thread_id) = if req.thread {
            (None, Some(threads::open(ctx, &me, row.agent, row.body)?))
        } else {
            let target = db::Principal {
                kind: db::Kind::Agent,
                id: agent_id,
                name: row.agent,
            };
            let sent = send_direct(ctx, (&me, ""), (target, ""), &row.body, None)?;
            (Some(sent), None)
        };
        let revision = store::remove(ctx.conn, me.id, row.id)?.expect("read above");
        Ok(proto::SendLaterResponse {
            sent,
            revision: revision as u64,
            thread_id,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service;

    struct Board {
        conn: Connection,
        will: Caller,
        ada: Caller,
        mateo: (Caller, i64),
    }

    fn human(conn: &mut Connection, name: &str) -> Caller {
        service::ensure_human(conn, proto::EnsureHumanRequest { name: name.into() }).unwrap();
        Caller {
            human: Some(name.into()),
            ..Default::default()
        }
    }

    fn agent(conn: &mut Connection, owner: &Caller, name: &str) -> (Caller, i64) {
        let token = service::register(
            conn,
            owner,
            proto::RegisterRequest {
                name: Some(name.into()),
                ..Default::default()
            },
        )
        .unwrap()
        .token;
        let caller = Caller {
            token: Some(token),
            ..Default::default()
        };
        let id = service::whoami(conn, &caller).unwrap().id;
        (caller, id)
    }

    impl Board {
        fn new() -> Board {
            let mut conn = Connection::open_in_memory().unwrap();
            db::migrate(&mut conn).unwrap();
            let will = human(&mut conn, "will");
            let ada = human(&mut conn, "ada");
            let mateo = agent(&mut conn, &will, "Mateo");
            Board {
                conn,
                will,
                ada,
                mateo,
            }
        }

        fn add(&mut self, who: &Caller, agent_id: i64, body: &str) -> Result<proto::LaterChange> {
            add_later(
                &mut self.conn,
                who,
                proto::AddLaterRequest {
                    agent_id,
                    body: body.into(),
                },
            )
        }

        fn update(&mut self, who: &Caller, id: i64, body: &str) -> Result<proto::LaterChange> {
            update_later(
                &mut self.conn,
                who,
                proto::UpdateLaterRequest {
                    id,
                    body: body.into(),
                },
            )
        }

        fn list(&mut self, who: &Caller) -> proto::ListLaterResponse {
            list_later(&mut self.conn, who, proto::ListLaterRequest {}).unwrap()
        }

        fn send(&mut self, who: &Caller, id: i64) -> Result<proto::SendLaterResponse> {
            send_later(
                &mut self.conn,
                who,
                proto::SendLaterRequest {
                    id,
                    ..Default::default()
                },
            )
        }

        fn start_thread(&mut self, who: &Caller, id: i64) -> Result<proto::SendLaterResponse> {
            send_later(
                &mut self.conn,
                who,
                proto::SendLaterRequest {
                    id,
                    thread: true,
                    ..Default::default()
                },
            )
        }

        fn move_to(&mut self, who: &Caller, id: i64, agent_id: i64) -> Result<proto::LaterChange> {
            move_later(
                &mut self.conn,
                who,
                proto::MoveLaterRequest { id, agent_id },
            )
        }

        fn delete(&mut self, who: &Caller, id: i64) -> Result<proto::LaterChange> {
            delete_later(&mut self.conn, who, proto::DeleteLaterRequest { id })
        }

        fn summary_revision(&mut self, who: &Caller) -> Option<u64> {
            service::agent_summary(&mut self.conn, who, proto::AgentSummaryRequest {})
                .unwrap()
                .later_revision
        }

        /// The bodies of the agent's unread mail.
        fn inbox(&mut self, agent: &Caller) -> Vec<String> {
            service::read(&mut self.conn, agent, proto::ReadRequest::default())
                .unwrap()
                .messages
                .into_iter()
                .map(|m| m.body)
                .collect()
        }
    }

    #[test]
    fn saved_messages_are_private_and_reach_no_agent_until_sent() {
        let mut b = Board::new();
        let (will, ada) = (b.will.clone(), b.ada.clone());
        let (mateo, mateo_id) = b.mateo.clone();
        assert_eq!(b.summary_revision(&will), Some(0));
        let first = b.add(&will, mateo_id, "after the release").unwrap();
        b.add(&will, mateo_id, "then the docs").unwrap();
        // Another human's agents, too: a human may save for any live agent.
        b.add(&ada, mateo_id, "ada's").unwrap();
        let mine = b.list(&will);
        let bodies: Vec<_> = mine.messages.iter().map(|m| m.body.as_str()).collect();
        assert_eq!(bodies, ["after the release", "then the docs"]);
        assert_eq!(mine.revision, 2);
        assert_eq!(b.summary_revision(&will), Some(2));
        assert_eq!(b.list(&ada).messages.len(), 1);
        assert!(b.inbox(&mateo).is_empty());
        // Agents can't use the queue at all.
        assert!(b.add(&mateo, mateo_id, "x").is_err());
        assert!(list_later(&mut b.conn, &mateo, proto::ListLaterRequest {}).is_err());
        // Nor can another human send or discard Will's message.
        let id = first.message.unwrap().id;
        assert!(b.send(&ada, id).is_err());
        assert!(b.delete(&ada, id).is_err());
        assert_eq!(b.list(&will).messages.len(), 2);
    }

    #[test]
    fn sending_delivers_once_and_removes_the_message() {
        let mut b = Board::new();
        let will = b.will.clone();
        let (mateo, mateo_id) = b.mateo.clone();
        let id = b
            .add(&will, mateo_id, "now you're free")
            .unwrap()
            .message
            .unwrap()
            .id;
        let sent = b.send(&will, id).unwrap();
        assert!(sent.sent.unwrap().id.is_some());
        assert_eq!(sent.revision, 2);
        assert_eq!(b.inbox(&mateo), ["now you're free"]);
        assert!(b.list(&will).messages.is_empty());
        // A second Send (a double click, another tab) finds it gone.
        let again = b.send(&will, id).unwrap_err();
        assert!(
            format!("{again:#}").contains("already sent or discarded"),
            "{again:#}"
        );
        assert!(b.inbox(&mateo).is_empty());
    }

    #[test]
    fn editing_replaces_the_text_that_is_sent() {
        let mut b = Board::new();
        let (will, ada) = (b.will.clone(), b.ada.clone());
        let (mateo, mateo_id) = b.mateo.clone();
        let id = b.add(&will, mateo_id, "draft").unwrap().message.unwrap().id;
        let kept = b.add(&will, mateo_id, "kept").unwrap().message.unwrap().id;
        let change = b.update(&will, id, "final").unwrap();
        assert_eq!(change.message.unwrap().body, "final");
        assert_eq!(change.revision, 3);
        assert_eq!(b.summary_revision(&will), Some(3));
        // The same text again is no change.
        assert_eq!(b.update(&will, id, "final").unwrap().revision, 3);
        // Only its human may edit it, and never to a blank or oversized body.
        assert!(b.update(&ada, id, "ada's").is_err());
        assert!(b.update(&mateo, id, "mine").is_err());
        assert!(b.update(&will, id, "  ").is_err());
        let long = "x".repeat(service::MAX_BODY_BYTES + 1);
        assert!(b.update(&will, id, &long).is_err());
        let bodies: Vec<_> = b.list(&will).messages.into_iter().map(|m| m.body).collect();
        assert_eq!(bodies, ["final", "kept"]);
        b.send(&will, id).unwrap();
        assert_eq!(b.inbox(&mateo), ["final"]);
        // A late save finds a sent message gone.
        let err = b.update(&will, id, "too late").unwrap_err();
        assert!(format!("{err:#}").contains("already sent"), "{err:#}");
        service::bye(&mut b.conn, &mateo).unwrap();
        let err = b.update(&will, kept, "x").unwrap_err();
        assert!(format!("{err:#}").contains("retired"), "{err:#}");
    }

    #[test]
    fn a_moved_message_goes_to_its_new_agent_only() {
        let mut b = Board::new();
        let (will, ada) = (b.will.clone(), b.ada.clone());
        let (mateo, mateo_id) = b.mateo.clone();
        // Another human's agent will do, as when saving.
        let (ines, ines_id) = agent(&mut b.conn, &ada, "Ines");
        let id = b.add(&will, mateo_id, "hello").unwrap().message.unwrap().id;
        let change = b.move_to(&will, id, ines_id).unwrap();
        let moved = change.message.unwrap();
        assert_eq!((moved.id, moved.agent_id), (id, ines_id));
        assert_eq!(
            (moved.agent.as_str(), moved.body.as_str()),
            ("Ines", "hello")
        );
        assert_eq!(change.revision, 2);
        assert_eq!(b.summary_revision(&will), Some(2));
        // The same agent again is no change.
        assert_eq!(b.move_to(&will, id, ines_id).unwrap().revision, 2);
        // Only its human may move it, and only to an agent that exists.
        assert!(b.move_to(&ada, id, mateo_id).is_err());
        assert!(b.move_to(&mateo, id, mateo_id).is_err());
        assert!(b.move_to(&will, id, -1).is_err());
        assert!(b.move_to(&will, id, 999).is_err());
        // A page still showing the old agent can't send it to the new one.
        let stale = proto::SendLaterRequest {
            id,
            agent_id: Some(mateo_id),
            ..Default::default()
        };
        let err = send_later(&mut b.conn, &will, stale).unwrap_err();
        assert!(format!("{err:#}").contains("for Ines now"), "{err:#}");
        let seen = proto::SendLaterRequest {
            id,
            agent_id: Some(ines_id),
            ..Default::default()
        };
        send_later(&mut b.conn, &will, seen).unwrap();
        assert_eq!(b.inbox(&ines), ["hello"]);
        assert!(b.inbox(&mateo).is_empty());
        let err = b.move_to(&will, id, mateo_id).unwrap_err();
        assert!(format!("{err:#}").contains("already sent"), "{err:#}");
    }

    #[test]
    fn a_saved_message_opens_a_thread_once() {
        let mut b = Board::new();
        let (will, ada) = (b.will.clone(), b.ada.clone());
        let (mateo, mateo_id) = b.mateo.clone();
        let id = b.add(&will, mateo_id, "hello").unwrap().message.unwrap().id;
        let sent = b.start_thread(&will, id).unwrap();
        assert!(sent.sent.is_none());
        let thread = service::get_thread(
            &mut b.conn,
            &will,
            proto::GetThreadRequest {
                id: sent.thread_id.unwrap(),
            },
        )
        .unwrap();
        assert!(thread.waiting);
        assert_eq!(thread.opening[0].body, "hello");
        assert_eq!(b.inbox(&mateo), ["hello"]);
        assert!(b.list(&will).messages.is_empty());
        assert!(b.start_thread(&will, id).is_err());
        assert!(b.inbox(&mateo).is_empty());

        // Only an agent's owner has threads with it: refused, and kept.
        let id = b.add(&ada, mateo_id, "hi").unwrap().message.unwrap().id;
        let err = b.start_thread(&ada, id).unwrap_err();
        assert!(format!("{err:#}").contains("not your agent"), "{err:#}");
        assert_eq!(b.list(&ada).messages.len(), 1);
        assert!(b.inbox(&mateo).is_empty());
    }

    #[test]
    fn a_message_for_no_agent_waits_for_one() {
        let mut b = Board::new();
        let will = b.will.clone();
        let (mateo, mateo_id) = b.mateo.clone();
        let saved = b.add(&will, 0, "for whom?").unwrap().message.unwrap();
        assert_eq!((saved.agent_id, saved.agent.as_str()), (0, ""));
        assert!(!saved.retired);
        assert_eq!(b.list(&will).messages, std::slice::from_ref(&saved));
        assert!(b.update(&will, saved.id, "for you").is_ok());
        let err = b.send(&will, saved.id).unwrap_err();
        assert!(format!("{err:#}").contains("no agent yet"), "{err:#}");
        assert_eq!(b.list(&will).messages.len(), 1);
        b.move_to(&will, saved.id, mateo_id).unwrap();
        // And back: a message can lose its agent, too.
        let revision = b.move_to(&will, saved.id, 0).unwrap().revision;
        assert_eq!(b.move_to(&will, saved.id, 0).unwrap().revision, revision);
        assert!(b.send(&will, saved.id).is_err());
        b.move_to(&will, saved.id, mateo_id).unwrap();
        b.send(&will, saved.id).unwrap();
        assert_eq!(b.inbox(&mateo), ["for you"]);
        // Its limit is its own, apart from any agent's.
        for i in 0..MAX_LATER_PER_AGENT {
            b.add(&will, 0, &format!("m{i}")).unwrap();
        }
        let err = b.add(&will, 0, "one more").unwrap_err();
        assert!(format!("{err:#}").contains("without an agent"), "{err:#}");
        b.add(&will, mateo_id, "still room").unwrap();
    }

    #[test]
    fn moving_rescues_a_retired_agents_message_and_keeps_the_limit() {
        let mut b = Board::new();
        let will = b.will.clone();
        let (mateo, mateo_id) = b.mateo.clone();
        let (_, ines_id) = agent(&mut b.conn, &will, "Ines");
        let id = b
            .add(&will, mateo_id, "rescued")
            .unwrap()
            .message
            .unwrap()
            .id;
        let theirs = b.add(&will, ines_id, "stays").unwrap().message.unwrap().id;
        service::bye(&mut b.conn, &mateo).unwrap();
        assert!(b.move_to(&will, theirs, mateo_id).is_err());
        assert!(
            !b.move_to(&will, id, ines_id)
                .unwrap()
                .message
                .unwrap()
                .retired
        );
        let (_, full_id) = agent(&mut b.conn, &will, "Full");
        for i in 0..MAX_LATER_PER_AGENT {
            b.add(&will, full_id, &format!("m{i}")).unwrap();
        }
        let err = b.move_to(&will, id, full_id).unwrap_err();
        assert!(format!("{err:#}").contains("already have"), "{err:#}");
        assert_eq!(b.list(&will).messages[0].agent_id, ines_id);
    }

    #[test]
    fn discarding_removes_and_retirement_blocks_sending() {
        let mut b = Board::new();
        let will = b.will.clone();
        let (mateo, mateo_id) = b.mateo.clone();
        let keep = b.add(&will, mateo_id, "keep").unwrap().message.unwrap().id;
        let drop = b.add(&will, mateo_id, "drop").unwrap().message.unwrap().id;
        assert_eq!(b.delete(&will, drop).unwrap().revision, 3);
        assert!(b.delete(&will, drop).is_err());
        service::bye(&mut b.conn, &mateo).unwrap();
        let listed = b.list(&will).messages;
        assert_eq!(listed.len(), 1);
        assert!(listed[0].retired);
        let err = b.send(&will, keep).unwrap_err();
        assert!(format!("{err:#}").contains("retired"), "{err:#}");
        // Still listed after the refusal, and it can be discarded.
        assert_eq!(b.list(&will).messages.len(), 1);
        b.delete(&will, keep).unwrap();
        assert!(b.list(&will).messages.is_empty());
        // A retired agent takes no new messages.
        assert!(b.add(&will, mateo_id, "late").is_err());
    }

    #[test]
    fn bodies_and_counts_are_bounded() {
        let mut b = Board::new();
        let will = b.will.clone();
        let mateo_id = b.mateo.1;
        assert!(b.add(&will, mateo_id, "  ").is_err());
        assert!(
            b.add(&will, mateo_id, &"x".repeat(service::MAX_BODY_BYTES + 1))
                .is_err()
        );
        assert!(b.add(&will, -1, "x").is_err());
        assert!(b.add(&will, 999, "x").is_err());
        for i in 0..MAX_LATER_PER_AGENT {
            b.add(&will, mateo_id, &format!("m{i}")).unwrap();
        }
        let err = b.add(&will, mateo_id, "one more").unwrap_err();
        assert!(
            format!("{err:#}").contains("send or discard one first"),
            "{err:#}"
        );
    }
}
