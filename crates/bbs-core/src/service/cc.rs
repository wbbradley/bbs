//! Sending with cc (D138): one message, many receivers. The sender's
//! installation delivers each cc itself: a local one directly, in the
//! send's transaction, and remote ones through the integration, one handoff
//! per destination namespace. A local refusal (unknown, retired, a group)
//! rejects the whole send.

use std::collections::HashMap;

use anyhow::{Context as _, Result, bail};
use prost::Message as _;

use super::integration::{self, InvalidRequest};
use super::{Ctx, check_focus, fmt_time};
use crate::cc::{self as rules, MAX};
use crate::db::{self, integration as store};
use crate::entity;
use crate::hub_proto::msgproto_v1 as mp;

/// Whether each connected integration's adapter listed cc.v1 in its hello,
/// by integration ID. An integration not listed is not connected, so
/// whether it supports cc is unknown: its cc work waits as pending and is
/// checked when it connects.
pub type AdapterCc = HashMap<String, bool>;

/// One cc of a send, resolved.
#[derive(Debug, Clone)]
pub(super) struct Resolved {
    /// A native human or agent; None for another installation's address.
    pub local: Option<db::Principal>,
    pub address: mp::AddressRef,
}

/// A send's cc: the resolved addresses and what the adapters support.
#[derive(Clone, Copy, Default)]
pub(super) struct Cc<'a> {
    pub list: &'a [Resolved],
    pub adapters: Option<&'a AdapterCc>,
}

impl Cc<'_> {
    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    pub fn addresses(&self) -> Vec<mp::AddressRef> {
        self.list.iter().map(|r| r.address.clone()).collect()
    }

    /// Whether `integration`'s adapter supports cc: None when it is not
    /// connected.
    fn supports(&self, integration: &str) -> Option<bool> {
        self.adapters.and_then(|a| a.get(integration)).copied()
    }
}

fn cc_group(what: &str) -> anyhow::Error {
    InvalidRequest(format!(
        "cc_group: {what} is a group; send to a group, never cc it"
    ))
    .into()
}

pub(super) fn address_ref(a: &entity::AddressRef, run: Option<&str>) -> mp::AddressRef {
    mp::AddressRef {
        entity: Some(mp::EntityRef {
            namespace: a.entity.namespace.clone(),
            entity_id: a.entity.entity_id.clone(),
        }),
        address_id: a.address_id.clone(),
        run_id: run.map(str::to_string),
    }
}

/// A native principal's native address.
pub(super) fn native_ref(ctx: &Ctx, p: &db::Principal) -> Result<mp::AddressRef> {
    let a = db::native_address(ctx.conn, p.kind.into(), p.id)?
        .with_context(|| format!("{} has no native address", p.name))?;
    Ok(address_ref(&a, None))
}

/// Resolve each of a send's cc, refusing one as the same recipient would
/// be refused: a native human or agent by name or `id:`, or another
/// installation's `id:` address. A group is `cc_group`.
pub(super) fn resolve(ctx: &Ctx, list: &[String]) -> Result<Vec<Resolved>> {
    if list.len() > MAX {
        return Err(
            InvalidRequest(format!("cc names {} addresses; at most {MAX}", list.len())).into(),
        );
    }
    let local = db::namespace(ctx.conn)?;
    let mut out = Vec::with_capacity(list.len());
    for name in list {
        let name = name.trim();
        if let Some(group) = name.strip_prefix('@') {
            return Err(cc_group(&format!("@{group}")));
        }
        if let Some(reference) = name.strip_prefix("id:") {
            let parsed = entity::parse_remote(reference)?;
            if parsed.address.entity.namespace != local {
                if store::foreign_retired(
                    ctx.conn,
                    &parsed.address.entity.namespace,
                    &parsed.address.entity.entity_id,
                )? {
                    bail!("id:{reference} is retired, as the integration last observed it");
                }
                out.push(Resolved {
                    local: None,
                    address: address_ref(&parsed.address, parsed.run.as_deref()),
                });
                continue;
            }
            if parsed.run.is_some() {
                bail!("id:{reference} names a run, but this installation's addresses have none");
            }
            let target = &parsed.address;
            let Some(found) =
                db::local_entity(ctx.conn, &target.entity.entity_id, &target.address_id)?
            else {
                bail!("no such entity or address: id:{reference}");
            };
            let Some(principal) = found.principal else {
                return Err(cc_group(&format!("id:{reference}")));
            };
            if !found.active {
                bail!("id:{reference} is offline (retired)");
            }
            out.push(Resolved {
                address: native_ref(ctx, &principal)?,
                local: Some(principal),
            });
            continue;
        }
        if name.contains('#') {
            return Err(InvalidRequest(format!(
                "cc {name:?} names a mailbox; cc names a human or agent, or an id: address"
            ))
            .into());
        }
        let principal = match db::find_human(ctx.conn, name)? {
            Some(h) => h,
            None => match db::live_agent_by_name(ctx.conn, name)? {
                Some(a) => a,
                None if db::retired_agent_exists(ctx.conn, name)? => {
                    bail!("{name} is offline (retired)")
                }
                None if db::group_id(ctx.conn, name)?.is_some() => {
                    return Err(cc_group(&format!("@{name}")));
                }
                None => bail!("no such agent or human: {name}"),
            },
        };
        out.push(Resolved {
            address: native_ref(ctx, &principal)?,
            local: Some(principal),
        });
    }
    Ok(out)
}

/// Check a send's cc against its sender and recipient: distinct, neither
/// of them (Hub's structure rules).
pub(super) fn check(cc: &Cc, sender: &mp::AddressRef, recipient: &mp::AddressRef) -> Result<()> {
    rules::check_list("cc", &cc.addresses(), &[Some(sender), Some(recipient)])
        .map_err(|e| InvalidRequest(e).into())
}

/// Refuse a send to a remote recipient through `integration` with cc when
/// its connected adapter lacks cc.v1: nothing is stored or sent.
pub(super) fn check_remote_recipient(cc: &Cc, integration: &str) -> Result<()> {
    if !cc.is_empty() && cc.supports(integration) == Some(false) {
        bail!(
            "cc_unsupported: integration {integration}'s adapter does not support cc \
             (cc.v1); send without cc, or update the adapter"
        );
    }
    Ok(())
}

/// The exact common bytes of a message to a local recipient that cc's
/// another installation: what the adapter signs. Stored on the message
/// row with its delivery deadline.
pub(super) fn encode_local(
    ctx: &Ctx,
    msg: i64,
    sender: mp::AddressRef,
    recipient: mp::AddressRef,
    body: &str,
    in_reply_to: Option<(&str, &str)>,
    cc: &Cc,
) -> Result<mp::Message> {
    let (namespace, message_id): (String, String) = ctx.conn.query_row(
        "SELECT origin_namespace, origin_message_id FROM messages WHERE id = ?1",
        [msg],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let expires = ctx.now + integration::DELIVERY_LIFETIME;
    let message = mp::Message {
        id: Some(mp::MessageRef {
            namespace,
            message_id,
        }),
        sender: Some(sender),
        recipient: Some(recipient),
        authored_at_unix_micros: ctx.now.timestamp_micros(),
        expires_at_unix_micros: Some(expires.timestamp_micros()),
        content_type: integration::CONTENT_TYPE.to_string(),
        body: body.as_bytes().to_vec(),
        in_reply_to: in_reply_to.map(|(namespace, message_id)| mp::MessageRef {
            namespace: namespace.to_string(),
            message_id: message_id.to_string(),
        }),
        kind: mp::MessageKind::Application as i32,
        delivery_error: None,
        group_copy: None,
        thread: None,
        cc: cc.addresses(),
    };
    ctx.conn.execute(
        "UPDATE messages SET encoded_message = ?2, expires_at = ?3, content_type = ?4
         WHERE id = ?1",
        rusqlite::params![
            msg,
            message.encode_to_vec(),
            fmt_time(expires),
            integration::CONTENT_TYPE
        ],
    )?;
    Ok(message)
}

/// Deliver message `msg`'s cc, after the message itself: record each in
/// `message_cc`; deliver the local ones to their inboxes; and queue one
/// handoff per remote namespace other than `recipient_namespace` (whose
/// handoff, if remote, the caller queued). `message` is the message's
/// exact common form, needed whenever a cc is remote. A namespace whose
/// connected adapter lacks cc.v1 gets a handoff that is never sent:
/// rejected at once as `cc_unsupported`, naming its addresses, with a
/// notice to the sender. Returns how many local cc were delivered.
pub(super) fn deliver(
    ctx: &Ctx,
    me: &db::Principal,
    msg: i64,
    message: Option<&mp::Message>,
    recipient_namespace: &str,
    cc: &Cc,
) -> Result<usize> {
    let local = db::namespace(ctx.conn)?;
    let mut delivered = 0;
    let mut remote: Vec<(String, String)> = Vec::new(); // (namespace, integration)
    for (position, r) in cc.list.iter().enumerate() {
        let entity_ref = r.address.entity.as_ref().context("cc without an entity")?;
        let row = match &r.local {
            Some(p) => {
                check_focus(ctx, me, Some(p))?;
                db::insert_delivery(ctx.conn, msg, p.kind, p.id)?;
                delivered += 1;
                db::native_address_row(ctx.conn, p.kind.into(), p.id)?
            }
            None => {
                check_focus(ctx, me, None)?;
                let ns = &entity_ref.namespace;
                let integration = match remote.iter().find(|(n, _)| n == ns) {
                    Some((_, i)) => i.clone(),
                    None => {
                        let i = integration::route_for(ctx, ns, "remote cc")?;
                        remote.push((ns.clone(), i.clone()));
                        i
                    }
                };
                store::bind_namespace(ctx.conn, ns, &integration)?;
                let entity = store::foreign_entity(
                    ctx.conn,
                    ns,
                    &entity_ref.entity_id,
                    "unknown",
                    &ctx.now_s,
                )?;
                store::foreign_address(ctx.conn, entity, &r.address.address_id, &integration)?
            }
        };
        db::cc::insert(
            ctx.conn,
            msg,
            position,
            row,
            r.address.run_id.as_deref().unwrap_or(""),
        )?;
    }
    for (ns, integration) in remote {
        if ns == recipient_namespace || ns == local {
            continue;
        }
        let message = message.context("a remote cc needs the message's exact form")?;
        let outbox = store::insert_outbox(ctx.conn, &integration, msg, &ns, &db::new_message_id())?;
        if cc.supports(&integration) == Some(false) {
            integration::refuse_unsupported(ctx, outbox, message, &ns)?;
        }
    }
    Ok(delivered)
}
