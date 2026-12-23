use super::*;
use crate::service;

struct Board {
    conn: Connection,
    will: Caller,
    ada: Caller,
    mateo: Caller,
    zed: Caller,
}

fn human(conn: &mut Connection, name: &str) -> Caller {
    service::ensure_human(conn, proto::EnsureHumanRequest { name: name.into() }).unwrap();
    Caller {
        human: Some(name.into()),
        ..Default::default()
    }
}

fn agent(conn: &mut Connection, owner: &Caller, name: &str) -> Caller {
    let registered = service::register(
        conn,
        owner,
        proto::RegisterRequest {
            name: Some(name.into()),
            ..Default::default()
        },
    )
    .unwrap();
    Caller {
        token: Some(registered.token),
        ..Default::default()
    }
}

/// `will` owns Mateo and Zed; `ada` owns no one.
fn board() -> Board {
    let mut conn = Connection::open_in_memory().unwrap();
    db::migrate(&mut conn).unwrap();
    let will = human(&mut conn, "will");
    let ada = human(&mut conn, "ada");
    let mateo = agent(&mut conn, &will, "Mateo");
    let zed = agent(&mut conn, &will, "Zed");
    Board {
        conn,
        will,
        ada,
        mateo,
        zed,
    }
}

fn open(agent: &str, body: &str, key: &str) -> proto::SendThreadRequest {
    proto::SendThreadRequest {
        agent: Some(agent.into()),
        body: body.into(),
        request_key: key.into(),
        ..Default::default()
    }
}

fn follow(thread: i64, body: &str, key: &str) -> proto::SendThreadRequest {
    proto::SendThreadRequest {
        thread_id: Some(thread),
        body: body.into(),
        request_key: key.into(),
        ..Default::default()
    }
}

fn reply(thread: i64, body: &str, informational: bool, key: &str) -> proto::PutBlockerRequest {
    proto::PutBlockerRequest {
        thread_id: Some(thread),
        body: body.into(),
        informational,
        request_key: key.into(),
        ..Default::default()
    }
}

impl Board {
    fn send(&mut self, req: proto::SendThreadRequest) -> Result<proto::SendThreadResponse> {
        send_thread(&mut self.conn, &self.will, req)
    }
    fn put(&mut self, req: proto::PutBlockerRequest) -> Result<proto::Blocker> {
        Ok(service::put_blocker(&mut self.conn, &self.mateo, req)?
            .blocker
            .unwrap())
    }
    fn thread(&mut self, id: i64) -> proto::Thread {
        get_thread(&mut self.conn, &self.will, proto::GetThreadRequest { id }).unwrap()
    }
    fn waiting(&mut self) -> Vec<i64> {
        list_threads(&mut self.conn, &self.will, Default::default())
            .unwrap()
            .threads
            .into_iter()
            .map(|t| t.id)
            .collect()
    }
    fn open_blockers(&mut self) -> u64 {
        let req = proto::ListBlockersRequest {
            mine: true,
            ..Default::default()
        };
        service::list_blockers(&mut self.conn, &self.will, req)
            .unwrap()
            .active_count
    }
    fn read(&mut self, id: i64) -> Result<proto::Blocker> {
        read_blocker(&mut self.conn, &self.will, proto::ReadBlockerRequest { id })
    }
    fn messages(&self) -> i64 {
        self.conn
            .query_row("SELECT count(*) FROM messages", [], |r| r.get(0))
            .unwrap()
    }
    fn revision(&mut self) -> u64 {
        service::agent_summary(&mut self.conn, &self.will, Default::default())
            .unwrap()
            .blockers_revision
            .unwrap()
    }
}

fn bodies(messages: &[proto::ThreadMessage]) -> Vec<&str> {
    messages.iter().map(|m| m.body.as_str()).collect()
}

#[test]
fn a_thread_waits_for_the_agent_then_for_its_owner_and_goes_on_after_closing() {
    let mut b = board();
    let sent = b.send(open("Mateo", "Why is it slow?", "k1")).unwrap();
    let id = sent.thread_id;
    // The agent gets an ordinary message that names the thread.
    let mail = service::read(&mut b.conn, &b.mateo.clone(), Default::default())
        .unwrap()
        .messages;
    assert_eq!(mail.len(), 1);
    assert_eq!(
        (mail[0].id, mail[0].thread_id, mail[0].body.as_str()),
        (sent.message_id, Some(id), "Why is it slow?")
    );
    b.send(follow(id, "On the feed page.", "k2")).unwrap();
    let t = b.thread(id);
    assert!(t.waiting && t.current.is_none());
    assert_eq!(bodies(&t.opening), ["Why is it slow?", "On the feed page."]);
    // Only the agent's reply counts as something open for the owner.
    assert_eq!((b.waiting(), b.open_blockers()), (vec![id], 0));

    let first = b.put(reply(id, "Looking into it.", true, "r1")).unwrap();
    assert!(first.informational && !first.waiting && first.replaces.is_none());
    assert_eq!(first.thread_id, Some(id));
    assert_eq!((b.waiting(), b.open_blockers()), (vec![], 1));
    // Reading it closes it, once.
    let read = b.read(first.id).unwrap();
    assert_eq!(read.status(), proto::BlockerStatus::BlockerRead);
    assert_eq!(b.read(first.id).unwrap(), read);
    assert_eq!((b.waiting(), b.open_blockers()), (vec![], 0));

    // A follow-up after closing sits between the replies it came between.
    b.send(follow(id, "Any news?", "k3")).unwrap();
    assert_eq!(b.waiting(), [id]);
    let question = b.put(reply(id, "Add an index?", false, "r2")).unwrap();
    assert_eq!(question.replaces, Some(first.id));
    assert_eq!(question.root_id, first.id);
    assert_eq!(b.waiting(), [0; 0]);
    let history = service::get_blocker(
        &mut b.conn,
        &b.will.clone(),
        proto::GetBlockerRequest {
            id: question.id,
            ..Default::default()
        },
    )
    .unwrap()
    .history;
    let shown: Vec<_> = history
        .iter()
        .map(|v| (v.body.as_str(), bodies(&v.follow_ups), v.status()))
        .collect();
    assert_eq!(
        shown,
        [
            ("Add an index?", vec![], proto::BlockerStatus::BlockerOpen),
            (
                "Looking into it.",
                vec!["Any news?"],
                proto::BlockerStatus::BlockerRead
            ),
        ]
    );
    // A question is answered, not written past.
    let before = b.messages();
    let err = b.send(follow(id, "Yes", "k4")).unwrap_err().to_string();
    assert!(err.contains("needs your answer"), "{err}");
    let err = b.read(question.id).unwrap_err().to_string();
    assert!(err.contains("needs an answer"), "{err}");
    assert_eq!(b.messages(), before);
}

#[test]
fn writing_reads_an_open_informational_reply() {
    let mut b = board();
    let id = b.send(open("Mateo", "q", "k1")).unwrap().thread_id;
    let info = b.put(reply(id, "a", true, "r1")).unwrap();
    b.send(follow(id, "and?", "k2")).unwrap();
    let current = b.thread(id).current.unwrap();
    assert_eq!(current.id, info.id);
    assert_eq!(current.status(), proto::BlockerStatus::BlockerRead);
    assert!(current.waiting);
}

#[test]
fn a_blocker_the_agent_started_gets_one_thread_when_first_written_in() {
    let mut b = board();
    let ask = proto::PutBlockerRequest {
        body: "Ship it?".into(),
        request_key: "r1".into(),
        ..Default::default()
    };
    let asked = b.put(ask.clone()).unwrap();
    assert_eq!(asked.thread_id, None);
    service::cancel_blocker(
        &mut b.conn,
        &b.will.clone(),
        proto::CancelBlockerRequest {
            id: asked.id,
            request_key: "c1".into(),
        },
    )
    .unwrap();
    let on = |body: &str, key: &str| proto::SendThreadRequest {
        blocker_id: Some(asked.id),
        body: body.into(),
        request_key: key.into(),
        ..Default::default()
    };
    let first = b.send(on("Not yet, but why?", "k1")).unwrap();
    let second = b.send(on("Hello?", "k2")).unwrap();
    assert_eq!(first.thread_id, second.thread_id);
    let t = b.thread(first.thread_id);
    assert!(t.waiting && t.opening.is_empty());
    let current = t.current.unwrap();
    assert_eq!(bodies(&current.follow_ups), ["Not yet, but why?", "Hello?"]);
    assert_eq!(current.status(), proto::BlockerStatus::BlockerCancelled);
    // `replaces` continues the thread too, and the first put still replays.
    let next = b
        .put(proto::PutBlockerRequest {
            body: "Because.".into(),
            replaces: Some(asked.id),
            request_key: "r2".into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(next.thread_id, Some(first.thread_id));
    assert_eq!(b.waiting(), [0; 0]);
    assert_eq!(b.put(ask).unwrap().id, asked.id);
}

#[test]
fn only_the_owner_writes_and_only_the_agent_replies() {
    let mut b = board();
    let (ada, mateo, zed) = (b.ada.clone(), b.mateo.clone(), b.zed.clone());
    for who in [&ada, &mateo] {
        assert!(send_thread(&mut b.conn, who, open("Zed", "hi", "k")).is_err());
    }
    let id = b.send(open("Mateo", "q", "k1")).unwrap().thread_id;
    let before = b.messages();
    assert!(send_thread(&mut b.conn, &ada, follow(id, "me too", "k")).is_err());
    assert!(service::put_blocker(&mut b.conn, &zed, reply(id, "x", true, "z")).is_err());
    let dismiss = proto::DismissThreadRequest { id };
    assert!(dismiss_thread(&mut b.conn, &ada, dismiss).is_err());
    assert!(dismiss_thread(&mut b.conn, &mateo, dismiss).is_err());
    let info = b.put(reply(id, "a", true, "r1")).unwrap();
    for who in [&ada, &mateo] {
        assert!(read_blocker(&mut b.conn, who, proto::ReadBlockerRequest { id: info.id }).is_err());
    }
    assert_eq!(b.messages(), before);
    // Lists hold the caller's own only.
    b.send(follow(id, "more", "k2")).unwrap();
    for (who, n) in [(&ada, 0), (&zed, 0), (&mateo, 1)] {
        let list = list_threads(&mut b.conn, who, Default::default()).unwrap();
        assert_eq!(list.threads.len(), n);
    }
}

#[test]
fn retries_change_nothing_and_a_key_is_for_one_request() {
    let mut b = board();
    let first = b.send(open("Mateo", "q", "k1")).unwrap();
    let again = b.send(open("Mateo", "q", "k1")).unwrap();
    assert!(again.replayed && !first.replayed);
    assert_eq!(
        (again.thread_id, again.message_id, b.messages()),
        (first.thread_id, first.message_id, 1)
    );
    assert!(b.send(open("Mateo", "other", "k1")).is_err());
    let id = first.thread_id;
    let put = b.put(reply(id, "a", true, "r1")).unwrap();
    // Also once the thread has moved on.
    b.send(follow(id, "more", "k2")).unwrap();
    b.put(reply(id, "b", false, "r2")).unwrap();
    assert_eq!(b.put(reply(id, "a", true, "r1")).unwrap().id, put.id);
    assert!(b.put(reply(id, "a", false, "r1")).is_err());
    let other = b.send(open("Mateo", "q", "k3")).unwrap().thread_id;
    assert!(b.put(reply(other, "a", true, "r1")).is_err());
}

#[test]
fn dismissing_stops_the_wait_until_something_new_is_written() {
    let mut b = board();
    let id = b.send(open("Mateo", "q", "k1")).unwrap().thread_id;
    let will = b.will.clone();
    let t = dismiss_thread(&mut b.conn, &will, proto::DismissThreadRequest { id }).unwrap();
    assert!(!t.waiting);
    assert_eq!(b.waiting(), [0; 0]);
    b.send(follow(id, "still there?", "k2")).unwrap();
    assert_eq!(b.waiting(), [id]);
    b.put(reply(id, "yes", true, "r1")).unwrap();
    b.send(follow(id, "ok", "k3")).unwrap();
    assert_eq!(b.waiting(), [id]);
    dismiss_thread(&mut b.conn, &will, proto::DismissThreadRequest { id }).unwrap();
    assert_eq!(b.waiting(), [0; 0]);
    assert!(!b.thread(id).current.unwrap().waiting);
}

#[test]
fn every_change_grows_the_revision() {
    let mut b = board();
    let mut last = b.revision();
    let mut grew = |b: &mut Board| {
        let now = b.revision();
        assert!(now > last, "{now} > {last}");
        last = now;
    };
    let id = b.send(open("Mateo", "q", "k1")).unwrap().thread_id;
    grew(&mut b);
    let will = b.will.clone();
    dismiss_thread(&mut b.conn, &will, proto::DismissThreadRequest { id }).unwrap();
    grew(&mut b);
    let info = b.put(reply(id, "a", true, "r1")).unwrap();
    grew(&mut b);
    b.read(info.id).unwrap();
    grew(&mut b);
}

#[test]
fn replies_are_bounded_and_information_offers_no_choices() {
    let mut b = board();
    let id = b.send(open("Mateo", "q", "k1")).unwrap().thread_id;
    let long = "x".repeat(8192);
    assert!(b.put(reply(id, &(long.clone() + "x"), true, "r1")).is_err());
    let plain = proto::PutBlockerRequest {
        plain_text: true,
        ..reply(id, &long, true, "r1")
    };
    assert!(b.put(plain).unwrap().plain_text);
    let refused = [
        proto::PutBlockerRequest {
            choices: Some(Default::default()),
            ..reply(id, "a", true, "r2")
        },
        proto::PutBlockerRequest {
            replaces: Some(1),
            ..reply(id, "a", true, "r2")
        },
        proto::PutBlockerRequest {
            plain_text: true,
            ..reply(id, "a", false, "r2")
        },
        // Without a thread the shorter limit still holds.
        proto::PutBlockerRequest {
            thread_id: None,
            ..reply(id, &long, true, "r2")
        },
    ];
    for req in refused {
        assert!(b.put(req.clone()).is_err(), "{req:?}");
    }
    // One of an agent, a thread and a blocker is named.
    assert!(b.send(proto::SendThreadRequest::default()).is_err());
    let both = proto::SendThreadRequest {
        agent: Some("Mateo".into()),
        ..follow(id, "x", "k2")
    };
    assert!(b.send(both).is_err());
}
