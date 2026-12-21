//! Reply plans (D138 items 6 and 7) on a board in memory: will, his agents
//! Bot and Frank, Lu (another human's agent), and an integration `hub`
//! with publication on, so remote sends and cc are queued.

use super::*;
use crate::service::{self, integration};

fn human(conn: &mut Connection, name: &str) -> Caller {
    service::ensure_human(conn, proto::EnsureHumanRequest { name: name.into() }).unwrap();
    Caller {
        human: Some(name.into()),
        ..Default::default()
    }
}

fn agent(conn: &mut Connection, owner: &Caller, name: &str) -> Caller {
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
    Caller {
        token: Some(token),
        ..Default::default()
    }
}

struct Board {
    conn: Connection,
    will: Caller,
    bot: Caller,
    frank: Caller,
}

fn board() -> Board {
    let mut conn = Connection::open_in_memory().unwrap();
    db::migrate(&mut conn).unwrap();
    let will = human(&mut conn, "will");
    let bot = agent(&mut conn, &will, "Bot");
    let frank = agent(&mut conn, &will, "Frank");
    integration::admin_add(&mut conn, "hub").unwrap();
    integration::admin_publish(&mut conn, "hub", true).unwrap();
    Board {
        conn,
        will,
        bot,
        frank,
    }
}

impl Board {
    fn send(&mut self, from: &Caller, to: &str, cc: &[&str], body: &str) -> i64 {
        service::send(
            &mut self.conn,
            from,
            proto::SendRequest {
                to: to.into(),
                body: body.into(),
                cc: cc.iter().map(|c| c.to_string()).collect(),
                ..Default::default()
            },
        )
        .unwrap()
        .id
        .unwrap()
    }

    fn plan(&mut self, who: &Caller, req: proto::PlanReplyRequest) -> Result<Step> {
        plan(&mut self.conn, who, &req)
    }

    fn done(&mut self, who: &Caller, req: proto::PlanReplyRequest) -> proto::PlanReplyResponse {
        match self.plan(who, req).unwrap() {
            Step::Done(r) => r,
            _ => panic!("expected a finished plan"),
        }
    }
}

fn all(id: i64) -> proto::PlanReplyRequest {
    proto::PlanReplyRequest {
        message_id: id,
        all: true,
        ..Default::default()
    }
}

#[test]
fn a_reply_quotes_the_message_only_for_a_cc_who_never_got_it() {
    let mut b = board();
    let (bot, will) = (b.bot.clone(), b.will.clone());
    let id = b.send(&bot, "will", &[], "line one\nline two");
    // Frank never received it: the reply quotes it for him.
    let r = b.done(
        &will,
        proto::PlanReplyRequest {
            message_id: id,
            cc: vec!["Frank".into()],
            ..Default::default()
        },
    );
    assert_eq!(r.to, "Bot");
    assert_eq!(r.cc, ["id:will/Frank@bbs"]);
    let origin: String = b
        .conn
        .query_row(
            "SELECT origin_message_id FROM messages WHERE id = ?1",
            [id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        r.quote,
        format!("> will/Bot@bbs wrote (bbs:{origin}):\n> line one\n> line two\n\n")
    );
    assert!(r.offer.is_empty() && r.group.is_none());
    // A plain reply with no cc has no quote.
    let r = b.done(
        &will,
        proto::PlanReplyRequest {
            message_id: id,
            ..Default::default()
        },
    );
    assert_eq!((r.cc.len(), r.quote.as_str()), (0, ""));
}

#[test]
fn a_quote_is_cut_at_four_lines_or_300_bytes() {
    let m = |body: &str| mp::Message {
        id: Some(mp::MessageRef {
            namespace: "work".into(),
            message_id: "m1".into(),
        }),
        sender: Some(address("work", "ann")),
        recipient: Some(address("bbs", "will")),
        body: body.as_bytes().to_vec(),
        ..Default::default()
    };
    let fresh = [address("bbs", "will/frank")];
    let q = quote(&m("1\n2\n3\n4\n5"), &fresh);
    assert_eq!(q, "> ann@work wrote (work:m1):\n> 1\n> 2\n> 3\n> 4 …\n\n");
    let q = quote(&m(&"é".repeat(200)), &fresh);
    assert!(q.contains(" …\n"), "{q}");
    assert!(q.len() <= 29 + 2 + 300 + 6, "{}", q.len());
    // A blank line is quoted bare, without a trailing space.
    assert!(quote(&m("a\n\nb"), &fresh).contains(">\n> b"));
    // The author, the recipient and the cc are no reason to quote.
    let mut known = m("hi");
    known.cc = vec![address("bbs", "will/frank")];
    assert_eq!(quote(&known, &fresh), "");
    assert_eq!(quote(&m("hi"), &[address("work", "ann")]), "");
}

fn address(ns: &str, id: &str) -> mp::AddressRef {
    mp::AddressRef {
        entity: Some(mp::EntityRef {
            namespace: ns.into(),
            entity_id: id.into(),
        }),
        address_id: "native".into(),
        run_id: None,
    }
}

/// Reply-all of a direct message: the sender, with the recipient and cc as
/// cc, without the replier, duplicates or what `without` names; more than
/// 10 is refused, listing them.
#[test]
fn reply_all_of_a_direct_message_names_everyone_else() {
    let mut b = board();
    let (bot, frank) = (b.bot.clone(), b.frank.clone());
    let id = b.send(&bot, "Frank", &["will", "id:ann@work"], "plan?");
    let r = b.done(&frank, all(id));
    assert_eq!(r.to, "Bot");
    assert_eq!(r.cc, ["id:will@bbs", "id:ann@work"]);
    assert_eq!(r.quote, "", "everyone named received it");
    // without trims by entity, a run included, and cc adds.
    let r = b.done(
        &frank,
        proto::PlanReplyRequest {
            without: vec!["ann@work#r1".into()],
            cc: vec!["id:kim@lab".into()],
            ..all(id)
        },
    );
    assert_eq!(r.cc, ["id:will@bbs", "id:kim@lab"]);
    assert!(r.quote.contains("plan?"), "kim never received it");
    // without needs all.
    let err = b
        .plan(
            &frank,
            proto::PlanReplyRequest {
                message_id: id,
                without: vec!["will".into()],
                ..Default::default()
            },
        )
        .err()
        .unwrap();
    assert!(err.to_string().contains("set all"), "{err}");

    // Eleven: refused, listing them all, until trimmed.
    let ten: Vec<String> = (0..9).map(|i| format!("id:p{i}@lab")).collect();
    let ten: Vec<&str> = ten.iter().map(String::as_str).collect();
    let id = b.send(&bot, "Frank", &ten, "crowd");
    let err = b
        .plan(
            &frank,
            proto::PlanReplyRequest {
                cc: vec!["id:q@lab".into(), "id:r@lab".into()],
                ..all(id)
            },
        )
        .err()
        .unwrap();
    let text = err.to_string();
    assert!(text.contains("would name 11 cc, more than 10"), "{text}");
    assert!(
        text.contains("id:p0@lab") && text.contains("id:r@lab"),
        "{text}"
    );
    let r = b.done(
        &frank,
        proto::PlanReplyRequest {
            cc: vec!["id:q@lab".into(), "id:r@lab".into()],
            without: vec!["p0@lab".into()],
            ..all(id)
        },
    );
    assert_eq!(r.cc.len(), 10);
}

#[test]
fn reply_all_is_not_offered_on_this_boards_groups_or_ones_own_mail() {
    let mut b = board();
    let (will, bot) = (b.will.clone(), b.bot.clone());
    service::group_register(
        &mut b.conn,
        &will,
        proto::GroupRegisterRequest {
            group: "crew".into(),
            description: None,
        },
    )
    .unwrap();
    service::group_add(
        &mut b.conn,
        &will,
        proto::GroupAddRequest {
            group: "crew".into(),
            agents: vec!["Bot".into()],
        },
    )
    .unwrap();
    service::send(
        &mut b.conn,
        &will,
        proto::SendRequest {
            to: "@crew".into(),
            body: "all hands".into(),
            ..Default::default()
        },
    )
    .unwrap();
    let id: i64 = b
        .conn
        .query_row("SELECT max(id) FROM messages", [], |r| r.get(0))
        .unwrap();
    let r = b.done(&bot, all(id));
    assert!(
        r.offer.contains("@crew is a group of this BBS"),
        "{}",
        r.offer
    );
    assert_eq!(r.to, "will", "the plain reply goes to the sender");
    // The sender can't reply to its own message.
    assert!(b.plan(&will, all(id)).is_err());
}

/// A message whose recipient is elsewhere: Directory decides. Without an
/// answer the plain reply is offered; a person or agent is an ordinary
/// reply-all; a group is a thread follow-up, checked before it is offered.
#[test]
fn reply_all_asks_directory_whether_the_recipient_is_a_group() {
    let mut b = board();
    let (bot, will) = (b.bot.clone(), b.will.clone());
    let id = b.send(&bot, "id:ops@hub", &["will"], "deploy?");
    let Step::Kind(p) = b.plan(&will, all(id)).unwrap() else {
        panic!("expected a directory step");
    };
    assert_eq!(shown(Some(p.candidate())), "ops@hub");

    // Directory unavailable: the plain reply, with why.
    let r = match after_directory(&mut b.conn, &will, p, Err("relay_unavailable".into())).unwrap() {
        Step::Done(r) => r,
        _ => panic!("expected an offer"),
    };
    assert!(
        r.offer
            .contains("could not tell whether ops@hub is a group (relay_unavailable)"),
        "{}",
        r.offer
    );
    assert_eq!(r.to, "Bot");
    assert!(r.cc.is_empty());

    // A person: reply-all as for a direct message.
    let Step::Kind(p) = b.plan(&will, all(id)).unwrap() else {
        panic!()
    };
    let r = match after_directory(&mut b.conn, &will, p, Ok(directory("human", false))).unwrap() {
        Step::Done(r) => r,
        _ => panic!("expected a plan"),
    };
    assert_eq!(
        (r.to.as_str(), r.cc.clone()),
        ("Bot", vec!["id:ops@hub".to_string()])
    );
    assert!(r.offer.is_empty());

    // A group whose home doesn't take thread replies: the plain reply.
    let Step::Kind(p) = b.plan(&will, all(id)).unwrap() else {
        panic!()
    };
    let r = match after_directory(&mut b.conn, &will, p, Ok(directory("group", false))).unwrap() {
        Step::Done(r) => r,
        _ => panic!("expected an offer"),
    };
    assert!(
        r.offer.contains("doesn't support thread replies"),
        "{}",
        r.offer
    );

    // A group that does: a follow-up under the message itself, with the
    // sender as cc; will was cc'd, so the root is looked up first.
    let Step::Kind(p) = b.plan(&will, all(id)).unwrap() else {
        panic!()
    };
    let Step::Group(g) =
        after_directory(&mut b.conn, &will, p, Ok(directory("group", true))).unwrap()
    else {
        panic!("expected group checks");
    };
    let origin: String = b
        .conn
        .query_row(
            "SELECT origin_message_id FROM messages WHERE id = ?1",
            [id],
            |r| r.get(0),
        )
        .unwrap();
    let root = format!("bbs:{origin}");
    assert_eq!(g.root_lookup.as_deref(), Some(root.as_str()));
    assert_eq!(g.replier(), "will");
    let record = |thread_root: &str, sender: &str| proto::HubGroupHistoryResponse {
        records: vec![proto::HubHistoryRecord {
            sender: Some(proto::HubEntity {
                namespace: "hub".into(),
                entity_id: sender.into(),
            }),
            thread_root_namespace: "hub".into(),
            thread_root_id: thread_root.into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let senders = |list: &[&str], complete: bool| proto::HubGroupResponse {
        senders: list.iter().map(|s| s.to_string()).collect(),
        senders_complete: complete,
        detail: "more than 3 pages of members".into(),
        ..Default::default()
    };
    // Every check passes: the follow-up, with no quote.
    let r = g.finish(
        Some(Ok(record("", "will/bot"))),
        Ok(senders(&["will", "Bot"], true)),
    );
    assert!(r.offer.is_empty(), "{}", r.offer);
    assert_eq!(r.to, "ops@hub");
    assert_eq!(r.group.as_ref().unwrap().entity_id, "ops");
    assert_eq!(r.thread_root, root);
    assert_eq!(r.in_reply_to, "", "the root answers itself");
    assert_eq!(r.cc, ["id:will/Bot@bbs"]);
    assert_eq!(r.quote, "");

    // Each failed or unanswered check offers the plain reply.
    type Case<'a> = (
        Option<Result<proto::HubGroupHistoryResponse>>,
        Result<proto::HubGroupResponse>,
        &'a str,
    );
    let cases: Vec<Case> = vec![
        (
            Some(Ok(proto::HubGroupHistoryResponse::default())),
            Ok(senders(&["will"], true)),
            "did not admit root",
        ),
        (
            Some(Ok(record("r0", "will/bot"))),
            Ok(senders(&["will"], true)),
            "is a follow-up, not a thread root",
        ),
        (
            Some(Ok(record("", "ops"))),
            Ok(senders(&["will"], true)),
            "is a notice",
        ),
        (
            Some(Err(anyhow::anyhow!("relay_unavailable"))),
            Ok(senders(&["will"], true)),
            "could not check that ops@hub admitted root",
        ),
        (
            Some(Ok(record("", "will/bot"))),
            Ok(senders(&["Bot"], true)),
            "will may not post in ops@hub's threads",
        ),
        (
            Some(Ok(record("", "will/bot"))),
            Ok(senders(&["will"], false)),
            "could not check that will may post in ops@hub",
        ),
    ];
    for (root, senders, why) in cases {
        let Step::Kind(p) = b.plan(&will, all(id)).unwrap() else {
            panic!()
        };
        let Step::Group(g) =
            after_directory(&mut b.conn, &will, p, Ok(directory("group", true))).unwrap()
        else {
            panic!()
        };
        let r = g.finish(root, senders);
        assert!(r.offer.contains(why), "{why}: {}", r.offer);
        assert_eq!(r.to, "Bot", "the plain reply goes to the sender");
        assert!(r.group.is_none());
    }
}

fn directory(kind: &str, threads: bool) -> mp::DirectoryResult {
    let mut ops = mp::EntityDescriptor {
        entity: address("hub", "ops").entity,
        kind: kind.into(),
        lifecycle: mp::Lifecycle::Active as i32,
        ..Default::default()
    };
    ops.addresses = vec![mp::AddressDescriptor {
        address: Some(address("hub", "ops")),
        lifecycle: mp::Lifecycle::Active as i32,
        supported_operations: if threads {
            vec![mp::Operation::ThreadReply as i32]
        } else {
            Vec::new()
        },
        is_default: true,
        ..Default::default()
    }];
    mp::DirectoryResult {
        entities: vec![ops],
        ..Default::default()
    }
}

/// A board with no Hub integration plans a reply-all whose group is
/// elsewhere as the plain reply, saying why.
#[test]
fn a_local_board_offers_the_plain_reply() {
    let mut b = board();
    let (bot, will) = (b.bot.clone(), b.will.clone());
    let id = b.send(&bot, "id:ops@hub", &["will"], "deploy?");
    let r = plan_here(&mut b.conn, &will, &all(id)).unwrap();
    assert!(
        r.offer.contains(
            "could not tell whether ops@hub is a group (a local board has no Hub integration)"
        ),
        "{}",
        r.offer
    );
}
