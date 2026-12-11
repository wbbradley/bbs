//! Keyed sends (send-request-key.v1).

use rusqlite::Connection;

use super::*;
use crate::service;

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

fn board() -> (Connection, Caller, Caller, Caller) {
    let mut conn = Connection::open_in_memory().unwrap();
    db::migrate(&mut conn).unwrap();
    let will = human(&mut conn, "will");
    let bot = agent(&mut conn, &will, "Bot");
    let frank = agent(&mut conn, &will, "Frank");
    (conn, will, bot, frank)
}

fn keyed(to: &str, body: &str, key: &str) -> proto::SendRequest {
    proto::SendRequest {
        to: to.into(),
        body: body.into(),
        request_key: Some(key.into()),
        ..Default::default()
    }
}

fn inbox(conn: &mut Connection, who: &Caller) -> Vec<String> {
    service::read(conn, who, proto::ReadRequest::default())
        .unwrap()
        .messages
        .into_iter()
        .map(|m| m.body)
        .collect()
}

#[test]
fn a_retry_with_the_same_key_returns_the_first_send_and_sends_nothing() {
    let (mut conn, _, bot, frank) = board();
    let first = send(&mut conn, &bot, keyed("Frank", "review posted", "notice-1")).unwrap();
    assert!(!first.replayed);
    let again = send(&mut conn, &bot, keyed("Frank", "review posted", "notice-1")).unwrap();
    assert!(again.replayed);
    assert_eq!(again.id, first.id);
    assert_eq!(again.to, first.to);
    assert_eq!(inbox(&mut conn, &frank), ["review posted"]);
    // Without a key, the same body is an ordinary second send.
    send(
        &mut conn,
        &bot,
        proto::SendRequest {
            to: "Frank".into(),
            body: "review posted".into(),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(inbox(&mut conn, &frank), ["review posted"]);
}

#[test]
fn a_key_reused_for_a_different_send_is_refused() {
    let (mut conn, _, bot, frank) = board();
    send(&mut conn, &bot, keyed("Frank", "one", "k")).unwrap();
    let err = send(&mut conn, &bot, keyed("Frank", "two", "k")).unwrap_err();
    assert!(format!("{err:#}").contains("different send"), "{err:#}");
    let err = send(&mut conn, &bot, keyed("Bot", "one", "k")).unwrap_err();
    assert!(format!("{err:#}").contains("different send"), "{err:#}");
    assert_eq!(inbox(&mut conn, &frank), ["one"]);
}

#[test]
fn keys_belong_to_their_sender_and_broadcasts_replay_too() {
    let (mut conn, will, bot, frank) = board();
    // Another sender's same key is its own send.
    send(&mut conn, &bot, keyed("Frank", "from bot", "k")).unwrap();
    let theirs = send(&mut conn, &will, keyed("Frank", "from will", "k")).unwrap();
    assert!(!theirs.replayed);
    assert_eq!(inbox(&mut conn, &frank), ["from bot", "from will"]);
    // A broadcast's response, recipients included, replays as it was.
    group_register(
        &mut conn,
        &will,
        proto::GroupRegisterRequest {
            group: "core".into(),
            ..Default::default()
        },
    )
    .unwrap();
    group_add(
        &mut conn,
        &will,
        proto::GroupAddRequest {
            group: "core".into(),
            agents: vec!["Bot".into(), "Frank".into()],
        },
    )
    .unwrap();
    set_group_writer(
        &mut conn,
        &will,
        proto::SetGroupWriterRequest {
            group: "core".into(),
            agent: "Bot".into(),
            grant: true,
        },
    )
    .unwrap();
    inbox(&mut conn, &frank);
    let first = send(&mut conn, &bot, keyed("@core", "all hands", "b")).unwrap();
    let again = send(&mut conn, &bot, keyed("@core", "all hands", "b")).unwrap();
    assert!(again.replayed);
    assert_eq!(again.recipients, first.recipients);
    assert_eq!(
        inbox(&mut conn, &frank)
            .iter()
            .filter(|b| b.contains("all hands"))
            .count(),
        1
    );
}

#[test]
fn a_failed_send_keeps_no_key_and_keys_expire() {
    let (mut conn, _, bot, frank) = board();
    assert!(send(&mut conn, &bot, keyed("Nobody", "x", "k")).is_err());
    // The key was not used up by the failure.
    send(&mut conn, &bot, keyed("Frank", "x", "k")).unwrap();
    for bad in ["", "has space", &"x".repeat(129)] {
        assert!(
            send(&mut conn, &bot, keyed("Frank", "y", bad)).is_err(),
            "{bad:?}"
        );
    }
    // A key older than SEND_KEY_DAYS is forgotten: the same request sends again.
    conn.execute(
        "UPDATE send_keys SET created_at = '2000-01-01T00:00:00.000000Z'",
        [],
    )
    .unwrap();
    let again = send(&mut conn, &bot, keyed("Frank", "x", "k")).unwrap();
    assert!(!again.replayed);
    assert_eq!(inbox(&mut conn, &frank), ["x", "x"]);
}
