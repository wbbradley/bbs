//! A message's cc (D138) in `message_cc`, in order: what history, read and
//! find show. A member copy's rows hold its `original_cc`.

use std::collections::HashMap;

use anyhow::Result;
use prost::Message as _;
use rusqlite::{Connection, OptionalExtension, params};

use super::{MessageView, remote_display_sql};
use crate::hub_proto::msgproto_v1 as mp;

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
pub(super) fn display_sql(e: &str, a: &str, run: &str) -> String {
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
/// reader sees who it was sent to rather than itself; and, from the exact
/// common bytes where they are kept, its thread and pair digest; and the
/// blocker it answers or cancels, or the thread it is in.
pub fn fill(conn: &Connection, views: &mut [MessageView]) -> Result<()> {
    let ids: Vec<i64> = views.iter().map(|v| v.id).collect();
    let mut cc = shown(conn, &ids)?;
    let mut encoded = conn.prepare_cached(
        "SELECT encoded_message FROM messages WHERE id = ?1 AND encoded_message IS NOT NULL",
    )?;
    let mut blocker =
        conn.prepare_cached("SELECT blocker_id FROM blocker_events WHERE message_id = ?1")?;
    let mut thread =
        conn.prepare_cached("SELECT thread_id FROM thread_messages WHERE message_id = ?1")?;
    for v in views {
        v.blocker_id = blocker.query_row([v.id], |r| r.get(0)).optional()?;
        v.thread_id = thread.query_row([v.id], |r| r.get(0)).optional()?;
        if let Some(list) = cc.remove(&v.id) {
            v.cc = list;
            if v.to_group.is_none() && v.original_from.is_none() && !v.group_notice {
                v.recipient = Some(recipient_shown(conn, v.id)?);
            }
        }
        let bytes: Option<Vec<u8>> = encoded.query_row([v.id], |r| r.get(0)).optional()?;
        let Some(m) = bytes.and_then(|b| mp::Message::decode(b.as_slice()).ok()) else {
            continue;
        };
        v.thread = m.thread.as_ref().and_then(|t| {
            let (g, root) = (t.group.as_ref()?, t.root.as_ref()?);
            Some((
                format!("id:{}@{}", g.entity_id, g.namespace),
                format!("{}:{}", root.namespace, root.message_id),
            ))
        });
        v.pair = crate::cc::pair_digest(&m);
    }
    Ok(())
}

/// Message `id` in its exact common form: decoded from the bytes kept for
/// it, or else built from its row and `message_cc`, as a native message
/// has no bytes until it leaves. None when there is no such message.
pub fn common(conn: &Connection, id: i64) -> Result<Option<mp::Message>> {
    let row = conn
        .query_row(
            "SELECT m.encoded_message, m.origin_namespace, m.origin_message_id,
                    se.namespace, se.entity_id, sa.address_id, m.sender_run_id,
                    re.namespace, re.entity_id, ra.address_id, m.recipient_run_id,
                    m.body, m.content_type, m.in_reply_to_namespace, m.in_reply_to_message_id
             FROM messages m
             JOIN entity_addresses sa ON sa.id = m.sender_address_id
             JOIN entities se ON se.id = sa.entity_id
             JOIN entity_addresses ra ON ra.id = m.recipient_address_id
             JOIN entities re ON re.id = ra.entity_id
             WHERE m.id = ?1",
            [id],
            |r| {
                let address = |at: usize| -> rusqlite::Result<mp::AddressRef> {
                    let run: String = r.get(at + 3)?;
                    Ok(mp::AddressRef {
                        entity: Some(mp::EntityRef {
                            namespace: r.get(at)?,
                            entity_id: r.get(at + 1)?,
                        }),
                        address_id: r.get(at + 2)?,
                        run_id: (!run.is_empty()).then_some(run),
                    })
                };
                let reply: (Option<String>, Option<String>) = (r.get(13)?, r.get(14)?);
                Ok((
                    r.get::<_, Option<Vec<u8>>>(0)?,
                    mp::Message {
                        id: Some(mp::MessageRef {
                            namespace: r.get(1)?,
                            message_id: r.get(2)?,
                        }),
                        sender: Some(address(3)?),
                        recipient: Some(address(7)?),
                        body: r.get::<_, String>(11)?.into_bytes(),
                        content_type: r.get(12)?,
                        in_reply_to: match reply {
                            (Some(namespace), Some(message_id)) => Some(mp::MessageRef {
                                namespace,
                                message_id,
                            }),
                            _ => None,
                        },
                        ..Default::default()
                    },
                ))
            },
        )
        .optional()?;
    let Some((bytes, mut built)) = row else {
        return Ok(None);
    };
    if let Some(m) = bytes.and_then(|b| mp::Message::decode(b.as_slice()).ok()) {
        return Ok(Some(m));
    }
    built.cc = conn
        .prepare_cached(
            "SELECT e.namespace, e.entity_id, a.address_id, c.run_id FROM message_cc c
             JOIN entity_addresses a ON a.id = c.address_id
             JOIN entities e ON e.id = a.entity_id
             WHERE c.message_id = ?1 ORDER BY c.position",
        )?
        .query_map([id], |r| {
            let run: String = r.get(3)?;
            Ok(mp::AddressRef {
                entity: Some(mp::EntityRef {
                    namespace: r.get(0)?,
                    entity_id: r.get(1)?,
                }),
                address_id: r.get(2)?,
                run_id: (!run.is_empty()).then_some(run),
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(Some(built))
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
