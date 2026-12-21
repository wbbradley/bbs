//! Hub's `internal/groupread` tests, case for case.

use super::*;

const NOW: i64 = 1_800_000_000_000_000;

fn r#ref(ns: &str, id: &str) -> mp::EntityRef {
    mp::EntityRef {
        namespace: ns.into(),
        entity_id: id.into(),
    }
}

fn query(q: Query) -> mp::GroupQuery {
    mp::GroupQuery {
        query_id: "q1".into(),
        requester: Some(mp::HomeRequester {
            namespace: "bbs".into(),
        }),
        namespace: "hub".into(),
        deadline_unix_micros: NOW + 5_000_000,
        query: Some(q),
    }
}

fn groups(member_namespace: Option<&str>, token: &[u8]) -> Query {
    Query::Groups(mp::GroupsQuery {
        member_namespace: member_namespace.map(Into::into),
        page_token: token.to_vec(),
    })
}

fn info_q(group: mp::EntityRef, token: &[u8]) -> Query {
    Query::Info(mp::GroupInfoQuery {
        group: Some(group),
        page_token: token.to_vec(),
    })
}

fn history_q(group: mp::EntityRef, page_size: u32) -> Query {
    Query::History(mp::GroupHistoryQuery {
        group: Some(group),
        page_size,
        page_token: vec![],
        message: None,
    })
}

type Mutate = Box<dyn Fn(&mut mp::GroupQuery)>;

#[test]
fn check_query_bounds() {
    for q in [
        query(groups(None, b"")),
        query(groups(Some("bbs"), &[0; 256])),
        query(info_q(r#ref("hub", "ops"), b"")),
        query(history_q(r#ref("hub", "ops"), 50)),
    ] {
        check_query(&q, NOW).unwrap();
    }
    let bad = "Not A Namespace";
    let cases: Vec<(&str, Mutate)> = vec![
        ("query id", Box::new(|q| q.query_id.clear())),
        ("no requester", Box::new(|q| q.requester = None)),
        (
            "bad requester",
            Box::new(|q| q.requester.as_mut().unwrap().namespace = bad.into()),
        ),
        ("namespace", Box::new(|q| q.namespace = bad.into())),
        ("no deadline", Box::new(|q| q.deadline_unix_micros = 0)),
        (
            "far deadline",
            Box::new(|q| q.deadline_unix_micros = NOW + 30_000_001),
        ),
        ("no query", Box::new(|q| q.query = None)),
        (
            "bad filter",
            Box::new(|q| q.query = Some(groups(Some(bad), b""))),
        ),
        (
            "long token",
            Box::new(|q| q.query = Some(groups(None, &[0; 257]))),
        ),
        (
            "no group",
            Box::new(|q| q.query = Some(Query::Info(mp::GroupInfoQuery::default()))),
        ),
        (
            "other namespace",
            Box::new(|q| q.query = Some(info_q(r#ref("work", "ops"), b""))),
        ),
        (
            "history mismatch",
            Box::new(|q| q.query = Some(history_q(r#ref("work", "ops"), 0))),
        ),
        (
            "page size",
            Box::new(|q| q.query = Some(history_q(r#ref("hub", "ops"), 51))),
        ),
    ];
    for (name, mutate) in cases {
        let mut q = query(groups(None, b""));
        mutate(&mut q);
        assert!(check_query(&q, NOW).is_err(), "{name}: accepted");
    }
}

#[test]
fn page_sizes() {
    assert_eq!((page_size(0), page_size(7), page_size(99)), (10, 7, 50));
}

fn group(id: &str) -> mp::EntityDescriptor {
    mp::EntityDescriptor {
        entity: Some(r#ref("hub", id)),
        kind: "group".into(),
        display_name: id.into(),
        ..Default::default()
    }
}

fn result(r: R) -> mp::GroupResult {
    mp::GroupResult {
        query_id: "q1".into(),
        result: Some(r),
        ..Default::default()
    }
}

fn refusal(code: &str) -> mp::GroupResult {
    mp::GroupResult {
        query_id: "q1".into(),
        error_code: code.into(),
        ..Default::default()
    }
}

fn list(gs: Vec<mp::GroupSummary>) -> mp::GroupResult {
    result(R::Groups(mp::GroupList { groups: gs }))
}

fn summary(g: mp::EntityDescriptor, count: u32, members: Vec<mp::GroupParty>) -> mp::GroupSummary {
    mp::GroupSummary {
        group: Some(g),
        member_count: count,
        requester_members: members,
    }
}

fn party(ns: &str, id: &str, member: bool, write: bool) -> mp::GroupParty {
    mp::GroupParty {
        entity: Some(r#ref(ns, id)),
        member,
        write,
    }
}

#[test]
fn check_answer_binding() {
    let q = query(groups(None, b""));
    let a = mp::GroupAnswer {
        query_record_hash: b"h".to_vec(),
        namespace: "hub".into(),
        result: Some(list(vec![])),
    };
    check_answer(&q, b"h", &a, a.encoded_len()).unwrap();
    assert!(check_answer(&q, b"other", &a, 10).is_err());
    assert!(check_answer(&q, b"h", &a, MAX_ANSWER_BYTES + 1).is_err());
    let other = mp::GroupAnswer {
        namespace: "work".into(),
        ..a.clone()
    };
    assert!(check_answer(&q, b"h", &other, 10).is_err());
    let none = mp::GroupAnswer { result: None, ..a };
    assert!(check_answer(&q, b"h", &none, 10).is_err());
}

#[test]
fn refusals() {
    let q = query(groups(None, b""));
    let per_group = query(info_q(r#ref("hub", "ops"), b""));
    for code in REFUSALS {
        check_result(&per_group, &refusal(code), false).unwrap();
        // A listing is a list, possibly empty, never not_found.
        assert_eq!(
            check_result(&q, &refusal(code), false).is_ok(),
            code != NOT_FOUND,
            "listing {code}"
        );
    }
    let cases = [
        ("neither", refusal("")),
        (
            "both",
            mp::GroupResult {
                result: Some(R::Groups(mp::GroupList::default())),
                ..refusal(NOT_FOUND)
            },
        ),
        (
            "token",
            mp::GroupResult {
                next_page_token: b"t".to_vec(),
                ..refusal(NOT_EXPOSED)
            },
        ),
        ("unknown code", refusal("home_offline")),
        (
            "other query",
            mp::GroupResult {
                query_id: "q2".into(),
                ..refusal(NOT_EXPOSED)
            },
        ),
        (
            "wrong kind",
            result(R::Info(mp::GroupInfo {
                group: Some(group("ops")),
                parties: vec![],
                ..Default::default()
            })),
        ),
        (
            "long detail",
            mp::GroupResult {
                detail: "d".repeat(1025),
                ..refusal(NOT_EXPOSED)
            },
        ),
        (
            "long token",
            mp::GroupResult {
                next_page_token: vec![0; 257],
                ..list(vec![])
            },
        ),
    ];
    for (name, r) in cases {
        assert!(check_result(&q, &r, false).is_err(), "{name}: accepted");
    }
}

/// The relay's codes never overlap the signed refusals, and only a relayed
/// result (BBS reading `remote_group_result`) accepts them.
#[test]
fn relay_codes_are_not_refusals() {
    let q = query(groups(None, b""));
    for code in RELAY_CODES {
        assert!(!REFUSALS.contains(&code), "{code} is both");
        assert!(check_result(&q, &refusal(code), false).is_err(), "{code}");
        check_result(&q, &refusal(code), true).unwrap();
    }
    assert!(check_result(&q, &refusal("rejected"), true).is_err());
}

#[test]
fn check_list() {
    let q = query(groups(None, b""));
    let member = party("bbs", "scout", true, true);
    let good = list(vec![
        summary(group("a"), 2, vec![member.clone()]),
        summary(group("b"), 1, vec![]),
    ]);
    check_result(&q, &good, false).unwrap();
    let many = (0..51)
        .map(|i| summary(group(&"g".repeat(i + 1)), 0, vec![]))
        .collect();
    let foreign = mp::EntityDescriptor {
        entity: Some(r#ref("work", "a")),
        ..Default::default()
    };
    let agent = mp::EntityDescriptor {
        kind: "agent".into(),
        ..group("a")
    };
    let big = mp::EntityDescriptor {
        description: "d".repeat(8 << 10),
        ..group("a")
    };
    let cases = [
        (
            "order",
            list(vec![
                summary(group("b"), 0, vec![]),
                summary(group("a"), 0, vec![]),
            ]),
        ),
        (
            "repeat",
            list(vec![
                summary(group("a"), 0, vec![]),
                summary(group("a"), 0, vec![]),
            ]),
        ),
        ("foreign", list(vec![summary(foreign, 0, vec![])])),
        ("member cap", list(vec![summary(group("a"), 257, vec![])])),
        ("count", list(vec![summary(group("a"), 0, vec![member])])),
        (
            "other member",
            list(vec![summary(
                group("a"),
                1,
                vec![party("work", "x", true, false)],
            )]),
        ),
        (
            "grant only",
            list(vec![summary(
                group("a"),
                1,
                vec![party("bbs", "x", false, true)],
            )]),
        ),
        ("not a group", list(vec![summary(agent, 0, vec![])])),
        ("descriptor", list(vec![summary(big, 0, vec![])])),
        ("too many", list(many)),
    ];
    for (name, r) in cases {
        assert!(check_result(&q, &r, false).is_err(), "{name}: accepted");
    }
}

/// A listing filtered to the requester's own namespace holds only groups
/// with a requester member.
#[test]
fn filtered_list() {
    let filtered = query(groups(Some("bbs"), b""));
    let member = party("bbs", "scout", true, false);
    check_result(
        &filtered,
        &list(vec![summary(group("a"), 1, vec![member])]),
        false,
    )
    .unwrap();
    let bare = list(vec![summary(group("a"), 1, vec![])]);
    assert!(check_result(&filtered, &bare, false).is_err());
    check_result(&query(groups(None, b"")), &bare, false).unwrap();
}

fn info(g: Option<mp::EntityDescriptor>, ps: Vec<mp::GroupParty>) -> mp::GroupResult {
    result(R::Info(mp::GroupInfo {
        group: g,
        parties: ps,
        ..Default::default()
    }))
}

#[test]
fn check_info() {
    let first = query(info_q(r#ref("hub", "ops"), b""));
    let later = query(info_q(r#ref("hub", "ops"), b"t"));
    let a = party("bbs", "scout", true, false);
    let b = party("hub", "will", false, true);
    check_result(
        &first,
        &info(Some(group("ops")), vec![a.clone(), b.clone()]),
        false,
    )
    .unwrap();
    check_result(&later, &info(None, vec![b.clone()]), false).unwrap();
    let open = |group| {
        result(R::Info(mp::GroupInfo {
            group,
            parties: vec![],
            open_thread_replies: true,
        }))
    };
    check_result(&first, &open(Some(group("ops"))), false).unwrap();
    assert!(
        check_result(&later, &open(None), false).is_err(),
        "open_thread_replies on a later page: accepted"
    );
    let human = mp::EntityDescriptor {
        kind: "human".into(),
        ..group("ops")
    };
    let cases = [
        ("no descriptor", &first, info(None, vec![a.clone()])),
        ("later descriptor", &later, info(Some(group("ops")), vec![])),
        ("other group", &first, info(Some(group("dev")), vec![])),
        ("not a group", &first, info(Some(human), vec![])),
        (
            "order",
            &first,
            info(Some(group("ops")), vec![b, a.clone()]),
        ),
        (
            "repeat",
            &first,
            info(Some(group("ops")), vec![a.clone(), a]),
        ),
        (
            "neither flag",
            &first,
            info(Some(group("ops")), vec![party("bbs", "x", false, false)]),
        ),
    ];
    for (name, q, r) in cases {
        assert!(check_result(q, &r, false).is_err(), "{name}: accepted");
    }
    let many = (0..201)
        .map(|i| party("bbs", &"p".repeat(i + 1), true, false))
        .collect();
    assert!(check_result(&later, &info(None, many), false).is_err());
}

fn record(mutate: impl FnOnce(&mut mp::GroupHistoryRecord)) -> mp::GroupHistoryRecord {
    let mut r = mp::GroupHistoryRecord {
        id: Some(mp::MessageRef {
            namespace: "hub".into(),
            message_id: "m1".into(),
        }),
        authored_at_unix_micros: NOW,
        original_sender: Some(mp::AddressRef {
            entity: Some(r#ref("bbs", "scout")),
            address_id: "native".into(),
            run_id: None,
        }),
        content_type: "text/plain; charset=utf-8".into(),
        body: b"hello".to_vec(),
        in_reply_to: Some(mp::MessageRef {
            namespace: "bbs".into(),
            message_id: "m0".into(),
        }),
        ..Default::default()
    };
    mutate(&mut r);
    r
}

fn m2(r: &mut mp::GroupHistoryRecord) {
    r.id.as_mut().unwrap().message_id = "m2".into();
}

fn history(rs: Vec<mp::GroupHistoryRecord>) -> mp::GroupResult {
    result(R::History(mp::GroupHistory { records: rs }))
}

#[test]
fn check_history() {
    let q = query(history_q(r#ref("hub", "ops"), 2));
    let big = record(|r| r.body = vec![0; 64 << 10]);
    check_result(&q, &history(vec![big.clone(), record(m2)]), false).unwrap();
    // A page of one record with the largest body always fits the cap.
    let a = mp::GroupAnswer {
        query_record_hash: vec![0; 32],
        namespace: "hub".into(),
        result: Some(history(vec![big])),
    };
    assert!(a.encoded_len() <= MAX_ANSWER_BYTES);
    // D133: a follow-up names its thread in the group asked about, and a
    // record whose thread the home couldn't read carries none.
    let threaded = |r: &mut mp::GroupHistoryRecord| {
        r.thread = Some(mp::ThreadRef {
            group: Some(r#ref("hub", "ops")),
            root: Some(mp::MessageRef {
                namespace: "hub".into(),
                message_id: "root".into(),
            }),
        })
    };
    check_result(&q, &history(vec![record(threaded)]), false).unwrap();
    check_result(
        &q,
        &history(vec![record(|r| r.thread_unknown = true)]),
        false,
    )
    .unwrap();
    let cases = [
        (
            "thread and unknown",
            history(vec![record(|r| {
                threaded(r);
                r.thread_unknown = true
            })]),
        ),
        (
            "thread without root",
            history(vec![record(|r| {
                threaded(r);
                r.thread.as_mut().unwrap().root = None
            })]),
        ),
        (
            "thread elsewhere",
            history(vec![record(|r| {
                threaded(r);
                r.thread.as_mut().unwrap().group = Some(r#ref("hub", "dev"))
            })]),
        ),
        (
            "threaded notice",
            history(vec![record(|r| {
                threaded(r);
                r.original_sender.as_mut().unwrap().entity = Some(r#ref("hub", "ops"))
            })]),
        ),
        (
            "own root",
            history(vec![record(|r| {
                threaded(r);
                r.thread.as_mut().unwrap().root.as_mut().unwrap().message_id = "m1".into()
            })]),
        ),
        ("repeat", history(vec![record(|_| ()), record(|_| ())])),
        (
            "page size",
            history(vec![
                record(|_| ()),
                record(m2),
                record(|r| r.id.as_mut().unwrap().message_id = "m3".into()),
            ]),
        ),
        ("no id", history(vec![record(|r| r.id = None)])),
        (
            "bad reply",
            history(vec![record(|r| {
                r.in_reply_to.as_mut().unwrap().message_id.clear()
            })]),
        ),
        (
            "no time",
            history(vec![record(|r| r.authored_at_unix_micros = 0)]),
        ),
        (
            "no sender",
            history(vec![record(|r| r.original_sender = None)]),
        ),
        (
            "bad sender",
            history(vec![record(|r| {
                r.original_sender.as_mut().unwrap().entity = None
            })]),
        ),
        (
            "no address",
            history(vec![record(|r| {
                r.original_sender.as_mut().unwrap().address_id.clear()
            })]),
        ),
        (
            "bad run",
            history(vec![record(|r| {
                r.original_sender.as_mut().unwrap().run_id = Some(String::new())
            })]),
        ),
        (
            "body",
            history(vec![record(|r| r.body = vec![0; (64 << 10) + 1])]),
        ),
        (
            "content type",
            history(vec![record(|r| r.content_type.clear())]),
        ),
        (
            "control type",
            history(vec![record(|r| r.content_type = "text/plain\n".into())]),
        ),
    ];
    for (name, r) in cases {
        assert!(check_result(&q, &r, false).is_err(), "{name}: accepted");
    }
}

/// A page with a `next_page_token` has at least one entry; a descriptor
/// alone is not an entry.
#[test]
fn empty_page_with_token() {
    let token = |mut r: mp::GroupResult| {
        r.next_page_token = b"t".to_vec();
        r
    };
    let groups_q = query(groups(None, b""));
    let first = query(info_q(r#ref("hub", "ops"), b""));
    let later = query(info_q(r#ref("hub", "ops"), b"t"));
    let hist = query(history_q(r#ref("hub", "ops"), 0));
    for (name, q, r) in [
        (
            "first info",
            &first,
            token(info(Some(group("ops")), vec![])),
        ),
        ("groups", &groups_q, token(list(vec![]))),
        ("later info", &later, token(info(None, vec![]))),
        ("history", &hist, token(history(vec![]))),
    ] {
        assert!(check_result(q, &r, false).is_err(), "{name}: accepted");
    }
    check_result(&groups_q, &list(vec![]), false).unwrap();
    check_result(&hist, &history(vec![]), false).unwrap();
    check_result(&first, &info(Some(group("ops")), vec![]), false).unwrap();
}

/// A notice's original sender is the group itself.
#[test]
fn notice_in_history() {
    let q = query(history_q(r#ref("hub", "ops"), 0));
    let notice = record(|r| {
        r.original_sender.as_mut().unwrap().entity = Some(r#ref("hub", "ops"));
        r.in_reply_to = None;
        r.body = b"scout@bbs joined".to_vec();
    });
    check_result(&q, &history(vec![notice, record(m2)]), false).unwrap();
}

/// The 256-member and 256-grant totals hold over a group's whole answer,
/// and the entries stay in order across pages.
#[test]
fn info_pages() {
    let page = |from: usize, to: usize, write: bool| mp::GroupInfo {
        group: None,
        parties: (from..to)
            .map(|i| party("bbs", &format!("p{i:04}"), !write, write))
            .collect(),
        ..Default::default()
    };
    let mut full = InfoPages::default();
    for p in [
        page(0, 200, false),
        page(200, 256, false),
        page(256, 456, true),
        page(456, 512, true),
    ] {
        full.add(&p).unwrap();
    }
    assert!(full.add(&page(512, 513, true)).is_err());
    let mut members = InfoPages::default();
    members.add(&page(0, 200, false)).unwrap();
    assert!(members.add(&page(200, 400, false)).is_err());
    let mut order = InfoPages::default();
    order.add(&page(10, 20, false)).unwrap();
    assert!(order.add(&page(19, 21, false)).is_err());
}
