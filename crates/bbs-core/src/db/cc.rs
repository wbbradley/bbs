//! A message's cc (D138) in `message_cc`, in order: what history, read and
//! find show. A member copy's rows hold its `original_cc`.

use std::collections::HashMap;

use anyhow::Result;
use rusqlite::{Connection, params};

use super::{MessageView, remote_display_sql};

/// Record `address` (an `entity_addresses` row) and `run` as message
/// `message_id`'s cc at `position`.
pub fn insert(
    conn: &Connection,
    message_id: i64,
    position: usize,
    address: i64,
    run: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO message_cc (message_id, position, address_id, run_id)
         VALUES (?1, ?2, ?3, ?4)",
        params![message_id, position as i64, address, run],
    )?;
    Ok(())
}

/// How an address is shown, with its entity `e`, address `a` and run `run`:
/// a native human or agent by name, a group as `@NAME`, anything else as
/// its exact `id:` reference.
fn display_sql(e: &str, a: &str, run: &str) -> String {
    format!(
        "coalesce(
           (SELECT coalesce(ag.name, hu.name, '@' || gr.name)
            FROM entity_local_bindings b
            LEFT JOIN agents ag ON ag.id = b.agent_id
            LEFT JOIN humans hu ON hu.id = b.human_id
            LEFT JOIN bbs_groups gr ON gr.id = b.group_id
            WHERE b.entity_id = {e}.id AND {run} = ''),
           {})",
        remote_display_sql(e, a, run)
    )
}

/// The cc of messages `ids`, shown, in order, by message.
pub fn shown(conn: &Connection, ids: &[i64]) -> Result<HashMap<i64, Vec<String>>> {
    let mut out: HashMap<i64, Vec<String>> = HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    let sql = format!(
        "SELECT c.message_id, {} FROM message_cc c
         JOIN entity_addresses a ON a.id = c.address_id
         JOIN entities e ON e.id = a.entity_id
         WHERE c.message_id IN ({})
         ORDER BY c.message_id, c.position",
        display_sql("e", "a", "c.run_id"),
        vec!["?"; ids.len()].join(", ")
    );
    let mut stmt = conn.prepare(&sql)?;
    for row in stmt.query_map(rusqlite::params_from_iter(ids), |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })? {
        let (id, name) = row?;
        out.entry(id).or_default().push(name);
    }
    Ok(out)
}

/// The recipient of message `id`, shown as [`shown`] shows a cc.
pub fn recipient_shown(conn: &Connection, id: i64) -> Result<String> {
    Ok(conn.query_row(
        &format!(
            "SELECT {} FROM messages m
             JOIN entity_addresses a ON a.id = m.recipient_address_id
             JOIN entities e ON e.id = a.entity_id
             WHERE m.id = ?1",
            display_sql("e", "a", "m.recipient_run_id")
        ),
        [id],
        |r| r.get(0),
    )?)
}

/// Fill each view's cc and, for a message with cc, its recipient, so a cc
/// reader sees who it was sent to rather than itself.
pub fn fill(conn: &Connection, views: &mut [MessageView]) -> Result<()> {
    let ids: Vec<i64> = views.iter().map(|v| v.id).collect();
    let mut cc = shown(conn, &ids)?;
    for v in views {
        if let Some(list) = cc.remove(&v.id) {
            v.cc = list;
            if v.to_group.is_none() && v.original_from.is_none() && !v.group_notice {
                v.recipient = Some(recipient_shown(conn, v.id)?);
            }
        }
    }
    Ok(())
}

/// One cc of a message as find names it: entity namespace and ID, display
/// label and run.
pub struct Named {
    pub namespace: String,
    pub entity_id: String,
    pub label: String,
    pub run: String,
}

/// The cc of message `id`, in order, for find.
pub fn named(conn: &Connection, id: i64) -> Result<Vec<Named>> {
    Ok(conn
        .prepare_cached(
            "SELECT e.namespace, e.entity_id, e.display_name, c.run_id FROM message_cc c
             JOIN entity_addresses a ON a.id = c.address_id
             JOIN entities e ON e.id = a.entity_id
             WHERE c.message_id = ?1 ORDER BY c.position",
        )?
        .query_map([id], |r| {
            Ok(Named {
                namespace: r.get(0)?,
                entity_id: r.get(1)?,
                label: r.get(2)?,
                run: r.get(3)?,
            })
        })?
        .collect::<Result<_, _>>()?)
}
