//! A message's cc (D138): the structure rules every hop applies, as Hub's
//! `cc` and `threads` packages do, and the pair rule that matches a group
//! copy to its original. An address carries no kind, so the group check is
//! left to the send and to admission.

use crate::db::validate_namespace;
use crate::entity::{valid_id, valid_wire_entity_id};
use crate::hub_proto::msgproto_v1 as mp;

/// The most cc a message, or a copy's `original_cc`, may name.
pub const MAX: usize = 10;

/// Listed in `BbsHello` and `AdapterHello` (and in a relay `PeerHello`) by
/// a peer that delivers and routes cc.
pub const CAPABILITY: &str = "cc.v1";

/// Whether two addresses are the same, run included: a persistent address
/// and one of its runs are different addresses.
pub fn same_address(a: &mp::AddressRef, b: &mp::AddressRef) -> bool {
    a.entity == b.entity && a.address_id == b.address_id && a.run_id == b.run_id
}

/// The addresses `m` names in namespace `ns`: its recipient, then its cc in
/// order.
pub fn named(m: &mp::Message, ns: &str) -> Vec<mp::AddressRef> {
    m.recipient
        .iter()
        .chain(&m.cc)
        .filter(|a| a.entity.as_ref().is_some_and(|e| e.namespace == ns))
        .cloned()
        .collect()
}

/// The namespaces `m` names, recipient's first, then each cc's new one in
/// order.
pub fn namespaces(m: &mp::Message) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for a in m.recipient.iter().chain(&m.cc) {
        if let Some(e) = &a.entity
            && !out.contains(&e.namespace)
        {
            out.push(e.namespace.clone());
        }
    }
    out
}

/// Refuse each of `addrs` with one reason and detail.
pub fn refusals(addrs: &[mp::AddressRef], reason: &str, detail: &str) -> Vec<mp::AddressRefusal> {
    addrs
        .iter()
        .map(|a| mp::AddressRefusal {
            address: Some(a.clone()),
            reason: reason.to_string(),
            detail: detail.to_string(),
        })
        .collect()
}

/// The longest refusal detail kept, as Hub's `cc.MaxRefusalDetail`.
pub const MAX_REFUSAL_DETAIL: usize = 256;

/// The refusals a hop's result may carry for `m` in `destination` (empty
/// for the recipient's namespace), each checked on its own: an address
/// that is incomplete, not named there, or listed again is left out; a
/// reason that is not a code (1-64 of `[a-z0-9_]`) reads `rejected`; a
/// detail loses control characters and is cut to [`MAX_REFUSAL_DETAIL`]
/// bytes. At most the recipient and [`MAX`] cc are kept.
pub fn kept_refusals(
    m: &mp::Message,
    destination: &str,
    refused: &[mp::AddressRefusal],
) -> Vec<mp::AddressRefusal> {
    let destination = if destination.is_empty() {
        m.recipient
            .as_ref()
            .and_then(|r| r.entity.as_ref())
            .map_or("", |e| e.namespace.as_str())
    } else {
        destination
    };
    let named = named(m, destination);
    let mut out: Vec<mp::AddressRefusal> = Vec::new();
    for r in refused.iter().take(MAX + 1) {
        let Some(a) = r.address.as_ref().filter(|a| valid_address(a)) else {
            continue;
        };
        if !named.iter().any(|n| same_address(n, a))
            || out
                .iter()
                .any(|k| k.address.as_ref().is_some_and(|k| same_address(k, a)))
        {
            continue;
        }
        let code = (1..=64).contains(&r.reason.len())
            && r.reason
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
        let mut detail = String::new();
        for c in r.detail.chars().filter(|c| !c.is_control()) {
            if detail.len() + c.len_utf8() > MAX_REFUSAL_DETAIL {
                break;
            }
            detail.push(c);
        }
        out.push(mp::AddressRefusal {
            address: Some(a.clone()),
            reason: if code {
                r.reason.clone()
            } else {
                "rejected".into()
            },
            detail,
        });
    }
    out
}

/// A complete address: valid namespace, entity, address and run IDs.
pub fn valid_address(a: &mp::AddressRef) -> bool {
    a.entity.as_ref().is_some_and(|e| {
        validate_namespace(&e.namespace).is_ok() && valid_wire_entity_id(&e.entity_id)
    }) && valid_id(&a.address_id)
        && a.run_id.as_deref().is_none_or(valid_id)
}

fn valid_ref(r: Option<&mp::MessageRef>) -> bool {
    r.is_some_and(|r| validate_namespace(&r.namespace).is_ok() && valid_id(&r.message_id))
}

/// At most [`MAX`] complete, distinct addresses, none equal to any of
/// `excluded`.
pub fn check_list(
    field: &str,
    list: &[mp::AddressRef],
    excluded: &[Option<&mp::AddressRef>],
) -> Result<(), String> {
    if list.len() > MAX {
        return Err(format!(
            "{field} names {} addresses; at most {MAX}",
            list.len()
        ));
    }
    for (i, a) in list.iter().enumerate() {
        if !valid_address(a) {
            return Err(format!("{field}[{i}] is not a complete address"));
        }
        if excluded.iter().flatten().any(|x| same_address(a, x)) {
            return Err(format!("{field}[{i}] equals the sender or recipient"));
        }
        if list[..i].iter().any(|b| same_address(a, b)) {
            return Err(format!("{field}[{i}] is named twice"));
        }
    }
    Ok(())
}

/// Check `m`'s cc and, on a member copy, `original_cc` (Hub's
/// `cc.ValidateStructure`). A member copy carries no cc of its own.
pub fn check_structure(m: &mp::Message) -> Result<(), String> {
    check_list("cc", &m.cc, &[m.sender.as_ref(), m.recipient.as_ref()])?;
    let Some(gc) = &m.group_copy else {
        return Ok(());
    };
    if !m.cc.is_empty() {
        return Err("a group copy carries original_cc, not cc".into());
    }
    check_list(
        "original_cc",
        &gc.original_cc,
        &[gc.original_sender.as_ref(), m.sender.as_ref()],
    )
}

fn same_entity(a: Option<&mp::EntityRef>, b: Option<&mp::EntityRef>) -> bool {
    a.is_some() && a == b
}

fn same_ref(a: Option<&mp::MessageRef>, b: Option<&mp::MessageRef>) -> bool {
    a.is_some() && a == b
}

/// Whether `m` is a group notice: a copy whose original sender is its
/// sender, or an original from an entity to itself.
fn is_notice(m: &mp::Message) -> bool {
    let sender = m.sender.as_ref().and_then(|s| s.entity.as_ref());
    match &m.group_copy {
        Some(gc) if gc.original_sender.is_some() => same_entity(
            gc.original_sender.as_ref().and_then(|s| s.entity.as_ref()),
            sender,
        ),
        Some(_) => false,
        None => same_entity(sender, m.recipient.as_ref().and_then(|r| r.entity.as_ref())),
    }
}

/// The thread structure checks every hop applies (Hub's
/// `threads.ValidateStructure`): a complete reference, not the message's
/// own ID, no notice, and the thread's group is the copy's sender or the
/// original's recipient. A cc delivery of a follow-up passes: its
/// recipient is the thread's group.
pub fn check_thread(m: &mp::Message) -> Result<(), String> {
    let Some(t) = &m.thread else {
        return Ok(());
    };
    let group_ok = t.group.as_ref().is_some_and(|g| {
        validate_namespace(&g.namespace).is_ok() && valid_wire_entity_id(&g.entity_id)
    });
    if t.group.is_none() || t.root.is_none() {
        return Err("thread group and root are required".into());
    }
    if !group_ok {
        return Err("invalid thread group reference".into());
    }
    if !valid_ref(t.root.as_ref()) {
        return Err("invalid thread root reference".into());
    }
    if same_ref(t.root.as_ref(), m.id.as_ref()) {
        return Err("a message cannot be its own thread root".into());
    }
    let has_ends = m.sender.as_ref().is_some_and(|s| s.entity.is_some())
        && m.recipient.as_ref().is_some_and(|r| r.entity.is_some());
    if has_ends && is_notice(m) {
        return Err("a notice cannot carry thread metadata".into());
    }
    if let Some(gc) = &m.group_copy {
        if gc.original.is_none() || gc.original_sender.is_none() {
            return Err("a thread-bearing group_copy must be complete".into());
        }
        if same_ref(t.root.as_ref(), gc.original.as_ref()) {
            return Err("a root copy cannot carry thread metadata".into());
        }
        if !valid_ref(gc.original.as_ref()) {
            return Err("a thread-bearing copy has an invalid original reference".into());
        }
        let s = gc.original_sender.as_ref().unwrap();
        let sender_ok = s.entity.as_ref().is_some_and(|e| {
            validate_namespace(&e.namespace).is_ok() && valid_wire_entity_id(&e.entity_id)
        }) && valid_id(&s.address_id);
        if !sender_ok {
            return Err("a thread-bearing copy has an invalid original sender".into());
        }
        if s.run_id.as_deref().is_some_and(|r| !valid_id(r)) {
            return Err("a thread-bearing copy has an invalid original sender run".into());
        }
        if !same_entity(
            t.group.as_ref(),
            m.sender.as_ref().and_then(|s| s.entity.as_ref()),
        ) {
            return Err("copy thread group differs from its sender".into());
        }
        return Ok(());
    }
    if !same_entity(
        t.group.as_ref(),
        m.recipient.as_ref().and_then(|r| r.entity.as_ref()),
    ) {
        return Err("original thread group differs from its recipient".into());
    }
    Ok(())
}

/// Whether `c` is a member copy of the original `o` by the full pair rule
/// (D138 item 4): it names `o` as its original, its sender is `o`'s
/// recipient (the group), its body and content type are `o`'s, its
/// original sender is `o`'s sender, its `original_cc` is `o`'s cc in order,
/// and its thread is `o`'s.
pub fn pair(o: &mp::Message, c: &mp::Message) -> bool {
    let Some(gc) = &c.group_copy else {
        return false;
    };
    if o.group_copy.is_some() || o.id.is_none() || gc.original.is_none() || gc.original != o.id {
        return false;
    }
    let same = |a: &Option<mp::AddressRef>, b: &Option<mp::AddressRef>| match (a, b) {
        (Some(a), Some(b)) => same_address(a, b),
        (None, None) => true,
        _ => false,
    };
    same(&c.sender, &o.recipient)
        && c.body == o.body
        && c.content_type == o.content_type
        && same(&gc.original_sender, &o.sender)
        && gc.original_cc.len() == o.cc.len()
        && gc
            .original_cc
            .iter()
            .zip(&o.cc)
            .all(|(a, b)| same_address(a, b))
        && c.thread == o.thread
}

/// Whether the group copy `c` repeats exactly what `o`, a message kept here,
/// says: the pair rule, except that the group may send its copies from
/// another of its addresses than the one `o` went to.
pub fn repeats(o: &mp::Message, c: &mp::Message) -> bool {
    let entity = |a: &Option<mp::AddressRef>| a.as_ref().and_then(|a| a.entity.clone());
    let group = entity(&o.recipient);
    group.is_some()
        && group == entity(&c.sender)
        && pair(
            o,
            &mp::Message {
                sender: o.recipient.clone(),
                ..c.clone()
            },
        )
}

/// What [`pair`] compares, in one form: for an original, its ID, recipient,
/// body, content type, sender, cc and thread; for a complete group copy, the
/// same as the copy claims them (its original, sender, body, content type,
/// original sender, original cc and thread). An original and a copy pair
/// exactly when their forms are equal, so a client can match the two by a
/// digest of each, holding neither (D138 item 4). None for an incomplete
/// copy, which pairs with nothing.
pub fn pair_form(m: &mp::Message) -> Option<mp::Message> {
    let form = |id, sender, recipient, cc| mp::Message {
        id,
        sender,
        recipient,
        content_type: m.content_type.clone(),
        body: m.body.clone(),
        cc,
        thread: m.thread.clone(),
        ..Default::default()
    };
    match &m.group_copy {
        None => Some(form(
            m.id.clone(),
            m.sender.clone(),
            m.recipient.clone(),
            m.cc.clone(),
        )),
        Some(gc) if gc.original.is_some() => Some(form(
            gc.original.clone(),
            gc.original_sender.clone(),
            m.sender.clone(),
            gc.original_cc.clone(),
        )),
        Some(_) => None,
    }
}

/// [`pair_form`]'s key and digest: the original's `NAMESPACE:ID` and the
/// hex SHA-256 of the form's encoding.
pub fn pair_digest(m: &mp::Message) -> Option<(String, String)> {
    use prost::Message as _;
    use sha2::Digest as _;
    let form = pair_form(m)?;
    let id = form.id.as_ref()?;
    let key = format!("{}:{}", id.namespace, id.message_id);
    let digest = sha2::Sha256::digest(form.encode_to_vec());
    Some((key, data_encoding::HEXLOWER.encode(&digest)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn original() -> mp::Message {
        mp::Message {
            content_type: "text/plain".into(),
            body: b"hello".to_vec(),
            thread: Some(mp::ThreadRef {
                group: addr("hub", "ops", None).entity,
                root: Some(mp::MessageRef {
                    namespace: "hub".into(),
                    message_id: "r1".into(),
                }),
            }),
            recipient: Some(addr("hub", "ops", None)),
            ..message(vec![addr("bbs", "scout", None)])
        }
    }

    fn copy_of(o: &mp::Message) -> mp::Message {
        mp::Message {
            id: Some(mp::MessageRef {
                namespace: "hub".into(),
                message_id: "c1".into(),
            }),
            sender: o.recipient.clone(),
            recipient: Some(addr("bbs", "scout", None)),
            content_type: o.content_type.clone(),
            body: o.body.clone(),
            thread: o.thread.clone(),
            group_copy: Some(mp::GroupCopy {
                original: o.id.clone(),
                original_sender: o.sender.clone(),
                original_cc: o.cc.clone(),
            }),
            ..Default::default()
        }
    }

    /// The digests agree exactly when the full pair rule does.
    #[test]
    fn pair_digests_follow_the_pair_rule() {
        let o = original();
        let same = |c: &mp::Message| {
            let by_digest = pair_digest(&o) == pair_digest(c);
            assert_eq!(by_digest, pair(&o, c), "{c:?}");
            by_digest
        };
        assert!(same(&copy_of(&o)));
        let changes: [fn(&mut mp::Message); 6] = [
            |c| c.body = b"other".to_vec(),
            |c| c.content_type = "text/markdown".into(),
            |c| c.group_copy.as_mut().unwrap().original_sender = Some(addr("bbs", "ann", None)),
            |c| c.group_copy.as_mut().unwrap().original_cc.clear(),
            |c| c.thread = None,
            |c| c.sender = Some(addr("hub", "dev", None)),
        ];
        for change in changes {
            let mut c = copy_of(&o);
            change(&mut c);
            assert!(!same(&c));
        }
        // A run differs from its persistent address.
        let mut c = copy_of(&o);
        c.group_copy.as_mut().unwrap().original_sender = Some(addr("bbs", "will", Some("r1")));
        assert!(!same(&c));
        // A copy naming another original has another key.
        let mut c = copy_of(&o);
        c.group_copy.as_mut().unwrap().original = c.id.clone();
        assert!(!same(&c));
        // An incomplete copy pairs with nothing.
        let mut c = copy_of(&o);
        c.group_copy.as_mut().unwrap().original = None;
        assert_eq!(pair_digest(&c), None);
    }

    fn addr(ns: &str, id: &str, run: Option<&str>) -> mp::AddressRef {
        mp::AddressRef {
            entity: Some(mp::EntityRef {
                namespace: ns.into(),
                entity_id: id.into(),
            }),
            address_id: "native".into(),
            run_id: run.map(str::to_string),
        }
    }

    fn message(cc: Vec<mp::AddressRef>) -> mp::Message {
        mp::Message {
            id: Some(mp::MessageRef {
                namespace: "bbs".into(),
                message_id: "m1".into(),
            }),
            sender: Some(addr("bbs", "will", None)),
            recipient: Some(addr("hub", "ann", None)),
            cc,
            ..Default::default()
        }
    }

    #[test]
    fn structure_follows_hub() {
        assert!(check_structure(&message(vec![addr("x", "b", None)])).is_ok());
        // Entity IDs on the wire are any depth, as Hub's are.
        assert!(check_structure(&message(vec![addr("hub", "org/team/agent", None)])).is_ok());
        let err = |m: mp::Message| check_structure(&m).unwrap_err();
        assert!(err(message(vec![addr("hub", "ann", None)])).contains("sender or recipient"));
        assert!(err(message(vec![addr("bbs", "will", None)])).contains("sender or recipient"));
        // A run is a different address from its persistent one.
        assert!(check_structure(&message(vec![addr("hub", "ann", Some("r1"))])).is_ok());
        assert!(err(message(vec![addr("x", "b", None), addr("x", "b", None)])).contains("twice"));
        let eleven = (0..11).map(|i| addr("x", &format!("b{i}"), None)).collect();
        assert!(err(message(eleven)).contains("at most 10"));
        let mut copy = message(vec![addr("x", "b", None)]);
        copy.group_copy = Some(mp::GroupCopy::default());
        assert!(err(copy).contains("original_cc"));
    }

    #[test]
    fn refusals_are_kept_one_by_one() {
        let m = message(vec![addr("hub", "bo", None), addr("x", "b", None)]);
        let r = |a: mp::AddressRef, reason: &str, detail: &str| mp::AddressRefusal {
            address: Some(a),
            reason: reason.into(),
            detail: detail.into(),
        };
        let kept = kept_refusals(
            &m,
            "",
            &[
                r(
                    addr("hub", "ann", None),
                    "recipient_unknown",
                    "no\u{1b}[31m one",
                ),
                r(addr("x", "b", None), "recipient_unknown", ""),
                r(addr("hub", "zed", None), "recipient_unknown", ""),
                r(addr("hub", "ann", None), "cc_group", ""),
                r(addr("hub", "bo", None), "Bad Reason", &"é".repeat(200)),
            ],
        );
        assert_eq!(
            kept.iter()
                .map(|k| (
                    k.address
                        .as_ref()
                        .unwrap()
                        .entity
                        .as_ref()
                        .unwrap()
                        .entity_id
                        .as_str(),
                    k.reason.as_str(),
                ))
                .collect::<Vec<_>>(),
            [("ann", "recipient_unknown"), ("bo", "rejected")]
        );
        assert_eq!(kept[0].detail, "no[31m one");
        assert!(kept[1].detail.len() <= MAX_REFUSAL_DETAIL);
        assert_eq!(kept_refusals(&m, "x", &kept), []);
    }

    #[test]
    fn namespaces_and_named() {
        let m = message(vec![
            addr("x", "b", None),
            addr("hub", "c", None),
            addr("x", "d", None),
        ]);
        assert_eq!(namespaces(&m), ["hub", "x"]);
        let x: Vec<String> = named(&m, "x")
            .into_iter()
            .map(|a| a.entity.unwrap().entity_id)
            .collect();
        assert_eq!(x, ["b", "d"]);
        assert_eq!(named(&m, "hub").len(), 2);
    }
}
