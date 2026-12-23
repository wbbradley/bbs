//! Threads between an agent and its owner: the owner's messages, and which
//! version of the agent's blocker chain each was written after.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};

use super::{Kind, Principal};

pub struct Row {
    pub id: i64,
    pub agent: Principal,
    pub agent_owner: Option<String>,
    pub root_blocker_id: Option<i64>,
    pub created_at: String,
    pub dismissed_id: i64,
}

const SELECT: &str = "SELECT t.id, a.id, a.name, h.name, t.root_blocker_id, t.created_at,
    t.dismissed_id
    FROM threads t JOIN agents a ON a.id = t.agent_id
    LEFT JOIN agent_owners o ON o.agent_id = a.id LEFT JOIN humans h ON h.id = o.human_id";

fn read(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    Ok(Row {
        id: r.get(0)?,
        agent: Principal {
            kind: Kind::Agent,
            id: r.get(1)?,
            name: r.get(2)?,
        },
        agent_owner: r.get(3)?,
        root_blocker_id: r.get(4)?,
        created_at: r.get(5)?,
        dismissed_id: r.get(6)?,
    })
}

pub fn get(conn: &Connection, id: i64) -> Result<Option<Row>> {
    Ok(conn
        .prepare_cached(&format!("{SELECT} WHERE t.id = ?1"))?
        .query_row([id], read)
        .optional()?)
}

/// The thread a blocker chain replies in, by the chain's root.
pub fn of_chain(conn: &Connection, root: i64) -> Result<Option<Row>> {
    Ok(conn
        .prepare_cached(&format!("{SELECT} WHERE t.root_blocker_id = ?1"))?
        .query_row([root], read)
        .optional()?)
}

pub fn insert(conn: &Connection, agent: i64, root: Option<i64>, now: &str) -> Result<i64> {
    conn.execute(
        "INSERT INTO threads (agent_id, root_blocker_id, created_at) VALUES (?1, ?2, ?3)",
        params![agent, root, now],
    )?;
    Ok(conn.last_insert_rowid())
}

/// The agent's first reply started chain `root`.
pub fn set_root(conn: &Connection, thread: i64, root: i64) -> Result<()> {
    conn.execute(
        "UPDATE threads SET root_blocker_id = ?2 WHERE id = ?1",
        [thread, root],
    )?;
    Ok(())
}

/// Record `message` as written after version `after`, none before the first.
pub fn add(conn: &Connection, thread: i64, message: i64, after: Option<i64>) -> Result<()> {
    conn.execute(
        "INSERT INTO thread_messages (thread_id, message_id, after_blocker_id)
         VALUES (?1, ?2, ?3)",
        params![thread, message, after],
    )?;
    Ok(())
}

/// Stop waiting for a reply to anything written so far,
/// or through the row `through`.
pub fn dismiss(conn: &Connection, thread: i64, through: Option<i64>) -> Result<()> {
    conn.execute(
        "UPDATE threads SET dismissed_id = max(dismissed_id, coalesce(?2,
             (SELECT max(id) FROM thread_messages WHERE thread_id = ?1), 0))
         WHERE id = ?1",
        params![thread, through],
    )?;
    Ok(())
}

/// The row of a message in the thread, which orders it there.
pub fn row_of(conn: &Connection, thread: i64, message: i64) -> Result<Option<i64>> {
    Ok(conn
        .prepare_cached("SELECT id FROM thread_messages WHERE thread_id = ?1 AND message_id = ?2")?
        .query_row([thread, message], |r| r.get(0))
        .optional()?)
}

pub struct Written {
    /// Orders a thread's messages.
    pub id: i64,
    pub message_id: i64,
    pub sender: Principal,
    pub body: String,
    pub created_at: String,
    /// The mail of a version's answer, which its outcome holds.
    pub answer: bool,
}

/// What was written after version `after`, oldest first.
pub fn written_after(conn: &Connection, after: i64) -> Result<Vec<Written>> {
    written(conn, "tm.after_blocker_id = ?1", after)
}

/// What was written before the agent's first reply, oldest first.
pub fn opening(conn: &Connection, thread: i64) -> Result<Vec<Written>> {
    written(
        conn,
        "tm.thread_id = ?1 AND tm.after_blocker_id IS NULL",
        thread,
    )
}

fn written(conn: &Connection, predicate: &str, id: i64) -> Result<Vec<Written>> {
    let mut query = conn.prepare_cached(&format!(
        "SELECT tm.id, m.id, h.id, h.name, m.body, m.created_at,
             EXISTS (SELECT 1 FROM blocker_events e WHERE e.message_id = m.id)
         FROM thread_messages tm JOIN messages m ON m.id = tm.message_id
         JOIN entity_addresses na ON na.id = m.sender_address_id
         JOIN entity_local_bindings nb ON nb.entity_id = na.entity_id
         JOIN humans h ON h.id = nb.human_id
         WHERE {predicate} ORDER BY tm.id"
    ))?;
    Ok(query
        .query_map([id], |r| {
            Ok(Written {
                id: r.get(0)?,
                message_id: r.get(1)?,
                sender: Principal {
                    kind: Kind::Human,
                    id: r.get(2)?,
                    name: r.get(3)?,
                },
                body: r.get(4)?,
                created_at: r.get(5)?,
                answer: r.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

/// Live agents' threads awaiting a reply, oldest first: the human's agents',
/// or one agent's.
pub fn waiting(conn: &Connection, me: &Principal, after: i64, limit: usize) -> Result<Vec<Row>> {
    let scope = match me.kind {
        Kind::Human => "o.human_id = ?1",
        Kind::Agent => "t.agent_id = ?1",
    };
    // A thread waits while a message not dismissed follows the current
    // version, or precedes the first.
    let mut query = conn.prepare_cached(&format!(
        "{SELECT} WHERE {scope} AND a.retired_at IS NULL AND t.id > ?2
         AND EXISTS (SELECT 1 FROM thread_messages tm
             WHERE tm.thread_id = t.id AND tm.id > t.dismissed_id
             AND CASE WHEN tm.after_blocker_id IS NULL THEN t.root_blocker_id IS NULL
                 ELSE NOT EXISTS (SELECT 1 FROM blockers s WHERE s.replaces = tm.after_blocker_id)
                 END)
         ORDER BY t.id LIMIT ?3"
    ))?;
    Ok(query
        .query_map(params![me.id, after, limit as i64], read)?
        .collect::<rusqlite::Result<_>>()?)
}

/// Grows whenever something is written in a thread or dismissed.
pub fn revision(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT (SELECT coalesce(max(id), 0) FROM thread_messages)
              + (SELECT coalesce(sum(dismissed_id), 0) FROM threads)",
        [],
        |r| r.get(0),
    )?)
}
