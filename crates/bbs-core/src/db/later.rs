//! A human's "Later" queue: messages saved for an agent, or for none yet, until
//! the human sends or discards them.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};

pub struct Row {
    pub id: i64,
    /// None while it is for no agent yet; `agent` is then empty.
    pub agent_id: Option<i64>,
    pub agent: String,
    pub retired: bool,
    pub body: String,
    pub created_at: String,
}

const SELECT: &str = "SELECT l.id, l.agent_id, COALESCE(a.name, ''), a.retired_at IS NOT NULL,
    l.body, l.created_at FROM later_messages l LEFT JOIN agents a ON a.id = l.agent_id";

fn read(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    Ok(Row {
        id: r.get(0)?,
        agent_id: r.get(1)?,
        agent: r.get(2)?,
        retired: r.get(3)?,
        body: r.get(4)?,
        created_at: r.get(5)?,
    })
}

/// The human's change count, 0 before any change.
pub fn revision(conn: &Connection, human: i64) -> Result<i64> {
    Ok(conn
        .query_row(
            "SELECT revision FROM later_revisions WHERE human_id = ?1",
            [human],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(0))
}

fn bump(conn: &Connection, human: i64) -> Result<i64> {
    Ok(conn.query_row(
        "INSERT INTO later_revisions (human_id, revision) VALUES (?1, 1)
         ON CONFLICT (human_id) DO UPDATE SET revision = revision + 1
         RETURNING revision",
        [human],
        |r| r.get(0),
    )?)
}

/// Every message the human has saved, oldest first.
pub fn list(conn: &Connection, human: i64) -> Result<Vec<Row>> {
    let mut query = conn.prepare(&format!("{SELECT} WHERE l.human_id = ?1 ORDER BY l.id"))?;
    Ok(query
        .query_map([human], read)?
        .collect::<rusqlite::Result<_>>()?)
}

pub fn get(conn: &Connection, human: i64, id: i64) -> Result<Option<Row>> {
    Ok(conn
        .query_row(
            &format!("{SELECT} WHERE l.human_id = ?1 AND l.id = ?2"),
            params![human, id],
            read,
        )
        .optional()?)
}

/// How many messages the human has saved for `agent`, or for none.
pub fn count(conn: &Connection, human: i64, agent: Option<i64>) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM later_messages WHERE human_id = ?1 AND agent_id IS ?2",
        params![human, agent],
        |r| r.get(0),
    )?)
}

/// Save a message, returning its id and the human's new revision.
pub fn add(
    conn: &Connection,
    human: i64,
    agent: Option<i64>,
    body: &str,
    now: &str,
) -> Result<(i64, i64)> {
    conn.execute(
        "INSERT INTO later_messages (human_id, agent_id, body, created_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![human, agent, body, now],
    )?;
    let id = conn.last_insert_rowid();
    Ok((id, bump(conn, human)?))
}

/// Replace the text of one of the human's messages, returning the new revision.
pub fn update(conn: &Connection, human: i64, id: i64, body: &str) -> Result<i64> {
    conn.execute(
        "UPDATE later_messages SET body = ?3 WHERE human_id = ?1 AND id = ?2",
        params![human, id, body],
    )?;
    bump(conn, human)
}

/// Save one of the human's messages for `agent`, or for none, instead, returning the new
/// revision.
pub fn set_agent(conn: &Connection, human: i64, id: i64, agent: Option<i64>) -> Result<i64> {
    conn.execute(
        "UPDATE later_messages SET agent_id = ?3 WHERE human_id = ?1 AND id = ?2",
        params![human, id, agent],
    )?;
    bump(conn, human)
}

/// Remove one of the human's messages, returning the new revision, or None
/// when there is no such message.
pub fn remove(conn: &Connection, human: i64, id: i64) -> Result<Option<i64>> {
    let n = conn.execute(
        "DELETE FROM later_messages WHERE human_id = ?1 AND id = ?2",
        params![human, id],
    )?;
    Ok(if n == 0 {
        None
    } else {
        Some(bump(conn, human)?)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    #[test]
    fn schema_41_keeps_saved_messages_and_allows_no_agent() {
        let mut conn = Connection::open_in_memory().unwrap();
        db::migrate(&mut conn).unwrap();
        let will = db::insert_human(&conn, "will", "2026-12-22T00:00:00Z").unwrap();
        // The table as schema 36 made it, with a message saved in it.
        conn.pragma_update(None, "foreign_keys", false).unwrap();
        conn.execute_batch("DROP TABLE later_messages; DROP TABLE later_revisions")
            .unwrap();
        conn.execute_batch(include_str!("../../migrations/0036_later_messages.sql"))
            .unwrap();
        conn.execute(
            "INSERT INTO agents (id, name, token, pwd, hostname, active_at, created_at)
             VALUES (7, 'Mateo', 't', '/', 'h', 'T', 'T')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO later_messages VALUES (5, ?1, 7, 'kept', 'T')",
            [will],
        )
        .unwrap();
        assert!(add(&conn, will, None, "none", "T").is_err());
        conn.execute_batch(include_str!("../../migrations/0041_later_unassigned.sql"))
            .unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        let (id, _) = add(&conn, will, None, "none", "T").unwrap();
        let rows: Vec<_> = list(&conn, will)
            .unwrap()
            .into_iter()
            .map(|r| (r.id, r.agent_id, r.agent, r.body))
            .collect();
        assert_eq!(
            rows,
            [
                (5, Some(7), "Mateo".into(), "kept".into()),
                (id, None, String::new(), "none".to_string()),
            ]
        );
    }
}
