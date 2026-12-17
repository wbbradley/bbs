//! Durable per-owner restart barriers. Reading mail is not completing a turn:
//! the runner must separately acknowledge the final notice after becoming idle.
use anyhow::{Result, bail};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};

use super::{Caller, Ctx, Watched, fmt_time, with_ctx};
use crate::entity::EntityKind;
use crate::{db, proto};

/// The message every owned agent gets when its human starts restart preparation.
pub const NOTICE: &str = "BBS restart preparation: delivery of new messages is paused. Finish your active turns and queued work, then become idle. Your headless process may be restarted. Record any long-running background tasks that you will need to restart or check after restart. Delivery resumes only when your human explicitly resumes it.";

pub fn agent_drain(
    conn: &mut Connection,
    caller: &Caller,
    req: proto::AgentDrainRequest,
) -> Result<proto::AgentDrainResponse> {
    agent_drain_with_changes(conn, caller, req).map(|(response, _)| response)
}

/// The transport wakes watchers only for changes to drain state or notifications,
/// never for an unchanged status poll or an identity's debounced activity touch.
pub fn agent_drain_with_changes(
    conn: &mut Connection,
    caller: &Caller,
    req: proto::AgentDrainRequest,
) -> Result<(proto::AgentDrainResponse, bool)> {
    with_ctx(conn, caller, |ctx| {
        let me = ctx.human()?;
        let mut changed = false;
        match req.action.as_str() {
            "" => {}
            "resume" => {
                ctx.conn.execute(
                    "DELETE FROM agent_drain_targets WHERE human_id = ?1",
                    [me.id],
                )?;
                changed = ctx
                    .conn
                    .execute("DELETE FROM agent_drains WHERE human_id = ?1", [me.id])?
                    > 0;
            }
            "start" => {
                let exists: bool = ctx.conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM agent_drains WHERE human_id = ?1)",
                    [me.id],
                    |r| r.get(0),
                )?;
                if !exists {
                    changed = true;
                    // Snapshot every live owned agent a headless runner may drive,
                    // including offline and older runners that never reported a client
                    // kind: they must never silently disappear from the safety
                    // assessment. An agent last seen from another client, such as an
                    // interactive session's CLI, can't confirm and isn't restarted;
                    // the snapshot names it, like the send-only ones left out.
                    let ids = ctx.conn.prepare("SELECT a.id FROM agents a JOIN agent_owners o ON o.agent_id = a.id WHERE o.human_id = ?1 AND a.retired_at IS NULL AND a.send_only = 0 AND (a.client_kind IS NULL OR a.client_kind = ?2) ORDER BY a.id")?
                        .query_map(params![me.id, crate::protocol::HEADLESS], |r| r.get::<_, i64>(0))?.collect::<Result<Vec<_>, _>>()?;
                    let deadline = fmt_time(ctx.now + chrono::Duration::minutes(20));
                    ctx.conn.execute("INSERT INTO agent_drains(human_id, watermark, deadline, status) VALUES (?1, 0, ?2, 'draining')", params![me.id, deadline])?;
                    for id in ids {
                        let message = db::insert_message(
                            ctx.conn,
                            &me,
                            db::To::Direct(db::Kind::Agent, id),
                            NOTICE,
                            &ctx.now_s,
                        )?;
                        ctx.conn.execute("INSERT INTO agent_drain_targets(human_id, agent_id, final_message_id) VALUES (?1, ?2, ?3)", params![me.id, id, message])?;
                    }
                    ctx.conn.execute("UPDATE agent_drains SET watermark = (SELECT coalesce(max(id), 0) FROM messages) WHERE human_id = ?1", [me.id])?;
                }
            }
            _ => bail!("agent drain action must be start, resume, or empty"),
        }
        changed |= reconcile(ctx)? > 0;
        Ok((snapshot(ctx, me.id)?, changed))
    })
}

/// Mark one live agent send-only, or not; only its owner may. A drain already
/// waiting for it stops waiting. The agent is not told: nothing reads its mail.
pub fn set_send_only(
    conn: &mut Connection,
    caller: &Caller,
    req: proto::SetSendOnlyRequest,
) -> Result<proto::SetSendOnlyResponse> {
    with_ctx(conn, caller, |ctx| {
        let me = ctx.human()?;
        let Some(agent) = db::live_agent_by_name(ctx.conn, &req.agent)? else {
            bail!("no live agent named {:?}", req.agent);
        };
        if db::agent_owner_id(ctx.conn, agent.id)? != Some(me.id) {
            bail!("{} is not your agent", agent.name);
        }
        let changed = db::set_send_only(ctx.conn, agent.id, req.send_only)?;
        if changed {
            tracing::info!(
                by = me.name,
                agent = agent.name,
                send_only = req.send_only,
                "set send-only"
            );
            reconcile(ctx)?;
        }
        Ok(proto::SetSendOnlyResponse {
            agent: agent.name,
            send_only: req.send_only,
            changed,
        })
    })
}

/// The longest reason kept, in bytes.
const MAX_UNCONFIRMED: usize = 500;

fn truncate(s: &str, max: usize) -> String {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

pub fn report_drain(
    conn: &mut Connection,
    caller: &Caller,
    req: proto::ReportDrainRequest,
) -> Result<proto::Empty> {
    report_drain_with_changes(conn, caller, req).map(|(response, _)| response)
}

pub fn report_drain_with_changes(
    conn: &mut Connection,
    caller: &Caller,
    req: proto::ReportDrainRequest,
) -> Result<(proto::Empty, bool)> {
    if req.completed_through < 0 {
        bail!("completed message id must not be negative");
    }
    with_ctx(conn, caller, |ctx| {
        let me = ctx.agent()?;
        let unconfirmed = req
            .unconfirmed
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| truncate(s, MAX_UNCONFIRMED));
        // A finished target needs no reason; an unfinished one shows the
        // newest the runner reported.
        let updated = ctx.conn.execute(
            "UPDATE agent_drain_targets SET completed = 1, unconfirmed = NULL
             WHERE agent_id = ?1 AND final_message_id <= ?2 AND completed = 0",
            params![me.id, req.completed_through],
        )? + ctx.conn.execute(
            "UPDATE agent_drain_targets SET unconfirmed = ?2
             WHERE agent_id = ?1 AND completed = 0 AND unconfirmed IS NOT ?2",
            params![me.id, unconfirmed],
        )?;
        let reconciled = reconcile(ctx)?;
        Ok((proto::Empty {}, updated > 0 || reconciled > 0))
    })
}

/// The caller's barrier, without reconciling it: a watch reads it after the
/// changes that move it, and the scheduler records a timeout.
pub fn agent_drain_status(
    conn: &mut Connection,
    caller: &Caller,
    _req: proto::AgentDrainWatchRequest,
) -> Result<proto::AgentDrainResponse> {
    with_ctx(conn, caller, |ctx| {
        let me = ctx.human()?;
        snapshot(ctx, me.id)
    })
}

impl Watched for proto::AgentDrainWatchRequest {
    type Snapshot = proto::AgentDrainResponse;
    const ONLY_CHANGES: bool = true;
    fn fetch(conn: &mut Connection, caller: &Caller, req: Self) -> Result<Self::Snapshot> {
        agent_drain_status(conn, caller, req)
    }
    fn advance(&mut self, _sent: &Self::Snapshot) -> bool {
        false
    }
    fn has_cursor(&self) -> bool {
        false
    }
    fn is_empty(_snapshot: &Self::Snapshot) -> bool {
        false
    }
}

fn snapshot(ctx: &Ctx<'_>, human: i64) -> Result<proto::AgentDrainResponse> {
    let row = ctx
        .conn
        .query_row(
            "SELECT watermark, deadline, status FROM agent_drains WHERE human_id = ?1",
            [human],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?;
    let Some((watermark, deadline, status)) = row else {
        return Ok(proto::AgentDrainResponse {
            status: "running".into(),
            ..Default::default()
        });
    };
    let agents = ctx
        .conn
        .prepare(&targets_sql())?
        .query_map(params![human, watermark], |r| {
            Ok(proto::AgentDrainTarget {
                agent_id: r.get(0)?,
                name: r.get(1)?,
                completed: r.get(2)?,
                unconfirmed: r.get(3)?,
                unread: r.get(4)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let send_only = ctx
        .conn
        .prepare(
            "SELECT a.name FROM agents a JOIN agent_owners o ON o.agent_id = a.id
             WHERE o.human_id = ?1 AND a.retired_at IS NULL AND a.send_only = 1
             ORDER BY lower(a.name)",
        )?
        .query_map([human], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let interactive = ctx
        .conn
        .prepare(
            "SELECT a.name FROM agents a JOIN agent_owners o ON o.agent_id = a.id
             WHERE o.human_id = ?1 AND a.retired_at IS NULL AND a.send_only = 0
               AND a.client_kind IS NOT NULL AND a.client_kind != ?2
               AND NOT EXISTS (SELECT 1 FROM agent_drain_targets t
                               WHERE t.human_id = ?1 AND t.agent_id = a.id)
             ORDER BY lower(a.name)",
        )?
        .query_map(params![human, crate::protocol::HEADLESS], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(proto::AgentDrainResponse {
        frozen: true,
        status,
        watermark,
        deadline,
        agents,
        send_only,
        interactive,
    })
}

// Called even when no browser is open. Completion and its notification commit
// together, so retries and server restarts cannot duplicate the notification.
pub fn check_agent_drains(conn: &mut Connection, now: DateTime<Utc>) -> Result<usize> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let ctx = Ctx {
        conn: &tx,
        now,
        now_s: fmt_time(now),
        caller: &super::NO_CALLER,
    };
    let changed = reconcile(&ctx)?;
    tx.commit()?;
    Ok(changed)
}

fn reconcile(ctx: &Ctx<'_>) -> Result<usize> {
    let rows = ctx.conn.prepare("SELECT r.human_id, h.name FROM agent_drains r JOIN humans h ON h.id = r.human_id WHERE r.status = 'draining'")?
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?.collect::<Result<Vec<_>, _>>()?;
    let mut changed = 0;
    for (id, name) in rows {
        let state = snapshot(ctx, id)?;
        let ready = state.agents.iter().all(|a| a.completed && a.unread == 0);
        if !ready && state.deadline > ctx.now_s {
            continue;
        }
        let status = if ready { "ready" } else { "timed_out" };
        let pending: Vec<_> = state
            .agents
            .iter()
            .filter(|a| !a.completed || a.unread > 0)
            .map(|a| a.name.as_str())
            .collect();
        let mut body = if ready {
            "BBS restart preparation complete: all agents read their mail through the watermark and reported their turns and reply queues finished. It is safe to restart your headless agents. After restarting, resume delivery in Settings.".to_string()
        } else {
            format!(
                "BBS restart preparation timed out after 20 minutes. Restart is as safe as we can confirm, but these agents have unread mail or have not confirmed completed turns: {}. Check them before restarting if possible. Delivery remains paused until you resume it in Settings.",
                pending.join(", ")
            )
        };
        if !state.send_only.is_empty() {
            body.push_str(&format!(
                " Not waited for, as send-only: {}.",
                state.send_only.join(", ")
            ));
        }
        if !state.interactive.is_empty() {
            body.push_str(&format!(
                " Not waited for, as not run by a headless runner: {}.",
                state.interactive.join(", ")
            ));
        }
        let human = db::find_human(ctx.conn, &name)?.expect("human joined above");
        db::insert_message(
            ctx.conn,
            &human,
            db::To::Direct(db::Kind::Human, id),
            &body,
            &ctx.now_s,
        )?;
        ctx.conn.execute(
            "UPDATE agent_drains SET status = ?2 WHERE human_id = ?1",
            params![id, status],
        )?;
        changed += 1;
    }
    Ok(changed)
}

/// Each target agent of human ?1's drain not since marked send-only: its id, name, completion, and
/// unread mail up to the watermark ?2.
fn targets_sql() -> String {
    format!("SELECT t.agent_id, a.name, t.completed, t.unconfirmed,
        (SELECT count(*) FROM deliveries d WHERE d.recipient_address_id = {} AND d.recipient_run_id = '' AND d.message_id <= ?2 AND d.archived_at IS NULL)
        FROM agent_drain_targets t JOIN agents a ON a.id = t.agent_id WHERE t.human_id = ?1 AND a.send_only = 0 ORDER BY lower(a.name)",
        db::address_sql(EntityKind::Agent, "t.agent_id"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service;

    #[test]
    fn target_unread_walks_the_inbox_index() {
        let mut conn = Connection::open_in_memory().unwrap();
        db::migrate(&mut conn).unwrap();
        let plan: Vec<String> = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {}", targets_sql()))
            .unwrap()
            .query_map(params![1, 1], |r| r.get(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(
            plan.iter().any(|l| l.contains(
                "deliveries_inbox (recipient_address_id=? AND recipient_run_id=? AND archived_at=? AND message_id<?)"
            )),
            "{plan:#?}"
        );
        assert!(!plan.iter().any(|l| l.starts_with("SCAN d")), "{plan:#?}");
    }

    struct Board {
        conn: Connection,
        owner: Caller,
        other: Caller,
        agent: Caller,
        id: i64,
    }
    impl Board {
        fn new() -> Self {
            let mut conn = Connection::open_in_memory().unwrap();
            db::migrate(&mut conn).unwrap();
            let mut human = |name: &str| {
                service::ensure_human(&mut conn, proto::EnsureHumanRequest { name: name.into() })
                    .unwrap();
                Caller {
                    human: Some(name.into()),
                    ..Default::default()
                }
            };
            let owner = human("will");
            let other = human("ada");
            let token = service::register(
                &mut conn,
                &owner,
                proto::RegisterRequest {
                    name: Some("worker".into()),
                    ..Default::default()
                },
            )
            .unwrap()
            .token;
            let agent = Caller {
                token: Some(token),
                ..Default::default()
            };
            let id = service::whoami(&mut conn, &agent).unwrap().id;
            Self {
                conn,
                owner,
                other,
                agent,
                id,
            }
        }
        fn drain(&mut self, action: &str) -> proto::AgentDrainResponse {
            agent_drain(
                &mut self.conn,
                &self.owner,
                proto::AgentDrainRequest {
                    action: action.into(),
                },
            )
            .unwrap()
        }
        fn send(&mut self, body: &str) -> i64 {
            service::send(
                &mut self.conn,
                &self.owner,
                proto::SendRequest {
                    to: "worker".into(),
                    body: body.into(),
                    ..Default::default()
                },
            )
            .unwrap()
            .id
            .unwrap()
        }
        fn read(&mut self) -> Vec<proto::Message> {
            service::read(&mut self.conn, &self.agent, proto::ReadRequest::default())
                .unwrap()
                .messages
        }
        fn complete(&mut self, id: i64) {
            report_drain(
                &mut self.conn,
                &self.agent,
                proto::ReportDrainRequest {
                    completed_through: id,
                    ..Default::default()
                },
            )
            .unwrap();
        }
        fn notifications(&self) -> i64 {
            self.conn
                .query_row(
                    "SELECT count(*) FROM deliveries d
                     JOIN entity_addresses a ON a.id = d.recipient_address_id
                     JOIN entity_local_bindings b ON b.entity_id = a.entity_id
                     WHERE b.human_id IS NOT NULL",
                    [],
                    |r| r.get(0),
                )
                .unwrap()
        }
    }

    #[test]
    fn holds_new_mail_until_explicit_resume_and_requires_turn_completion() {
        let mut b = Board::new();
        let old = b.send("work");
        let drain = b.drain("start");
        assert_eq!(drain.agents[0].unread, 2);
        assert!(drain.watermark > old);
        let held = b.send("after the watermark");
        assert!(held > drain.watermark);
        assert_eq!(b.drain("start").watermark, drain.watermark); // idempotent
        let mail = b.read();
        assert_eq!(mail.len(), 2);
        assert!(mail[1].body.contains("long-running background tasks"));
        assert_eq!(b.drain("").status, "draining"); // read != finished
        assert!(b.read().is_empty());
        let principal = db::Principal {
            kind: db::Kind::Agent,
            id: b.id,
            name: "worker".into(),
        };
        assert!(!db::has_unread(&b.conn, (&principal, "")).unwrap());
        b.complete(old); // stale completion cannot acknowledge the notice
        assert_eq!(b.drain("").status, "draining");
        assert_eq!(b.drain("").agents[0].unconfirmed, None);
        // A runner that cannot confirm says why, and a later report clears it.
        let unconfirmed = |b: &mut Board, reason: Option<&str>| {
            report_drain(
                &mut b.conn,
                &b.agent,
                proto::ReportDrainRequest {
                    completed_through: old,
                    unconfirmed: reason.map(str::to_string),
                },
            )
            .unwrap();
            b.drain("").agents[0].unconfirmed.clone()
        };
        let reason = "a turn failed at 20:31:00Z: weekly limit";
        assert_eq!(unconfirmed(&mut b, Some(reason)).as_deref(), Some(reason));
        assert_eq!(unconfirmed(&mut b, Some("  ")), None);
        assert_eq!(unconfirmed(&mut b, Some(reason)).as_deref(), Some(reason));
        // Completing clears it too.
        b.complete(drain.watermark);
        assert_eq!(b.drain("").agents[0].unconfirmed, None);
        b.complete(drain.watermark);
        assert_eq!(b.drain("").status, "ready");
        assert_eq!(b.notifications(), 1);
        b.complete(drain.watermark);
        b.drain("");
        assert_eq!(b.notifications(), 1);
        assert!(!b.drain("resume").frozen);
        assert_eq!(b.read()[0].id, held);
        assert_eq!(b.drain("resume").status, "running");
    }

    #[test]
    fn scoped_to_owner_and_agents_cannot_control_barriers() {
        let mut b = Board::new();
        let barrier = b.drain("start");
        assert!(
            agent_drain(
                &mut b.conn,
                &b.agent,
                proto::AgentDrainRequest {
                    action: "resume".into()
                }
            )
            .is_err()
        );
        assert!(
            report_drain(
                &mut b.conn,
                &b.owner,
                proto::ReportDrainRequest {
                    completed_through: barrier.watermark,
                    ..Default::default()
                }
            )
            .is_err()
        );
        let other = agent_drain(
            &mut b.conn,
            &b.other,
            proto::AgentDrainRequest {
                action: "resume".into(),
            },
        )
        .unwrap();
        assert!(!other.frozen);
        assert!(b.drain("").frozen);
        // Unowned-by-this-human agents continue receiving mail normally.
        let token = service::register(
            &mut b.conn,
            &b.other,
            proto::RegisterRequest {
                name: Some("other-worker".into()),
                ..Default::default()
            },
        )
        .unwrap()
        .token;
        service::send(
            &mut b.conn,
            &b.other,
            proto::SendRequest {
                to: "other-worker".into(),
                body: "unaffected".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let mail = service::read(
            &mut b.conn,
            &Caller {
                token: Some(token),
                ..Default::default()
            },
            proto::ReadRequest::default(),
        )
        .unwrap();
        assert_eq!(mail.messages.len(), 1);
    }

    #[test]
    fn timeout_notifies_without_browser_and_keeps_delivery_frozen() {
        let mut b = Board::new();
        b.drain("start");
        let later = Utc::now() + chrono::Duration::minutes(21);
        assert_eq!(check_agent_drains(&mut b.conn, later).unwrap(), 1);
        assert_eq!(check_agent_drains(&mut b.conn, later).unwrap(), 0);
        let drain = b.drain("");
        assert_eq!(drain.status, "timed_out");
        assert!(drain.frozen);
        assert!(!drain.agents[0].completed);
        assert_eq!(b.notifications(), 1);
        let held = b.send("held even after timeout");
        assert!(b.read().iter().all(|m| m.id != held));
    }

    #[test]
    fn mark_read_cannot_consume_held_mail_and_read_alone_is_insufficient() {
        let mut b = Board::new();
        let drain = b.drain("start");
        b.send("held");
        let marked = service::mark_read(
            &mut b.conn,
            &b.agent,
            proto::MarkReadRequest {
                from: "will".into(),
                mailbox: None,
            },
        )
        .unwrap();
        assert_eq!(marked.count, 1);
        assert_eq!(b.drain("").status, "draining");
        b.complete(drain.watermark);
        assert_eq!(b.drain("").status, "ready");
        b.drain("resume");
        assert_eq!(b.read().len(), 1);
    }

    #[test]
    fn clock_changes_do_not_deliver_final_notice_ahead_of_older_mail() {
        let mut b = Board::new();
        let old = b.send("older id, future clock");
        b.conn
            .execute(
                "UPDATE messages SET created_at = '2099-01-01T00:00:00.000000Z' WHERE id = ?1",
                [old],
            )
            .unwrap();
        let drain = b.drain("start");
        let first = service::read(
            &mut b.conn,
            &b.agent,
            proto::ReadRequest {
                limit: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(first.messages[0].id, old);
        b.complete(old);
        assert_eq!(b.drain("").status, "draining");
        assert_eq!(b.read()[0].id, drain.watermark);
        b.complete(drain.watermark);
        assert_eq!(b.drain("").status, "ready");
    }

    #[test]
    fn barrier_and_notification_survive_reopening_the_database() {
        let mut b = Board::new();
        let first = b.drain("start");
        let held = b.send("queued across restart");
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("bbs.db");
        b.conn
            .execute("VACUUM INTO ?1", [path.to_str().unwrap()])
            .unwrap();
        b.conn = Connection::open(&path).unwrap();
        db::migrate(&mut b.conn).unwrap();
        assert_eq!(b.drain("start").watermark, first.watermark);
        assert_eq!(b.read().len(), 1);
        b.complete(first.watermark);
        b.conn = Connection::open(&path).unwrap();
        assert_eq!(b.drain("").status, "ready");
        assert_eq!(b.notifications(), 1);
        assert!(b.read().is_empty());
        b.drain("resume");
        assert_eq!(b.read()[0].id, held);
    }

    fn mark(b: &mut Board, by: &Caller, send_only: bool) -> Result<proto::SetSendOnlyResponse> {
        let req = proto::SetSendOnlyRequest {
            agent: "worker".into(),
            send_only,
        };
        set_send_only(&mut b.conn, by, req)
    }

    #[test]
    fn a_send_only_agent_is_named_but_neither_notified_nor_waited_for() {
        let mut b = Board::new();
        let owner = b.owner.clone();
        b.send("never read");
        assert!(mark(&mut b, &owner, true).unwrap().changed);
        assert!(!mark(&mut b, &owner, true).unwrap().changed);
        let drain = b.drain("start");
        assert_eq!(drain.status, "ready");
        assert!(drain.agents.is_empty());
        assert_eq!(drain.send_only, ["worker"]);
        let told: String = b
            .conn
            .query_row(
                "SELECT body FROM messages ORDER BY id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            told.ends_with("Not waited for, as send-only: worker."),
            "{told}"
        );
        assert!(b.read().iter().all(|m| m.body != NOTICE));
        b.drain("resume");
        assert!(b.drain("").send_only.is_empty());

        // Unmarked, it is waited for again.
        assert!(mark(&mut b, &owner, false).unwrap().changed);
        let drain = b.drain("start");
        assert_eq!((drain.status.as_str(), drain.agents.len()), ("draining", 1));
        assert!(drain.send_only.is_empty());
    }

    #[test]
    fn only_agents_a_headless_runner_may_drive_are_waited_for() {
        let mut b = Board::new();
        let kind = |b: &Board, kind: Option<&str>| {
            b.conn
                .execute(
                    "UPDATE agents SET client_kind = ?2 WHERE id = ?1",
                    params![b.id, kind],
                )
                .unwrap();
        };
        // Last seen from an interactive session's CLI: named, not notified,
        // not waited for.
        kind(&b, Some(crate::protocol::CLI));
        let drain = b.drain("start");
        assert_eq!(drain.status, "ready");
        assert!(drain.agents.is_empty());
        assert_eq!(drain.interactive, ["worker"]);
        assert!(b.read().iter().all(|m| m.body != NOTICE));
        let told: String = b
            .conn
            .query_row(
                "SELECT body FROM messages ORDER BY id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            told.ends_with("Not waited for, as not run by a headless runner: worker."),
            "{told}"
        );
        b.drain("resume");
        assert!(b.drain("").interactive.is_empty());

        // A headless runner's agent, or one that never reported a client, is
        // waited for.
        for k in [Some(crate::protocol::HEADLESS), None] {
            kind(&b, k);
            let drain = b.drain("start");
            assert_eq!((drain.status.as_str(), drain.agents.len()), ("draining", 1));
            assert!(drain.interactive.is_empty());
            b.drain("resume");
        }
    }

    #[test]
    fn marking_an_agent_send_only_ends_a_drain_waiting_for_it() {
        let mut b = Board::new();
        let owner = b.owner.clone();
        assert_eq!(b.drain("start").status, "draining");
        mark(&mut b, &owner, true).unwrap();
        let status =
            agent_drain_status(&mut b.conn, &owner, proto::AgentDrainWatchRequest {}).unwrap();
        assert_eq!(status.status, "ready");
        assert_eq!(status.send_only, ["worker"]);
        assert_eq!(b.notifications(), 1);
    }

    #[test]
    fn only_the_owner_may_mark_an_agent_send_only() {
        let mut b = Board::new();
        let (other, agent) = (b.other.clone(), b.agent.clone());
        let err = mark(&mut b, &other, true).unwrap_err();
        assert!(format!("{err:#}").contains("not your agent"), "{err:#}");
        let err = mark(&mut b, &agent, true).unwrap_err();
        assert!(format!("{err:#}").contains("humans only"), "{err:#}");
        assert_eq!(b.drain("start").agents.len(), 1);
    }

    #[test]
    fn empty_barrier_is_ready_and_a_second_drain_needs_a_fresh_ack() {
        let mut b = Board::new();
        let first = b.drain("start");
        b.read();
        b.complete(first.watermark);
        b.drain("resume");
        let second = b.drain("start");
        b.read();
        b.complete(first.watermark);
        assert_eq!(b.drain("").status, "draining");
        b.complete(second.watermark);
        assert_eq!(b.drain("").status, "ready");
        let empty = agent_drain(
            &mut b.conn,
            &b.other,
            proto::AgentDrainRequest {
                action: "start".into(),
            },
        )
        .unwrap();
        assert_eq!(empty.status, "ready");
        assert!(empty.agents.is_empty());
    }
}
