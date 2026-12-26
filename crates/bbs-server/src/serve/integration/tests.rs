//! An in-process fake adapter drives the integration stream end to end over
//! a real gRPC connection to a board in a temporary directory.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::MutexGuard;

use chrono::Utc;
use prost::Message as _;
use rusqlite::Connection;
use tokio::time::timeout;
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::{Channel, Endpoint};

use super::super::{Policy, TimerLimits};
use super::*;
use crate::service::{self, Caller};
use crate::{db, proto};
use bbs_core::hub_proto::msgproto_v1 as mp;
use pb::integration_client::IntegrationClient;
use proto::bbs_server::Bbs as _;

const WAIT: Duration = Duration::from_secs(5);
const QUIET: Duration = Duration::from_millis(300);

struct Rig {
    _dir: tempfile::TempDir,
    state: Arc<State>,
    addr: SocketAddr,
    /// The integration `hub`'s credential.
    token: String,
    /// Agent `scout`, owned by human `will`: entity `will/scout`.
    agent: String,
    /// Bumped by every commit on the server's connection.
    commits: watch::Sender<u64>,
}

fn human() -> Caller {
    Caller {
        human: Some("will".into()),
        ..Default::default()
    }
}

impl Rig {
    async fn new() -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bbs.db");
        // As the server opens it: WAL, foreign keys on.
        let mut conn = db::open(&path).unwrap();
        db::migrate(&mut conn).unwrap();
        service::ensure_human(
            &mut conn,
            proto::EnsureHumanRequest {
                name: "will".into(),
            },
        )
        .unwrap();
        let agent = service::register(
            &mut conn,
            &human(),
            proto::RegisterRequest {
                name: Some("scout".into()),
                ..Default::default()
            },
        )
        .unwrap()
        .token;
        let token = integration::admin_add(&mut conn, "hub").unwrap();
        // The stream records its handoffs in the background: a commit is
        // when a wait on the board re-checks.
        let commits = watch::Sender::new(0);
        let bump = commits.clone();
        conn.commit_hook(Some(move || {
            bump.send_modify(|n| *n += 1);
            false
        }))
        .unwrap();
        let state = Arc::new(State {
            conn: std::sync::Mutex::new(conn),
            reader: std::sync::Mutex::new(None),
            notify: watch::Sender::new(0),
            activity: watch::Sender::new(0),
            waiters: std::sync::Mutex::new(HashSet::new()),
            mail: Default::default(),
            credentials: Default::default(),
            shutdown: watch::Sender::new(false),
            require_human_token: false,
            protocol: Policy::default(),
            auth_failures: std::sync::Mutex::new(HashMap::new()),
            timer_limits: TimerLimits::default(),
            clock: Arc::new(Utc::now),
            integrations: Default::default(),
            origins: Default::default(),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tonic::transport::Server::builder()
            .max_concurrent_streams(Some(MAX_STREAMS_PER_CONNECTION))
            .add_service(service(state.clone(), Some(&path)).unwrap())
            .serve_with_incoming_shutdown(
                tokio_stream::wrappers::TcpListenerStream::new(listener),
                {
                    let state = state.clone();
                    async move { state.stopping().await }
                },
            );
        tokio::spawn(server);
        Rig {
            _dir: dir,
            state,
            addr,
            token,
            agent,
            commits,
        }
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.state.conn.lock().unwrap()
    }

    /// Turn publication on or off, as `bbs admin` would, and wake streams
    /// rather than wait for their recheck.
    fn publish(&self, on: bool) {
        integration::admin_publish(&mut self.conn(), "hub", on).unwrap();
        self.state.changed();
    }

    /// Send as agent `scout`.
    fn send(&self, to: &str, body: &str) -> anyhow::Result<proto::SendResponse> {
        let out = service::send(
            &mut self.conn(),
            &Caller {
                token: Some(self.agent.clone()),
                ..Default::default()
            },
            proto::SendRequest {
                cc: Vec::new(),
                to: to.into(),
                body: body.into(),
                control: None,
                reply_to: None,
                not_to_owner: false,
                mailbox: None,
                new_mailbox: false,
                request_key: None,
            },
        );
        self.state.changed();
        out
    }

    fn outbox(&self, message: i64) -> (String, Option<String>) {
        db::integration::outbox_state(&self.conn(), message)
            .unwrap()
            .unwrap()
    }

    /// Wait up to `within` for `done` to hold, checking it now and after
    /// each commit; whether it did.
    async fn until(&self, within: Duration, mut done: impl FnMut() -> bool) -> bool {
        let mut commits = self.commits.subscribe();
        timeout(within, async {
            loop {
                commits.borrow_and_update();
                if done() {
                    return;
                }
                commits.changed().await.unwrap();
            }
        })
        .await
        .is_ok()
    }

    /// Wait for message `message`'s handoff to reach `state`: the stream
    /// records a send once the transport takes the frame.
    async fn settle(&self, message: i64, state: &str) {
        self.until(WAIT, || self.outbox(message).0 == state).await;
        assert_eq!(self.outbox(message).0, state);
    }

    /// Handoffs by state.
    fn states(&self) -> HashMap<String, i64> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare("SELECT state, count(*) FROM integration_outbox GROUP BY state")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn count(&self, sql: &str) -> i64 {
        self.conn().query_row(sql, [], |r| r.get(0)).unwrap()
    }

    /// Wait until no handoff is left attempted (the stream records its
    /// claims in the background), then count them by state.
    async fn settled(&self) -> HashMap<String, i64> {
        let settled = self
            .until(WAIT, || !self.states().contains_key("attempted"))
            .await;
        assert!(settled, "handoffs left attempted: {:?}", self.states());
        self.states()
    }

    /// Resolves once `hub`'s open stream has ended and let go of its link.
    fn link_gone(&self) -> impl Future<Output = ()> + use<> {
        let mut link = self.state.integrations.lock().unwrap()["hub"]
            .superseded
            .subscribe();
        async move {
            let gone = timeout(WAIT * 3, link.changed()).await;
            assert!(
                matches!(gone, Ok(Err(_))),
                "the stream still holds its link"
            );
        }
    }

    /// Queue `n` remote sends of `size`-byte bodies to `id:ada@hub`.
    fn backlog(&self, n: usize, size: usize) {
        for i in 0..n {
            let body = format!("{i:05}{}", "x".repeat(size - 5));
            self.send("id:ada@hub", &body).unwrap();
        }
    }

    /// Read as agent `scout`.
    fn read(&self) -> Vec<proto::Message> {
        service::read(
            &mut self.conn(),
            &Caller {
                token: Some(self.agent.clone()),
                ..Default::default()
            },
            proto::ReadRequest::default(),
        )
        .unwrap()
        .messages
    }

    async fn connect_with(&self, token: &str, hello: pb::AdapterHello) -> Result<Adapter, Status> {
        self.connect_on(
            Channel::from_shared(format!("http://{}", self.addr)).unwrap(),
            token,
            hello,
        )
        .await
    }

    async fn connect_on(
        &self,
        endpoint: Endpoint,
        token: &str,
        hello: pb::AdapterHello,
    ) -> Result<Adapter, Status> {
        let channel = endpoint.connect().await.unwrap();
        let mut client = IntegrationClient::new(channel)
            .max_decoding_message_size(8 << 20)
            .max_encoding_message_size(8 << 20);
        let (tx, rx) = mpsc::channel(16);
        tx.send(pb::AdapterFrame {
            payload: Some(In::Hello(hello)),
        })
        .await
        .unwrap();
        let mut req = Request::new(ReceiverStream::new(rx));
        if !token.is_empty() {
            req.metadata_mut()
                .insert(TOKEN_METADATA, token.parse().unwrap());
        }
        let rx = client.connect(req).await?.into_inner();
        Ok(Adapter { tx, rx })
    }

    /// Connect as `hub`, and take BBS's hello and first catalog.
    async fn connect(&self) -> (Adapter, pb::PublishedCatalog) {
        self.connect_as(&self.token, "hub").await
    }

    /// Connect as integration `id`, and take BBS's hello and first catalog.
    async fn connect_as(&self, token: &str, id: &str) -> (Adapter, pb::PublishedCatalog) {
        let adapter = self.connect_with(token, hello(id)).await.unwrap();
        Self::greeted(adapter, id).await
    }

    async fn greeted(mut adapter: Adapter, id: &str) -> (Adapter, pb::PublishedCatalog) {
        let Out::Hello(hello) = adapter.next().await.unwrap() else {
            panic!("expected hello");
        };
        assert_eq!(hello.integration_id, id);
        assert_eq!(hello.protocol_major, 1);
        assert_eq!(hello.namespace, "bbs");
        assert_eq!(
            hello.capabilities,
            ["find.v1", "namespaces.v1", "group-read.v1", "cc.v1"]
        );
        let Out::Published(catalog) = adapter.next().await.unwrap() else {
            panic!("expected the catalog");
        };
        (adapter, catalog)
    }
}

fn hello(id: &str) -> pb::AdapterHello {
    pb::AdapterHello {
        integration_id: id.into(),
        protocol_major: 1,
        build: "fake-adapter".into(),
        capabilities: Vec::new(),
    }
}

struct Adapter {
    tx: mpsc::Sender<pb::AdapterFrame>,
    rx: Streaming<pb::BbsFrame>,
}

impl Adapter {
    async fn next(&mut self) -> Result<Out, Status> {
        let frame = timeout(WAIT, self.rx.message())
            .await
            .expect("a frame within five seconds")?
            .expect("the stream is open");
        Ok(frame.payload.unwrap())
    }

    /// Nothing arrives for a while.
    async fn quiet(&mut self) {
        if let Ok(frame) = timeout(QUIET, self.rx.message()).await {
            panic!("unexpected frame: {frame:?}");
        }
    }

    async fn send(&self, payload: In) {
        self.tx
            .send(pb::AdapterFrame {
                payload: Some(payload),
            })
            .await
            .unwrap();
    }

    async fn offer(&mut self, handoff: &str, bytes: Vec<u8>) -> pb::HandoffResult {
        self.offer_to(handoff, "", bytes).await
    }

    /// Offer a copy for `destination` (D138; empty is the recipient's
    /// namespace).
    async fn offer_to(
        &mut self,
        handoff: &str,
        destination: &str,
        bytes: Vec<u8>,
    ) -> pb::HandoffResult {
        self.send(In::Incoming(pb::MessageOffer {
            destination: destination.into(),
            handoff_id: handoff.into(),
            message: Some(mp::EncodedMessage {
                format_major: 1,
                message_bytes: bytes,
            }),
        }))
        .await;
        match self.next().await.unwrap() {
            Out::IncomingResult(result) => {
                assert_eq!(result.handoff_id, handoff);
                result
            }
            other => panic!("expected an incoming result, got {other:?}"),
        }
    }

    async fn outgoing(&mut self) -> (pb::MessageOffer, mp::Message) {
        match self.next().await.unwrap() {
            Out::Outgoing(offer) => {
                let bytes = &offer.message.as_ref().unwrap().message_bytes;
                let message = mp::Message::decode(bytes.as_slice()).unwrap();
                (offer, message)
            }
            other => panic!("expected an outgoing offer, got {other:?}"),
        }
    }
}

fn address(namespace: &str, entity: &str) -> Option<mp::AddressRef> {
    Some(mp::AddressRef {
        entity: Some(mp::EntityRef {
            namespace: namespace.into(),
            entity_id: entity.into(),
        }),
        address_id: "native".into(),
        run_id: None,
    })
}

/// A message from `hub`'s `from` to this board's `to`.
fn message(id: &str, from: &str, to: &str, body: &str) -> mp::Message {
    let now = Utc::now().timestamp_micros();
    mp::Message {
        id: Some(mp::MessageRef {
            namespace: "hub".into(),
            message_id: id.into(),
        }),
        sender: address("hub", from),
        recipient: address("bbs", to),
        authored_at_unix_micros: now,
        expires_at_unix_micros: Some(now + 86_400_000_000),
        content_type: integration::CONTENT_TYPE.into(),
        body: body.as_bytes().to_vec(),
        kind: mp::MessageKind::Application as i32,
        ..Default::default()
    }
}

fn rejected(result: &pb::HandoffResult, reason: &str) {
    assert_eq!(
        result.disposition,
        pb::HandoffDisposition::Rejected as i32,
        "{result:?}"
    );
    assert_eq!(result.reason, reason, "{result:?}");
}

fn received(result: &pb::HandoffResult) {
    assert_eq!(
        result.disposition,
        pb::HandoffDisposition::Received as i32,
        "{result:?}"
    );
}

fn entity_ids(catalog: &pb::PublishedCatalog) -> Vec<String> {
    catalog
        .entities
        .iter()
        .map(|e| e.entity.as_ref().unwrap().entity_id.clone())
        .collect()
}

#[tokio::test]
async fn refuses_bad_credentials_and_hellos() {
    let mut rig = Rig::new().await;
    for token in ["", "not-a-credential", rig.agent.as_str()] {
        let err = rig.connect_with(token, hello("hub")).await.err().unwrap();
        assert_eq!(err.code(), tonic::Code::Unauthenticated, "{token}: {err:?}");
    }
    let err = rig
        .connect_with(&rig.token, hello("other"))
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), tonic::Code::PermissionDenied, "{err:?}");
    let mut future = hello("hub");
    future.protocol_major = 2;
    let err = rig.connect_with(&rig.token, future).await.err().unwrap();
    assert_eq!(err.code(), tonic::Code::FailedPrecondition, "{err:?}");
    assert!(err.message().contains("unsupported_protocol"), "{err:?}");

    // Revoking ends an open stream at its next recheck, and refuses new ones.
    let (mut adapter, _) = rig.connect().await;
    assert!(integration::admin_revoke(&mut rig.conn(), "hub").unwrap());
    let err = timeout(Duration::from_secs(8), adapter.rx.message())
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::Unauthenticated, "{err:?}");
    let err = rig
        .connect_with(&rig.token, hello("hub"))
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), tonic::Code::Unauthenticated);
    // A rotated credential works again.
    let rotated = integration::admin_rotate(&mut rig.conn(), "hub").unwrap();
    rig.token = rotated;
    rig.connect().await;
}

#[tokio::test]
async fn publication_off_advertises_nothing_and_refuses_sends() {
    let rig = Rig::new().await;
    let (mut adapter, catalog) = rig.connect().await;
    assert!(catalog.entities.is_empty());
    assert!(catalog.revision >= 1);

    let err = rig.send("id:ada@hub", "hello").unwrap_err();
    assert!(err.to_string().contains("remote sends are off"), "{err:#}");
    // The refusal wrote nothing.
    assert_eq!(
        rig.count("SELECT count(*) FROM entities WHERE namespace = 'hub'"),
        0
    );
    assert_eq!(rig.count("SELECT count(*) FROM messages"), 0);
    let result = adapter
        .offer(
            "h1",
            message("m1", "bob", "will/scout", "hi").encode_to_vec(),
        )
        .await;
    rejected(&result, "recipient_unknown");
    adapter
        .send(In::LocalDirectoryQuery(mp::DirectoryQuery {
            query_id: "q1".into(),
            namespace: "bbs".into(),
            ..Default::default()
        }))
        .await;
    let Out::LocalDirectoryResult(result) = adapter.next().await.unwrap() else {
        panic!("expected a directory result");
    };
    assert_eq!(result.query_id, "q1");
    assert!(result.entities.is_empty() && result.error_code.is_empty());
    adapter.quiet().await;
}

#[tokio::test]
async fn publication_on_advertises_humans_and_agents_with_revisions() {
    let rig = Rig::new().await;
    let (mut adapter, off) = rig.connect().await;
    rig.publish(true);
    let Out::Published(on) = adapter.next().await.unwrap() else {
        panic!("expected a new catalog");
    };
    assert_eq!(on.revision, off.revision + 1);
    assert_eq!(entity_ids(&on), ["will", "will/scout"]);
    let scout = &on.entities[1];
    assert_eq!(scout.kind, "agent");
    assert_eq!(scout.display_name, "scout");
    let native = &scout.addresses[0];
    assert_eq!(native.address.as_ref().unwrap().address_id, "native");
    assert_eq!(native.content_types, [integration::CONTENT_TYPE]);
    assert!(native.is_default);
    // Groups are not published.
    service::group_register(
        &mut rig.conn(),
        &human(),
        proto::GroupRegisterRequest {
            group: "team".into(),
            ..Default::default()
        },
    )
    .unwrap();
    rig.state.changed();
    adapter.quiet().await;

    // A reconnect repeats the snapshot under its revision.
    let (mut again, repeat) = rig.connect().await;
    assert_eq!(repeat, on);

    // A new agent, then a retirement, each publish a newer snapshot.
    service::register(
        &mut rig.conn(),
        &human(),
        proto::RegisterRequest {
            name: Some("ranger".into()),
            ..Default::default()
        },
    )
    .unwrap();
    rig.state.changed();
    let Out::Published(added) = again.next().await.unwrap() else {
        panic!("expected a new catalog");
    };
    assert_eq!(added.revision, on.revision + 1);
    assert_eq!(entity_ids(&added), ["will", "will/ranger", "will/scout"]);
    service::retire_agent(
        &mut rig.conn(),
        &human(),
        proto::RetireRequest {
            agent: "ranger".into(),
        },
    )
    .unwrap();
    rig.state.changed();
    let Out::Published(retired) = again.next().await.unwrap() else {
        panic!("expected a new catalog");
    };
    assert_eq!(retired.revision, added.revision + 1);
    assert_eq!(entity_ids(&retired), ["will", "will/scout"]);

    // Off again: an empty, newer snapshot withdraws publication.
    rig.publish(false);
    let Out::Published(withdrawn) = again.next().await.unwrap() else {
        panic!("expected a new catalog");
    };
    assert_eq!(withdrawn.revision, retired.revision + 1);
    assert!(withdrawn.entities.is_empty());
}

#[tokio::test]
async fn outbound_sends_are_claimed_once_and_record_results() {
    let rig = Rig::new().await;
    rig.publish(true);
    // Queued while no adapter is connected.
    let first = rig.send("id:ada@hub", "first").unwrap();
    assert_eq!(first.to, "id:ada@hub");
    let first = first.id.unwrap();
    assert_eq!(rig.outbox(first).0, "pending");
    let second = rig.send("id:bob@hub:slack#r1", "second").unwrap();
    assert_eq!(second.to, "id:bob@hub:slack#r1");
    let second = second.id.unwrap();

    let (mut adapter, _) = rig.connect().await;
    let (offer1, m1) = adapter.outgoing().await;
    let (offer2, m2) = adapter.outgoing().await;
    assert_eq!(m1.sender, address("bbs", "will/scout"));
    assert_eq!(m1.recipient, address("hub", "ada"));
    assert_eq!(m1.body, b"first");
    assert_eq!(m1.content_type, integration::CONTENT_TYPE);
    assert!(m1.expires_at_unix_micros.unwrap() > m1.authored_at_unix_micros);
    let mut to = address("hub", "bob").unwrap();
    to.address_id = "slack".into();
    to.run_id = Some("r1".into());
    assert_eq!(m2.recipient, Some(to));
    assert_ne!(offer1.handoff_id, offer2.handoff_id);
    rig.settle(first, "sent").await;
    rig.settle(second, "sent").await;
    // The offered bytes are the ones BBS stored.
    let stored =
        db::integration::origin_bytes(&rig.conn(), "bbs", &m1.id.as_ref().unwrap().message_id)
            .unwrap()
            .unwrap()
            .unwrap();
    assert_eq!(stored, offer1.message.as_ref().unwrap().message_bytes);

    adapter
        .send(In::OutgoingResult(pb::HandoffResult {
            handoff_id: offer1.handoff_id.clone(),
            disposition: pb::HandoffDisposition::Received as i32,
            ..Default::default()
        }))
        .await;
    adapter
        .send(In::OutgoingResult(pb::HandoffResult {
            refused: Vec::new(),
            handoff_id: offer2.handoff_id.clone(),
            disposition: pb::HandoffDisposition::Rejected as i32,
            reason: "recipient_unknown".into(),
            detail: "no such run".into(),
        }))
        .await;
    // A later result never replaces the first; an unknown handoff is ignored.
    adapter
        .send(In::OutgoingResult(pb::HandoffResult {
            handoff_id: offer2.handoff_id.clone(),
            disposition: pb::HandoffDisposition::Received as i32,
            ..Default::default()
        }))
        .await;
    adapter
        .send(In::OutgoingResult(pb::HandoffResult {
            handoff_id: "nobody".into(),
            disposition: pb::HandoffDisposition::Received as i32,
            ..Default::default()
        }))
        .await;
    adapter.send(In::Ping(pb::Ping { nonce: 7 })).await;
    let Out::Pong(pong) = adapter.next().await.unwrap() else {
        panic!("expected pong");
    };
    assert_eq!(pong.nonce, 7);
    assert_eq!(rig.outbox(first), ("received".into(), None));
    assert_eq!(
        rig.outbox(second),
        (
            "rejected".into(),
            Some("recipient_unknown: no such run".into())
        )
    );

    // The rejection, not the receipt, tells the sender, in a generic form
    // that leaves out the adapter's detail.
    let mail = rig.read();
    assert_eq!(mail.len(), 1, "{mail:?}");
    assert_eq!(mail[0].from_name, "scout");
    assert_eq!(
        mail[0].body,
        format!(
            "Not delivered: your message to id:bob@hub:slack#r1 (sent {}) was not \
             delivered: the recipient is unknown.",
            rig.conn()
                .query_row(
                    "SELECT created_at FROM messages WHERE id = ?1",
                    [second],
                    |r| r.get::<_, String>(0)
                )
                .unwrap()
        )
    );
    let notice: (String, String, String) = rig
        .conn()
        .query_row(
            "SELECT kind, in_reply_to_namespace, in_reply_to_message_id FROM messages
             WHERE id = ?1",
            [mail[0].id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        notice,
        (
            "delivery_error".into(),
            "bbs".into(),
            m2.id.as_ref().unwrap().message_id.clone()
        )
    );
    // It answers scout's own message, which scout can see, by its ID here;
    // being a notice, it cannot be answered.
    assert_eq!(mail[0].in_reply_to, Some(second.to_string()));
    let err = reply_as(&rig, &agent(&rig), mail[0].id, "why?").unwrap_err();
    assert_eq!(
        err.to_string(),
        format!(
            "message {} is a notice to you; it can't be answered",
            mail[0].id
        )
    );

    // Nothing is offered twice: not on this stream, nor after a reconnect.
    adapter.quiet().await;
    let (mut again, _) = rig.connect().await;
    again.quiet().await;

    // History shows the remote recipient.
    let feed = service::feed(
        &mut rig.conn(),
        &human(),
        proto::FeedRequest {
            backlog: 10,
            ..Default::default()
        },
    )
    .unwrap();
    let names: Vec<_> = feed
        .messages
        .iter()
        .map(|m| (m.from_name.as_str(), m.to_name.as_deref()))
        .collect();
    assert_eq!(
        names,
        [
            ("scout", Some("id:ada@hub")),
            ("scout", Some("id:bob@hub:slack#r1")),
            ("scout", Some("scout"))
        ]
    );
}

#[tokio::test]
async fn a_claim_interrupted_before_its_send_is_never_replayed() {
    let rig = Rig::new().await;
    rig.publish(true);
    let lost = rig.send("id:ada@hub", "lost").unwrap().id.unwrap();
    // The server claims the handoff (committed as attempted), then stops
    // before putting it on the stream.
    let (outbox, _) = integration::claim(&mut rig.conn(), "hub", true)
        .unwrap()
        .handoff
        .unwrap();
    assert_eq!(rig.outbox(lost).0, "attempted");
    // Attempted work is not offered, even before the restart.
    let (mut adapter, _) = rig.connect().await;
    adapter.quiet().await;
    // The restart marks it unknown and tells the sender; still nothing is
    // offered.
    assert_eq!(
        integration::interrupt_attempted(&mut rig.conn()).unwrap(),
        1
    );
    assert_eq!(
        rig.outbox(lost),
        (
            "unknown".into(),
            Some("interrupted: the server stopped during the handoff".into())
        )
    );
    let (mut adapter, _) = rig.connect().await;
    adapter.quiet().await;
    // A late send completion cannot revive it.
    integration::handed_off(&rig.conn(), outbox).unwrap();
    assert_eq!(rig.outbox(lost).0, "unknown");
    // New work still flows.
    let next = rig.send("id:ada@hub", "next").unwrap().id.unwrap();
    let (_, m) = adapter.outgoing().await;
    assert_eq!(m.body, b"next");
    rig.settle(next, "sent").await;
    // The sender heard once that delivery is uncertain, in words unlike a
    // failure's; nothing was resent.
    let mail = rig.read();
    assert_eq!(mail.len(), 1, "{mail:?}");
    let created: String = rig
        .conn()
        .query_row(
            "SELECT created_at FROM messages WHERE id = ?1",
            [lost],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        mail[0].body,
        format!(
            "Delivery uncertain: your message to id:ada@hub (sent {created}) may not have \
             arrived. BBS will not send it again."
        )
    );
    assert_eq!(rig.outbox(lost).0, "unknown");
    adapter.quiet().await;
}

#[tokio::test]
async fn imports_reach_the_inbox_with_the_foreign_sender_shown() {
    let rig = Rig::new().await;
    rig.publish(true);
    let (mut adapter, _) = rig.connect().await;
    let mut m = message("m1", "bob", "will/scout", "hello from hub");
    m.sender.as_mut().unwrap().run_id = Some("r9".into());
    m.in_reply_to = Some(mp::MessageRef {
        namespace: "bbs".into(),
        message_id: "abc".into(),
    });
    received(&adapter.offer("h1", m.encode_to_vec()).await);

    let read = service::read(
        &mut rig.conn(),
        &Caller {
            token: Some(rig.agent.clone()),
            ..Default::default()
        },
        proto::ReadRequest::default(),
    )
    .unwrap();
    assert_eq!(read.messages.len(), 1);
    let got = &read.messages[0];
    assert_eq!(got.from_name, "id:bob@hub#r9");
    assert_eq!(got.from_kind(), proto::Kind::Remote);
    assert_eq!(got.from_owner, None);
    assert_eq!(got.body, "hello from hub");
    assert_eq!(got.to_name.as_deref(), Some("scout"));
    let feed = service::feed(
        &mut rig.conn(),
        &human(),
        proto::FeedRequest {
            backlog: 10,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(feed.messages.len(), 1);
    assert_eq!(feed.messages[0].from_name, "id:bob@hub#r9");
    assert_eq!(feed.messages[0].to_name.as_deref(), Some("scout"));
    let reply: (String, String) = rig
        .conn()
        .query_row(
            "SELECT in_reply_to_namespace, in_reply_to_message_id FROM messages
             WHERE origin_message_id = 'm1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(reply, ("bbs".into(), "abc".into()));
    // Filtering by a remote entity is refused plainly, not as an unknown name.
    let err = service::search(
        &mut rig.conn(),
        &human(),
        proto::SearchRequest {
            query: "hello".into(),
            from: Some("id:bob@hub#r9".into()),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("not supported yet"), "{err:#}");
    let err = service::feed(
        &mut rig.conn(),
        &human(),
        proto::FeedRequest {
            backlog: 10,
            from: Some("id:bob@hub".into()),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("not supported yet"), "{err:#}");
    // The adapter's observation names the sender a human; the history still
    // says remote: what the adapter claims never makes it one of ours.
    adapter
        .send(In::Observed(pb::ObservedEntities {
            entities: vec![mp::EntityDescriptor {
                entity: Some(mp::EntityRef {
                    namespace: "hub".into(),
                    entity_id: "bob".into(),
                }),
                kind: "human".into(),
                display_name: "Bob".into(),
                ..Default::default()
            }],
            observed_at_unix_micros: 1,
        }))
        .await;
    adapter.send(In::Ping(pb::Ping { nonce: 1 })).await;
    adapter.next().await.unwrap();
    let feed = service::feed(
        &mut rig.conn(),
        &human(),
        proto::FeedRequest {
            backlog: 10,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(feed.messages[0].from_kind(), proto::Kind::Remote);
    let kind: String = rig
        .conn()
        .query_row(
            "SELECT kind FROM entities WHERE namespace = 'hub' AND entity_id = 'bob'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(kind, "human");

    // A group copy: from the group, keeping what was sent and by whom.
    let mut copy = message("c1", "team", "will", "to the team");
    copy.group_copy = Some(mp::GroupCopy {
        original_cc: Vec::new(),
        original: Some(mp::MessageRef {
            namespace: "hub".into(),
            message_id: "orig".into(),
        }),
        original_sender: address("hub", "carol"),
    });
    received(&adapter.offer("h2", copy.encode_to_vec()).await);
    let stored: (String, String, String, String) = rig
        .conn()
        .query_row(
            "SELECT m.group_copy_namespace, m.group_copy_message_id, e.entity_id, se.kind
             FROM messages m
             JOIN entity_addresses a ON a.id = m.group_copy_sender_address_id
             JOIN entities e ON e.id = a.entity_id
             JOIN entity_addresses sa ON sa.id = m.sender_address_id
             JOIN entities se ON se.id = sa.entity_id
             WHERE m.origin_message_id = 'c1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(
        stored,
        (
            "hub".into(),
            "orig".into(),
            "carol".into(),
            "unknown".into()
        )
    );
    // A copy carrying in_reply_to is malformed.
    let mut bad = copy.clone();
    bad.id.as_mut().unwrap().message_id = "c2".into();
    bad.in_reply_to = Some(mp::MessageRef {
        namespace: "hub".into(),
        message_id: "x".into(),
    });
    rejected(
        &adapter.offer("h3", bad.encode_to_vec()).await,
        "invalid_message",
    );
    // An original sender outside the original's namespace is malformed, and
    // so is a message of ours that was never sent.
    let mut elsewhere = copy.clone();
    elsewhere.id.as_mut().unwrap().message_id = "c3".into();
    elsewhere.group_copy.as_mut().unwrap().original_sender = address("acme", "carol");
    rejected(
        &adapter.offer("h4", elsewhere.encode_to_vec()).await,
        "invalid_message",
    );
    let mut native = copy.clone();
    native.id.as_mut().unwrap().message_id = "c4".into();
    native.group_copy = Some(mp::GroupCopy {
        original_cc: Vec::new(),
        original: Some(mp::MessageRef {
            namespace: "bbs".into(),
            message_id: "orig".into(),
        }),
        original_sender: address("bbs", "will/scout"),
    });
    rejected(
        &adapter.offer("h5", native.encode_to_vec()).await,
        "invalid_message",
    );
}

/// Mail between a human and remote addresses: counted, read and marked for
/// that human alone, through retirement and unbinding.
#[tokio::test]
async fn remote_correspondents_are_counted_read_and_marked_per_human() {
    let rig = Rig::new().await;
    rig.publish(true);
    service::ensure_human(
        &mut rig.conn(),
        proto::EnsureHumanRequest { name: "zoe".into() },
    )
    .unwrap();
    let zoe = Caller {
        human: Some("zoe".into()),
        ..Default::default()
    };
    let remotes = |who: &Caller| -> Vec<(String, String, u32, bool)> {
        service::agent_summary(&mut rig.conn(), who, proto::AgentSummaryRequest {})
            .unwrap()
            .remotes
            .into_iter()
            .map(|r| {
                (
                    r.address,
                    r.display_name,
                    r.unread_messages,
                    r.oldest_unread_message.is_some(),
                )
            })
            .collect()
    };
    let row = |address: &str, name: &str, unread: u32| {
        (address.to_string(), name.to_string(), unread, unread > 0)
    };
    let with = |who: &Caller, address: &str, mine: bool| {
        service::feed(
            &mut rig.conn(),
            who,
            proto::FeedRequest {
                backlog: 10,
                with: Some(address.into()),
                include_group_deliveries: true,
                mine,
                ..Default::default()
            },
        )
        .map(|s| s.messages.into_iter().map(|m| m.body).collect::<Vec<_>>())
    };
    let mark = |who: &Caller, from: &str| {
        service::mark_read(
            &mut rig.conn(),
            who,
            proto::MarkReadRequest {
                from: from.into(),
                mailbox: None,
            },
        )
        .map(|r| r.count)
    };
    let send = |who: &Caller, to: &str, body: &str, cc: &[&str]| {
        let sent = service::send(
            &mut rig.conn(),
            who,
            proto::SendRequest {
                to: to.into(),
                body: body.into(),
                cc: cc.iter().map(|c| c.to_string()).collect(),
                ..Default::default()
            },
        );
        rig.state.changed();
        sent.unwrap().id.unwrap()
    };
    let mut adapter = rig.connect_cc().await;

    let bot = "id:scott/scottbot@hub";
    // Two runs of one address, a cc, a group's copy, and mail to others.
    let mut first = message("m1", "scott/scottbot", "will", "one");
    first.sender.as_mut().unwrap().run_id = Some("r9".into());
    let mut cc = message("m2", "scott/scottbot", "zoe", "two");
    cc.cc = vec![address("bbs", "will").unwrap()];
    let copy = group_copy("c1", "team", "will", ("hub", "o1"), address("hub", "carol"));
    for (i, m) in [
        first,
        cc,
        copy,
        message("m3", "scott/scottbot", "will/scout", "for scout"),
    ]
    .iter()
    .enumerate()
    {
        received(&adapter.offer(&format!("h{i}"), m.encode_to_vec()).await);
    }
    assert_eq!(
        remotes(&human()),
        [row(bot, "scott/scottbot", 2), row("id:team@hub", "team", 1)]
    );
    assert_eq!(remotes(&zoe), [row(bot, "scott/scottbot", 1)]);

    // Both ways, each human's own only; `mine` keeps all of it.
    let to_bot = send(&human(), bot, "reply", &[]);
    adapter.outgoing().await;
    send(&human(), "scout", "fyi", &[bot]);
    adapter.outgoing().await;
    send(&zoe, bot, "zoe's own", &[]);
    adapter.outgoing().await;
    rig.send(bot, "scout's own").unwrap();
    adapter.outgoing().await;
    for mine in [false, true] {
        assert_eq!(
            with(&human(), bot, mine).unwrap(),
            ["one", "two", "reply", "fyi"]
        );
    }
    assert_eq!(with(&zoe, bot, false).unwrap(), ["two", "zoe's own"]);
    assert_eq!(with(&human(), "id:team@hub", false).unwrap(), ["copy c1"]);
    assert_eq!(with(&zoe, "id:team@hub", false).unwrap(), [""; 0]);

    // A send the other side refuses says so in the conversation.
    let handoff: String = rig
        .conn()
        .query_row(
            "SELECT handoff_id FROM integration_outbox WHERE message_id = ?1",
            [to_bot],
            |r| r.get(0),
        )
        .unwrap();
    adapter
        .send(In::OutgoingResult(pb::HandoffResult {
            handoff_id: handoff,
            disposition: pb::HandoffDisposition::Rejected as i32,
            reason: "recipient_unknown".into(),
            ..Default::default()
        }))
        .await;
    rig.settle(to_bot, "rejected").await;
    let shown = with(&human(), bot, false).unwrap();
    assert_eq!(shown.len(), 5, "{shown:?}");
    assert!(shown[4].starts_with("Not delivered"), "{shown:?}");
    assert_eq!(with(&zoe, bot, false).unwrap().len(), 2);

    // A sender's kind is unknown until its home says, a copy's too: a home
    // may forward a person's mail as copies.
    let kinds = || -> Vec<String> {
        service::agent_summary(&mut rig.conn(), &human(), proto::AgentSummaryRequest {})
            .unwrap()
            .remotes
            .into_iter()
            .map(|r| r.kind)
            .collect()
    };
    assert_eq!(kinds(), ["unknown", "unknown"]);
    let err = with(&human(), "id:nobody@hub", false).unwrap_err();
    assert_eq!(err.to_string(), "there is no mail with id:nobody@hub here");

    // Unknown, native and run-qualified names fail plainly.
    for bad in ["id:nobody@hub", "id:zoe@bbs", "id:scott", "id:bob@hub#r9"] {
        with(&human(), bad, false).unwrap_err();
        mark(&human(), bad).unwrap_err();
    }

    // Marking reads the caller's own mail from that one address. A retired
    // sender in a namespace nothing reaches keeps its mail, still markable.
    observe(&mut adapter, "scott/scottbot", mp::Lifecycle::Retired).await;
    assert_eq!(kinds(), ["human", "unknown"]);
    // What its home says replaces a kind already stored.
    rig.conn()
        .execute(
            "UPDATE entities SET kind = 'group' WHERE entity_id = 'team'",
            [],
        )
        .unwrap();
    observe(&mut adapter, "team", mp::Lifecycle::Active).await;
    assert_eq!(kinds(), ["human", "human"]);
    db::integration::unbind_namespace(&rig.conn(), "hub").unwrap();
    assert_eq!(remotes(&human())[0], row(bot, "scott/scottbot", 2));
    assert_eq!(mark(&human(), bot).unwrap(), 2);
    assert_eq!(mark(&human(), bot).unwrap(), 0);
    assert_eq!(
        remotes(&human()),
        [row(bot, "scott/scottbot", 0), row("id:team@hub", "team", 1)]
    );
    assert_eq!(remotes(&zoe), [row(bot, "scott/scottbot", 1)]);
    assert_eq!(with(&human(), bot, false).unwrap().len(), 5);
    assert_eq!(rig.read().len(), 2, "scout's mail stays unread");
}

#[tokio::test]
async fn duplicates_match_and_conflicts_are_refused() {
    let rig = Rig::new().await;
    rig.publish(true);
    let (mut adapter, _) = rig.connect().await;
    let bytes = message("m1", "bob", "will/scout", "once").encode_to_vec();
    received(&adapter.offer("h1", bytes.clone()).await);
    let again = adapter.offer("h2", bytes.clone()).await;
    assert_eq!(
        again.disposition,
        pb::HandoffDisposition::AlreadyKnown as i32
    );
    let conflict = adapter
        .offer(
            "h3",
            message("m1", "bob", "will/scout", "changed").encode_to_vec(),
        )
        .await;
    rejected(&conflict, "message_conflict");
    let deliveries: i64 = rig
        .conn()
        .query_row("SELECT count(*) FROM deliveries", [], |r| r.get(0))
        .unwrap();
    assert_eq!(deliveries, 1);
    // A duplicate is answered even after its recipient retired.
    service::retire_agent(
        &mut rig.conn(),
        &human(),
        proto::RetireRequest {
            agent: "scout".into(),
        },
    )
    .unwrap();
    let late = adapter.offer("h4", bytes).await;
    assert_eq!(
        late.disposition,
        pb::HandoffDisposition::AlreadyKnown as i32,
        "{late:?}"
    );
}

#[tokio::test]
async fn retired_unknown_and_group_targets_are_refused_alike() {
    let rig = Rig::new().await;
    rig.publish(true);
    let (mut adapter, _) = rig.connect().await;
    service::group_register(
        &mut rig.conn(),
        &human(),
        proto::GroupRegisterRequest {
            group: "team".into(),
            ..Default::default()
        },
    )
    .unwrap();
    service::retire_agent(
        &mut rig.conn(),
        &human(),
        proto::RetireRequest {
            agent: "scout".into(),
        },
    )
    .unwrap();
    let to_retired = adapter
        .offer(
            "h1",
            message("m1", "bob", "will/scout", "hi").encode_to_vec(),
        )
        .await;
    // Retired, absent, a registered group, another namespace: one answer,
    // which tells none of them apart.
    let mut results = vec![to_retired];
    for (n, to) in ["will/nobody", "team"].into_iter().enumerate() {
        let id = format!("u{n}");
        results.push(
            adapter
                .offer(&id, message(&id, "bob", to, "hi").encode_to_vec())
                .await,
        );
    }
    let mut elsewhere = message("m2", "bob", "will", "hi");
    elsewhere.recipient = address("acme", "will");
    results.push(adapter.offer("h2", elsewhere.encode_to_vec()).await);
    for result in &results {
        rejected(result, "recipient_unknown");
        assert_eq!(result.detail, "no such recipient");
    }
    // Nothing was stored.
    let messages: i64 = rig
        .conn()
        .query_row("SELECT count(*) FROM messages", [], |r| r.get(0))
        .unwrap();
    let before: i64 = 0;
    assert_eq!(messages, before);
}

#[tokio::test]
async fn malformed_and_oversize_offers_are_refused() {
    let rig = Rig::new().await;
    rig.publish(true);
    let (mut adapter, _) = rig.connect().await;
    let ok = || message("m1", "bob", "will", "hi");
    let mut cases: Vec<(&str, Vec<u8>, &str)> = vec![
        ("garbage", vec![0xff, 0xff, 0xff], "invalid_message"),
        (
            "too-big",
            vec![b'x'; integration::MAX_MESSAGE_BYTES + 1],
            "frame_too_large",
        ),
    ];
    let mut long_body = ok();
    long_body.body = vec![b'x'; integration::MAX_BODY_BYTES + 1];
    cases.push(("long-body", long_body.encode_to_vec(), "frame_too_large"));
    let mut no_deadline = ok();
    no_deadline.expires_at_unix_micros = None;
    cases.push((
        "no-deadline",
        no_deadline.encode_to_vec(),
        "invalid_message",
    ));
    let mut deep = ok();
    deep.sender = address("hub", "a/b/c");
    cases.push(("three-levels", deep.encode_to_vec(), "invalid_message"));
    let mut long_id = ok();
    long_id.sender = address("hub", &"a".repeat(129));
    cases.push(("long-id", long_id.encode_to_vec(), "invalid_message"));
    let mut ours = ok();
    ours.id.as_mut().unwrap().namespace = "bbs".into();
    ours.sender = address("bbs", "will");
    cases.push((
        "own-namespace",
        ours.encode_to_vec(),
        "route_not_authorized",
    ));
    let mut spoof = ok();
    spoof.sender = address("bbs", "will");
    cases.push(("spoofed-sender", spoof.encode_to_vec(), "invalid_message"));
    let mut html = ok();
    html.content_type = "text/html".into();
    cases.push(("html", html.encode_to_vec(), "unsupported_content"));
    let mut expired = ok();
    expired.expires_at_unix_micros = Some(1);
    cases.push(("expired", expired.encode_to_vec(), "expired"));
    let mut empty = ok();
    empty.body = b" \n\t".to_vec();
    cases.push(("blank-body", empty.encode_to_vec(), "invalid_message"));
    let mut error = ok();
    error.kind = mp::MessageKind::DeliveryError as i32;
    cases.push((
        "delivery-error",
        error.encode_to_vec(),
        "unsupported_content",
    ));
    for (handoff, bytes, reason) in cases {
        let result = adapter.offer(handoff, bytes).await;
        rejected(&result, reason);
    }
    rejected(
        &adapter.offer("bad handoff", ok().encode_to_vec()).await,
        "invalid_message",
    );

    // A frame with no payload ends the stream.
    adapter
        .tx
        .send(pb::AdapterFrame { payload: None })
        .await
        .unwrap();
    let err = adapter.next().await.unwrap_err();
    assert_eq!(err.code(), tonic::Code::InvalidArgument, "{err:?}");
    // So does a second hello, and a result with no disposition.
    let (mut adapter, _) = rig.connect().await;
    adapter.send(In::Hello(hello("hub"))).await;
    assert_eq!(
        adapter.next().await.unwrap_err().code(),
        tonic::Code::InvalidArgument
    );
    let (mut adapter, _) = rig.connect().await;
    adapter
        .send(In::OutgoingResult(pb::HandoffResult {
            handoff_id: "h".into(),
            ..Default::default()
        }))
        .await;
    assert_eq!(
        adapter.next().await.unwrap_err().code(),
        tonic::Code::InvalidArgument
    );
    // A frame over 4 MiB ends the stream before it is decoded.
    let (mut adapter, _) = rig.connect().await;
    adapter
        .send(In::Incoming(pb::MessageOffer {
            destination: String::new(),
            handoff_id: "huge".into(),
            message: Some(mp::EncodedMessage {
                format_major: 1,
                message_bytes: vec![0; integration::MAX_FRAME_BYTES + 1],
            }),
        }))
        .await;
    let err = adapter.next().await.unwrap_err();
    assert!(
        matches!(
            err.code(),
            tonic::Code::OutOfRange | tonic::Code::ResourceExhausted
        ),
        "{err:?}"
    );
    let messages: i64 = rig
        .conn()
        .query_row("SELECT count(*) FROM messages", [], |r| r.get(0))
        .unwrap();
    assert_eq!(messages, 0);
}

#[tokio::test]
async fn the_directory_answers_for_published_entities_in_pages() {
    let rig = Rig::new().await;
    rig.publish(true);
    let (mut adapter, _) = rig.connect().await;
    let query = |page_token: Vec<u8>| mp::DirectoryQuery {
        query_id: "q".into(),
        namespace: "bbs".into(),
        page_size: 1,
        page_token,
        ..Default::default()
    };
    let first = ask(&mut adapter, query(Vec::new())).await;
    assert_eq!(entity_ids_of(&first), ["will"]);
    assert_eq!(first.next_page_token, b"will");
    let second = ask(&mut adapter, query(first.next_page_token)).await;
    assert_eq!(entity_ids_of(&second), ["will/scout"]);
    assert_eq!(
        second.entities[0].addresses[0].allowed_operations,
        [mp::Operation::Send as i32]
    );
    assert!(second.next_page_token.is_empty());
    let exact = ask(
        &mut adapter,
        mp::DirectoryQuery {
            query_id: "q".into(),
            namespace: "bbs".into(),
            entity_id: "will/scout".into(),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(entity_ids_of(&exact), ["will/scout"]);
    let elsewhere = ask(
        &mut adapter,
        mp::DirectoryQuery {
            query_id: "q".into(),
            namespace: "acme".into(),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(elsewhere.error_code, "namespace_unknown");
    let bad = ask(&mut adapter, query(b"../x".to_vec())).await;
    assert_eq!(bad.error_code, "invalid_cursor");
}

/// A top-level ID answers as its own alias, as Hub's entities do by default,
/// so `hub send will@bbs` resolves; a second-level ID never does.
#[tokio::test]
async fn a_top_level_id_is_its_own_alias() {
    let rig = Rig::new().await;
    service::ensure_human(
        &mut rig.conn(),
        proto::EnsureHumanRequest { name: "Ada".into() },
    )
    .unwrap();
    let (mut adapter, _) = rig.connect().await;
    let by_alias = |alias: &str| mp::DirectoryQuery {
        query_id: "q".into(),
        namespace: "bbs".into(),
        alias: alias.into(),
        ..Default::default()
    };
    // Nothing answers while publication is off.
    let off = ask(&mut adapter, by_alias("will")).await;
    assert!(off.entities.is_empty() && off.error_code.is_empty());

    rig.publish(true);
    let Out::Published(catalog) = adapter.next().await.unwrap() else {
        panic!("expected a new catalog");
    };
    // The catalog lists the same aliases.
    let aliases: Vec<_> = catalog.entities.iter().map(|e| e.aliases.clone()).collect();
    assert_eq!(aliases, [vec!["ada"], vec!["will"], vec![]]);
    let will = ask(&mut adapter, by_alias("will")).await;
    assert_eq!(entity_ids_of(&will), ["will"]);
    assert_eq!(will.entities[0].aliases, ["will"]);
    assert!(will.entities[0].addresses[0].is_default);
    // Aliases are normalized lowercase; the ID keeps its case.
    assert_eq!(
        entity_ids_of(&ask(&mut adapter, by_alias("WILL")).await),
        ["will"]
    );
    let ada = ask(&mut adapter, by_alias("ada")).await;
    assert_eq!(entity_ids_of(&ada), ["Ada"]);
    assert_eq!(ada.entities[0].aliases, ["ada"]);
    // An agent's last segment is no alias, and its descriptor lists none.
    let scout = ask(&mut adapter, by_alias("scout")).await;
    assert!(scout.entities.is_empty() && scout.error_code.is_empty());
    let exact = ask(
        &mut adapter,
        mp::DirectoryQuery {
            entity_id: "will/scout".into(),
            ..by_alias("")
        },
    )
    .await;
    assert!(exact.entities[0].aliases.is_empty());
    // A path is not an alias at all, nor is anything outside Hub's form.
    for bad in ["will/scout", "_will", "w!ll", &"a".repeat(65)] {
        let r = ask(&mut adapter, by_alias(bad)).await;
        assert_eq!(r.error_code, "invalid_argument", "{bad}");
        assert!(r.entities.is_empty());
    }
    // An unknown alias is an empty answer, not an error.
    let none = ask(&mut adapter, by_alias("nobody")).await;
    assert!(none.entities.is_empty() && none.error_code.is_empty());
}

async fn ask(adapter: &mut Adapter, q: mp::DirectoryQuery) -> mp::DirectoryResult {
    adapter.send(In::LocalDirectoryQuery(q)).await;
    match adapter.next().await.unwrap() {
        Out::LocalDirectoryResult(result) => result,
        other => panic!("expected a directory result, got {other:?}"),
    }
}

fn entity_ids_of(result: &mp::DirectoryResult) -> Vec<String> {
    result
        .entities
        .iter()
        .map(|e| e.entity.as_ref().unwrap().entity_id.clone())
        .collect()
}

/// Read the adapter's side of the stream until it ends; returns the
/// outgoing offers' bodies and the ending status.
async fn drain(adapter: &mut Adapter) -> (Vec<Vec<u8>>, Status) {
    let mut bodies = Vec::new();
    loop {
        match timeout(Duration::from_secs(10), adapter.rx.message())
            .await
            .expect("a frame within ten seconds")
        {
            Ok(Some(pb::BbsFrame {
                payload: Some(Out::Outgoing(offer)),
            })) => bodies.push(body_of(&offer)),
            Ok(Some(frame)) => panic!("unexpected frame: {frame:?}"),
            Ok(None) => panic!("the stream ended without a status"),
            Err(status) => return (bodies, status),
        }
    }
}

fn body_of(offer: &pb::MessageOffer) -> Vec<u8> {
    let bytes = &offer.message.as_ref().unwrap().message_bytes;
    mp::Message::decode(bytes.as_slice()).unwrap().body
}

/// After a revoke cut a backlog short: the adapter got exactly what was
/// counted sent, the rest is pending with no notice, and a new credential's
/// stream offers the rest, so every message arrives exactly once.
async fn finish_backlog(rig: &mut Rig, total: usize, mut got: Vec<Vec<u8>>) {
    let states = rig.settled().await;
    assert_eq!(
        states.get("sent").copied().unwrap_or(0),
        got.len() as i64,
        "{states:?}"
    );
    assert_eq!(
        states.get("pending").copied().unwrap_or(0),
        (total - got.len()) as i64,
        "{states:?}"
    );
    assert!(rig.read().is_empty());
    let token = integration::admin_rotate(&mut rig.conn(), "hub").unwrap();
    rig.token = token;
    let (mut adapter, _) = rig.connect().await;
    while got.len() < total {
        let (offer, _) = adapter.outgoing().await;
        got.push(body_of(&offer));
    }
    adapter.quiet().await;
    let unique: HashSet<_> = got.iter().collect();
    assert_eq!(unique.len(), total);
}

#[tokio::test]
async fn a_revoke_mid_backlog_counts_as_sent_only_what_reached_the_adapter() {
    let mut rig = Rig::new().await;
    rig.publish(true);
    rig.backlog(400, 1024);
    let (mut adapter, _) = rig.connect().await;
    let mut got = Vec::new();
    for _ in 0..50 {
        got.push(body_of(&adapter.outgoing().await.0));
    }
    let gone = rig.link_gone();
    assert!(integration::admin_revoke(&mut rig.conn(), "hub").unwrap());
    // The adapter reads nothing more until the stream ends at the recheck,
    // well before the backlog is through.
    gone.await;
    let (rest, status) = drain(&mut adapter).await;
    assert_eq!(status.code(), tonic::Code::Unauthenticated, "{status:?}");
    got.extend(rest);
    assert!(got.len() < 400, "{}", got.len());
    finish_backlog(&mut rig, 400, got).await;
}

#[tokio::test]
async fn a_revoke_ends_a_stream_whose_adapter_stopped_reading() {
    let mut rig = Rig::new().await;
    rig.publish(true);
    rig.backlog(100, 4096);
    let endpoint = Channel::from_shared(format!("http://{}", rig.addr))
        .unwrap()
        .initial_stream_window_size(65_535)
        .initial_connection_window_size(65_535);
    let adapter = rig
        .connect_on(endpoint, &rig.token, hello("hub"))
        .await
        .unwrap();
    let (mut adapter, _) = Rig::greeted(adapter, "hub").await;
    // The adapter reads nothing more: the transport's windows and the
    // stream's queue fill, and the session waits for room with claims
    // queued.
    let room = || {
        let sessions = rig.state.integrations.lock().unwrap();
        sessions["hub"].tx.upgrade().map(|tx| tx.capacity())
    };
    let full = rig
        .until(WAIT, || {
            room() == Some(0) && rig.states().get("attempted").copied().unwrap_or(0) > 0
        })
        .await;
    assert!(full, "room {:?}, {:?}", room(), rig.states());
    let gone = rig.link_gone();
    assert!(integration::admin_revoke(&mut rig.conn(), "hub").unwrap());
    // The session ends anyway: what it had queued goes back to pending.
    gone.await;
    rig.settled().await;
    // Once the adapter reads again, it gets exactly what was counted sent,
    // then the status.
    let (got, status) = drain(&mut adapter).await;
    assert_eq!(status.code(), tonic::Code::Unauthenticated, "{status:?}");
    assert!(got.len() < 100);
    finish_backlog(&mut rig, 100, got).await;
}

/// A claim queued as its queue closes is either taken for the transport or
/// handed back by the close (to return to pending), never both and never
/// lost, however the three race.
#[test]
fn a_claim_queued_as_the_stream_closes_is_sent_or_requeued_never_both() {
    use std::task::{Context, Waker};
    for round in 0..500 {
        let (tx, rx) = mpsc::channel(4);
        let queue: Queue = Arc::new(Mutex::new(Outbound { rx, closed: false }));
        let total = 64;
        let producer = {
            let queue = queue.clone();
            std::thread::spawn(move || {
                let mut refused = Vec::new();
                for claim in 0..total {
                    let permit = loop {
                        match tx.clone().try_reserve_owned() {
                            Ok(permit) => break permit,
                            Err(mpsc::error::TrySendError::Full(_)) => std::thread::yield_now(),
                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                return refused_rest(refused, claim, total);
                            }
                        }
                    };
                    let item = Item {
                        frame: frame(Out::Ping(pb::Ping { nonce: 0 })),
                        claim: Some(claim),
                    };
                    let held = item.claim;
                    if !enqueue(&queue, permit, item) {
                        refused.extend(held);
                    }
                }
                refused
            })
        };
        let consumer = {
            let queue = queue.clone();
            std::thread::spawn(move || {
                let mut cx = Context::from_waker(Waker::noop());
                let mut taken = Vec::new();
                loop {
                    match take(&queue, &mut cx) {
                        Poll::Ready(Some(item)) => taken.extend(item.claim),
                        Poll::Ready(None) => return taken,
                        Poll::Pending => std::thread::yield_now(),
                    }
                }
            })
        };
        for _ in 0..round % 50 {
            std::thread::yield_now();
        }
        let drained = close(&queue);
        let refused = producer.join().unwrap();
        let taken = consumer.join().unwrap();
        let mut all: Vec<i64> = taken
            .iter()
            .chain(&drained)
            .chain(&refused)
            .copied()
            .collect();
        all.sort();
        assert_eq!(all, (0..total).collect::<Vec<_>>(), "round {round}");
    }
}

/// Claims a producer never got room for are, like refused ones, not sent.
fn refused_rest(mut refused: Vec<i64>, from: i64, total: i64) -> Vec<i64> {
    refused.extend(from..total);
    refused
}

#[tokio::test]
async fn revoking_disables_remote_sends_until_a_new_credential() {
    let rig = Rig::new().await;
    rig.publish(true);
    assert!(integration::admin_revoke(&mut rig.conn(), "hub").unwrap());
    assert_eq!(
        rig.count("SELECT enabled FROM bbs_integrations WHERE id = 'hub'"),
        0
    );
    let err = rig.send("id:ada@hub", "hi").unwrap_err();
    assert!(
        err.to_string().contains("no integration is enabled"),
        "{err:#}"
    );
    assert_eq!(rig.count("SELECT count(*) FROM messages"), 0);
    // Once bound, the namespace's integration is named instead.
    let token = integration::admin_rotate(&mut rig.conn(), "hub").unwrap();
    let (mut adapter, _) = rig.connect_as(&token, "hub").await;
    rig.send("id:ada@hub", "bound").unwrap();
    adapter.outgoing().await;
    assert!(integration::admin_revoke(&mut rig.conn(), "hub").unwrap());
    let err = rig.send("id:ada@hub", "hi").unwrap_err();
    assert!(
        err.to_string().contains("is disabled or has no credential"),
        "{err:#}"
    );
}

#[tokio::test]
async fn sends_to_our_namespace_or_a_retired_entity_are_refused_before_any_write() {
    let rig = Rig::new().await;
    rig.publish(true);
    let other = integration::admin_add(&mut rig.conn(), "other").unwrap();
    let (mut adapter, _) = rig.connect().await;
    let (mut intruder, _) = rig.connect_as(&other, "other").await;
    // Our own namespace resolves locally (local-ids.v1), never through Hub.
    let err = rig.send("id:nobody@bbs", "hi").unwrap_err();
    assert!(
        err.to_string().contains("no such entity or address"),
        "{err:#}"
    );
    // Before `hub` is bound to anyone, observations of it are ignored.
    observe(&mut adapter, "ada", mp::Lifecycle::Retired).await;
    assert_eq!(
        rig.count("SELECT count(*) FROM entities WHERE entity_id = 'ada'"),
        0
    );
    // An import binds it to integration `hub`; from then on only `hub`
    // speaks for it.
    received(
        &adapter
            .offer(
                "h1",
                message("m1", "bob", "will/scout", "hi").encode_to_vec(),
            )
            .await,
    );
    observe(&mut intruder, "bob", mp::Lifecycle::Retired).await;
    assert_eq!(
        rig.count("SELECT count(*) FROM entities WHERE entity_id = 'bob' AND lifecycle = 'active'"),
        1
    );
    observe(&mut adapter, "ada", mp::Lifecycle::Retired).await;
    let err = rig.send("id:ada@hub:slack", "hi").unwrap_err();
    assert!(err.to_string().contains("is retired"), "{err:#}");
    assert_eq!(rig.count("SELECT count(*) FROM integration_outbox"), 0);
    assert_eq!(
        rig.count(
            "SELECT count(*) FROM entity_addresses a JOIN entities e ON e.id = a.entity_id
             WHERE e.entity_id = 'ada'"
        ),
        0
    );
    adapter.quiet().await;
}

/// Send an observation of `hub`'s `entity` and wait until it is handled.
async fn observe(adapter: &mut Adapter, entity: &str, lifecycle: mp::Lifecycle) {
    adapter
        .send(In::Observed(pb::ObservedEntities {
            entities: vec![mp::EntityDescriptor {
                entity: Some(mp::EntityRef {
                    namespace: "hub".into(),
                    entity_id: entity.into(),
                }),
                kind: "human".into(),
                display_name: entity.into(),
                lifecycle: lifecycle as i32,
                ..Default::default()
            }],
            observed_at_unix_micros: 1,
        }))
        .await;
    adapter.send(In::Ping(pb::Ping { nonce: 1 })).await;
    assert!(matches!(adapter.next().await.unwrap(), Out::Pong(_)));
}

#[tokio::test]
async fn focus_mode_holds_remote_sends_and_imports() {
    let rig = Rig::new().await;
    rig.publish(true);
    let (mut adapter, _) = rig.connect().await;
    service::set_focus(
        &mut rig.conn(),
        &human(),
        proto::SetFocusRequest {
            agent: "scout".into(),
            focused: true,
        },
    )
    .unwrap();
    assert!(rig.send("id:ada@hub", "hi").is_err());
    assert_eq!(rig.count("SELECT count(*) FROM integration_outbox"), 0);
    assert_eq!(
        rig.count("SELECT count(*) FROM entities WHERE namespace = 'hub'"),
        0
    );
    let result = adapter
        .offer(
            "h1",
            message("m1", "bob", "will/scout", "hi").encode_to_vec(),
        )
        .await;
    rejected(&result, "sender_not_permitted");
    assert_eq!(result.detail, "the recipient is not accepting messages");
    adapter.quiet().await;
}

#[tokio::test]
async fn work_queued_while_publication_is_off_waits_for_it() {
    let rig = Rig::new().await;
    rig.publish(true);
    let held = rig.send("id:ada@hub", "held").unwrap().id.unwrap();
    rig.publish(false);
    let (mut adapter, catalog) = rig.connect().await;
    assert!(catalog.entities.is_empty());
    adapter.quiet().await;
    assert_eq!(rig.outbox(held).0, "pending");
    rig.publish(true);
    let Out::Published(on) = adapter.next().await.unwrap() else {
        panic!("expected the catalog");
    };
    assert!(!on.entities.is_empty());
    let (_, m) = adapter.outgoing().await;
    assert_eq!(m.body, b"held");
    rig.settle(held, "sent").await;
}

#[tokio::test]
async fn a_newer_stream_supersedes_an_older_one() {
    let rig = Rig::new().await;
    let (mut old, _) = rig.connect().await;
    // Every time, the older stream ends with its status, never a bare OK.
    for _ in 0..20 {
        let (new, _) = rig.connect().await;
        assert_eq!(old.next().await.unwrap_err().code(), tonic::Code::Aborted);
        old = new;
    }
    let mut new = old;
    new.send(In::Ping(pb::Ping { nonce: 3 })).await;
    let Out::Pong(pong) = new.next().await.unwrap() else {
        panic!("expected pong");
    };
    assert_eq!(pong.nonce, 3);
}

/// The notice `message` got, if any.
fn notice_body(rig: &Rig, message: i64) -> Option<String> {
    let created: String = rig
        .conn()
        .query_row(
            "SELECT created_at FROM messages WHERE id = ?1",
            [message],
            |r| r.get(0),
        )
        .unwrap();
    rig.read().into_iter().find_map(|m| {
        m.body
            .contains(&format!("(sent {created})"))
            .then_some(m.body)
    })
}

fn expire_now(rig: &Rig, message: i64) {
    rig.conn()
        .execute(
            "UPDATE messages SET expires_at = '2000-01-01T00:00:00Z' WHERE id = ?1",
            [message],
        )
        .unwrap();
}

#[tokio::test]
async fn pending_work_expires_after_seven_days_and_tells_its_sender() {
    let rig = Rig::new().await;
    rig.publish(true);
    // The periodic sweep, by the clock.
    let late = rig.send("id:ada@hub", "late").unwrap().id.unwrap();
    let now = Utc::now();
    assert_eq!(
        integration::expire(&mut rig.conn(), now + chrono::Duration::days(6)).unwrap(),
        0
    );
    assert_eq!(rig.outbox(late).0, "pending");
    assert_eq!(
        integration::expire(&mut rig.conn(), now + chrono::Duration::days(8)).unwrap(),
        1
    );
    let (state, detail) = rig.outbox(late);
    assert_eq!(state, "rejected");
    assert!(detail.unwrap().starts_with("expired: "));
    let body = notice_body(&rig, late).unwrap();
    assert!(
        body.ends_with("was not delivered: it expired before it could be delivered."),
        "{body}"
    );

    // The server's sweep runs at once on start.
    let swept = rig.send("id:ada@hub", "swept").unwrap().id.unwrap();
    expire_now(&rig, swept);
    tokio::spawn(sweep(rig.state.clone()));
    rig.settle(swept, "rejected").await;
    assert!(notice_body(&rig, swept).is_some());

    // Work that expires before the sweep reaches it is refused at the claim.
    let claimed = rig.send("id:ada@hub", "claimed").unwrap().id.unwrap();
    expire_now(&rig, claimed);
    let fresh = rig.send("id:ada@hub", "fresh").unwrap().id.unwrap();
    let woken = *rig.state.notify.borrow();
    let (mut adapter, _) = rig.connect().await;
    let (_, m) = adapter.outgoing().await;
    assert_eq!(m.body, b"fresh");
    adapter.quiet().await;
    assert_eq!(rig.outbox(claimed).0, "rejected");
    assert!(notice_body(&rig, claimed).is_some());
    // That notice woke the sender's waiting reads.
    assert!(*rig.state.notify.borrow() > woken);
    rig.settle(fresh, "sent").await;
    assert!(notice_body(&rig, fresh).is_none());

    // Sent work the adapter never answers by its deadline is uncertain.
    assert_eq!(
        integration::expire(&mut rig.conn(), now + chrono::Duration::days(8)).unwrap(),
        1
    );
    let (state, detail) = rig.outbox(fresh);
    assert_eq!(state, "unknown");
    assert_eq!(
        detail.as_deref(),
        Some("no result from the adapter by the deadline")
    );
    assert!(
        notice_body(&rig, fresh)
            .unwrap()
            .starts_with("Delivery uncertain: ")
    );

    // Notices are BBS's, not the agent's own sends: they move neither its
    // last send nor a search by sender.
    let fresh_at: String = rig
        .conn()
        .query_row(
            "SELECT created_at FROM messages WHERE id = ?1",
            [fresh],
            |r| r.get(0),
        )
        .unwrap();
    let scout = db::list_agents(&rig.conn(), false)
        .unwrap()
        .into_iter()
        .find(|a| a.name == "scout")
        .unwrap();
    assert_eq!(scout.last_sent_at.as_deref(), Some(fresh_at.as_str()));
    let search = |from: Option<&str>| {
        service::search(
            &mut rig.conn(),
            &human(),
            proto::SearchRequest {
                query: "delivered".into(),
                from: from.map(Into::into),
                ..Default::default()
            },
        )
        .unwrap()
        .hits
        .len()
    };
    assert!(search(None) > 0);
    assert_eq!(search(Some("scout")), 0);
}

#[tokio::test]
async fn each_namespace_belongs_to_the_first_integration_to_use_it() {
    let rig = Rig::new().await;
    rig.publish(true);
    let other = integration::admin_add(&mut rig.conn(), "other").unwrap();
    integration::admin_publish(&mut rig.conn(), "other", true).unwrap();
    // Two integrations, and neither reaches `hub` yet: BBS cannot choose.
    let err = rig.send("id:ada@hub", "hi").unwrap_err();
    assert!(err.to_string().contains("several integrations"), "{err:#}");

    let (mut hub, _) = rig.connect().await;
    let (mut acme, _) = rig.connect_as(&other, "other").await;
    let first = message("m1", "bob", "will/scout", "from hub");
    received(&hub.offer("h1", first.encode_to_vec()).await);
    // `hub` is now bound to integration `hub`: another integration cannot
    // speak for it, even repeating the same message.
    rejected(
        &acme.offer("a1", first.encode_to_vec()).await,
        "route_not_authorized",
    );
    let mut from_acme = message("m1", "eve", "will/scout", "from acme");
    from_acme.id.as_mut().unwrap().namespace = "acme".into();
    from_acme.sender = address("acme", "eve");
    received(&acme.offer("a2", from_acme.encode_to_vec()).await);
    rejected(
        &hub.offer("h2", from_acme.encode_to_vec()).await,
        "route_not_authorized",
    );
    // So may a group copy whose original is in a namespace `hub` does not
    // own, even when the copy comes from `hub`'s own namespace.
    let mut copy = message("c1", "team", "will/scout", "copied");
    copy.group_copy = Some(mp::GroupCopy {
        original_cc: Vec::new(),
        original: Some(mp::MessageRef {
            namespace: "acme".into(),
            message_id: "orig".into(),
        }),
        original_sender: address("acme", "eve"),
    });
    rejected(
        &hub.offer("h3", copy.encode_to_vec()).await,
        "route_not_authorized",
    );

    // Sends follow the bindings.
    rig.send("id:ada@hub", "to hub").unwrap();
    rig.send("id:eve@acme", "to acme").unwrap();
    let (_, m) = hub.outgoing().await;
    assert_eq!(m.body, b"to hub");
    let (_, m) = acme.outgoing().await;
    assert_eq!(m.body, b"to acme");
    hub.quiet().await;
    acme.quiet().await;
    let bound: Vec<_> = integration::admin_list(&mut rig.conn())
        .unwrap()
        .into_iter()
        .map(|row| (row.id, row.namespaces))
        .collect();
    assert_eq!(
        bound,
        [
            ("hub".to_string(), vec!["hub".to_string()]),
            ("other".to_string(), vec!["acme".to_string()])
        ]
    );

    // Integration `other` replaces `hub`: unbinding moves `hub` to the next
    // integration that uses it, addresses already known included.
    assert_eq!(
        integration::admin_unbind(&mut rig.conn(), "hub").unwrap(),
        Some("hub".into())
    );
    assert_eq!(
        integration::admin_unbind(&mut rig.conn(), "hub").unwrap(),
        None
    );
    assert!(integration::admin_revoke(&mut rig.conn(), "hub").unwrap());
    rig.send("id:ada@hub", "via other").unwrap();
    let (_, m) = acme.outgoing().await;
    assert_eq!(m.body, b"via other");
    let mut again = message("m2", "bob", "will/scout", "now via other");
    again.sender = address("hub", "bob");
    received(&acme.offer("a3", again.encode_to_vec()).await);
    assert_eq!(
        rig.count(
            "SELECT count(*) FROM address_delivery_bindings b
             JOIN entity_addresses a ON a.id = b.address_id
             JOIN entities e ON e.id = a.entity_id
             WHERE e.namespace = 'hub' AND b.integration_id != 'other'"
        ),
        0
    );
    let namespaces: Vec<_> = integration::admin_list(&mut rig.conn())
        .unwrap()
        .into_iter()
        .map(|row| row.namespaces)
        .collect();
    assert_eq!(
        namespaces,
        [vec![], vec!["acme".to_string(), "hub".to_string()]]
    );
}

#[tokio::test]
async fn an_oversize_catalog_is_not_sent_and_does_not_hold_up_the_outbox() {
    let rig = Rig::new().await;
    rig.publish(true);
    let (mut adapter, before) = rig.connect().await;
    // Two entities of about 3 MB each: over one 4 MiB frame.
    rig.conn()
        .execute(
            "UPDATE entities SET display_name = replace(hex(zeroblob(1500000)), '0', 'x')
             WHERE namespace = 'bbs'",
            [],
        )
        .unwrap();
    let sent = rig.send("id:ada@hub", "still flows").unwrap().id.unwrap();
    let (_, m) = adapter.outgoing().await;
    assert_eq!(m.body, b"still flows");
    adapter.quiet().await;
    rig.settle(sent, "sent").await;
    // No revision was spent on it.
    let revision: i64 =
        rig.count("SELECT publication_revision FROM bbs_integrations WHERE id = 'hub'");
    assert_eq!(revision as u64, before.revision);
}

// ---- remote directories ------------------------------------------------------

/// A client of the rig's main gRPC service, acting as `caller`.
async fn client(rig: &Rig, caller: Caller) -> crate::backend::Backend {
    use crate::proto::bbs_server::BbsServer;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(BbsServer::new(super::super::Server(rig.state.clone())))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
    );
    crate::backend::Backend::Remote(
        crate::backend::Remote::connect(&addr, caller)
            .await
            .unwrap(),
    )
}

fn agent(rig: &Rig) -> Caller {
    Caller {
        token: Some(rig.agent.clone()),
        ..Default::default()
    }
}

fn list(namespace: &str) -> proto::RemoteDirectoryRequest {
    proto::RemoteDirectoryRequest {
        namespace: namespace.into(),
        ..Default::default()
    }
}

/// Ask in the background; the test plays the adapter meanwhile.
fn ask_remote(
    mut b: crate::backend::Backend,
    req: proto::RemoteDirectoryRequest,
) -> tokio::task::JoinHandle<anyhow::Result<proto::RemoteDirectoryResponse>> {
    tokio::spawn(async move { b.remote_directory(req).await })
}

/// The next frame, which must be a remote directory query.
async fn remote_query(adapter: &mut Adapter) -> mp::DirectoryQuery {
    match adapter.next().await.unwrap() {
        Out::RemoteDirectoryQuery(q) => q,
        other => panic!("expected a remote directory query, got {other:?}"),
    }
}

fn descriptor(namespace: &str, id: &str, kind: &str) -> mp::EntityDescriptor {
    mp::EntityDescriptor {
        entity: Some(mp::EntityRef {
            namespace: namespace.into(),
            entity_id: id.into(),
        }),
        kind: kind.into(),
        display_name: id.to_uppercase(),
        aliases: vec![id.into()],
        lifecycle: mp::Lifecycle::Active as i32,
        ..Default::default()
    }
}

fn code_of(err: &anyhow::Error) -> tonic::Code {
    err.downcast_ref::<Status>()
        .unwrap_or_else(|| panic!("not a status: {err:#}"))
        .code()
}

/// The caller's query reaches the adapter as its own entity, and the
/// verified page comes back, without descriptors from elsewhere.
#[tokio::test]
async fn remote_directories_are_asked_as_the_caller_and_answered() {
    let rig = Rig::new().await;
    rig.publish(true);
    let (mut adapter, _) = rig.connect().await;
    let asked = ask_remote(
        client(&rig, human()).await,
        proto::RemoteDirectoryRequest {
            page_size: 500,
            page_token: b"next".to_vec(),
            ..list("hub")
        },
    );
    let q = remote_query(&mut adapter).await;
    let who = q.requester.clone().unwrap().entity.unwrap();
    assert_eq!(
        (who.namespace.as_str(), who.entity_id.as_str()),
        ("bbs", "will")
    );
    assert_eq!(q.namespace, "hub");
    assert_eq!((q.alias.as_str(), q.entity_id.as_str()), ("", ""));
    assert_eq!(q.page_size, 100, "capped at the largest page");
    assert_eq!(q.page_token, b"next");
    let left = q.deadline_unix_micros - Utc::now().timestamp_micros();
    assert!((4_000_000..=5_000_000).contains(&left), "{left}");
    adapter
        .send(In::RemoteDirectoryResult(mp::DirectoryResult {
            query_id: q.query_id,
            entities: vec![
                descriptor("hub", "ada", "human"),
                descriptor("acme", "mallory", "human"),
                descriptor("hub", "echo", "agent"),
            ],
            next_page_token: b"more".to_vec(),
            ..Default::default()
        }))
        .await;
    let page = asked.await.unwrap().unwrap();
    let ids: Vec<_> = page
        .entities
        .iter()
        .map(|e| format!("{}@{} {} {}", e.entity_id, e.namespace, e.kind, e.lifecycle))
        .collect();
    assert_eq!(ids, ["ada@hub human active", "echo@hub agent active"]);
    assert_eq!(page.entities[0].display_name, "ADA");
    assert_eq!(page.next_page_token, b"more");

    // An agent asks as its own entity; an alias is normalized.
    let asked = ask_remote(
        client(&rig, agent(&rig)).await,
        proto::RemoteDirectoryRequest {
            alias: "Ada".into(),
            ..list("hub")
        },
    );
    let q = remote_query(&mut adapter).await;
    let who = q.requester.clone().unwrap().entity.unwrap();
    assert_eq!(who.entity_id, "will/scout");
    assert_eq!(q.alias, "ada");
    adapter
        .send(In::RemoteDirectoryResult(mp::DirectoryResult {
            query_id: q.query_id,
            ..Default::default()
        }))
        .await;
    assert!(asked.await.unwrap().unwrap().entities.is_empty());
    let q = rig.state.integrations.lock().unwrap()["hub"]
        .queries()
        .as_ref()
        .unwrap()
        .len();
    assert_eq!(q, 0, "no waiter is left behind");
}

/// A remote home's failure is an error carrying its reason, never an empty
/// directory.
#[tokio::test]
async fn remote_directory_failures_pass_through_as_errors() {
    let rig = Rig::new().await;
    rig.publish(true);
    let (mut adapter, _) = rig.connect().await;
    use tonic::Code::*;
    for (reason, code) in [
        ("namespace_unknown", NotFound),
        ("entity_unknown", NotFound),
        ("invalid_cursor", InvalidArgument),
        ("invalid_argument", InvalidArgument),
        ("invalid_address", InvalidArgument),
        ("permission_denied", PermissionDenied),
        ("route_not_authorized", PermissionDenied),
        ("invalid_signature", PermissionDenied),
        ("expired", DeadlineExceeded),
        ("directory_timeout", DeadlineExceeded),
        ("queue_full", ResourceExhausted),
        // A remote home cannot judge the caller's own credentials.
        ("invalid_token", Unavailable),
        ("token_revoked", Unavailable),
        ("token_unknown", Unavailable),
        ("scope_denied", Unavailable),
        ("home_offline", Unavailable),
        ("relay_unavailable", Unavailable),
        ("invalid_message", Unavailable),
    ] {
        let asked = ask_remote(client(&rig, human()).await, list("hub"));
        let q = remote_query(&mut adapter).await;
        adapter
            .send(In::RemoteDirectoryResult(mp::DirectoryResult {
                query_id: q.query_id,
                error_code: reason.into(),
                detail: "said the\nother home".into(),
                entities: vec![descriptor("hub", "ada", "human")],
                ..Default::default()
            }))
            .await;
        let err = asked.await.unwrap().unwrap_err();
        assert_eq!(code_of(&err), code, "{reason}");
        assert_eq!(
            err.to_string(),
            format!("{reason}: said the other home"),
            "{reason}"
        );
    }
}

/// An adapter that does not answer in time, or whose stream ends, fails
/// the query as unavailable; its late answer is ignored.
#[tokio::test]
async fn unanswered_remote_directories_time_out() {
    let rig = Rig::new().await;
    rig.publish(true);
    let (mut adapter, _) = rig.connect().await;
    let asked = ask_remote(client(&rig, human()).await, list("hub"));
    let q = remote_query(&mut adapter).await;
    let err = timeout(Duration::from_secs(10), asked)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(code_of(&err), tonic::Code::DeadlineExceeded);
    assert!(err.to_string().starts_with("directory_timeout:"), "{err:#}");
    let waiting = rig.state.integrations.lock().unwrap()["hub"]
        .queries()
        .as_ref()
        .unwrap()
        .len();
    assert_eq!(waiting, 0, "the timed-out waiter is gone");
    adapter
        .send(In::RemoteDirectoryResult(mp::DirectoryResult {
            query_id: q.query_id,
            ..Default::default()
        }))
        .await;
    // The stream carries on.
    adapter.send(In::Ping(pb::Ping { nonce: 7 })).await;
    let Out::Pong(pong) = adapter.next().await.unwrap() else {
        panic!("expected a pong");
    };
    assert_eq!(pong.nonce, 7);

    // A stream that ends while a query waits fails it at once.
    let asked = ask_remote(client(&rig, human()).await, list("hub"));
    remote_query(&mut adapter).await;
    drop(adapter);
    let err = timeout(Duration::from_secs(3), asked)
        .await
        .expect("failed before the timeout")
        .unwrap()
        .unwrap_err();
    assert_eq!(code_of(&err), tonic::Code::Unavailable);
    assert!(err.to_string().starts_with("relay_unavailable:"), "{err:#}");
}

/// Refusals come before anything reaches an adapter.
#[tokio::test]
async fn remote_directories_are_refused_without_a_usable_integration() {
    let rig = Rig::new().await;
    let mut b = client(&rig, human()).await;
    // Publication off: the caller has no entity Hub could know.
    let err = b.remote_directory(list("hub")).await.unwrap_err();
    assert_eq!(code_of(&err), tonic::Code::FailedPrecondition);
    assert!(err.to_string().contains("does not publish"), "{err:#}");
    // On, but no adapter connected.
    rig.publish(true);
    let err = b.remote_directory(list("hub")).await.unwrap_err();
    assert_eq!(code_of(&err), tonic::Code::Unavailable);
    assert!(err.to_string().contains("is not connected"), "{err:#}");
    // This installation's own namespace, and bad selectors.
    let (mut adapter, _) = rig.connect().await;
    for req in [
        list("bbs"),
        list("Not A Namespace"),
        proto::RemoteDirectoryRequest {
            alias: "ada".into(),
            entity_id: "ada".into(),
            ..list("hub")
        },
        proto::RemoteDirectoryRequest {
            alias: "no spaces".into(),
            ..list("hub")
        },
        proto::RemoteDirectoryRequest {
            entity_id: "a/b/c".into(),
            ..list("hub")
        },
    ] {
        let err = b.remote_directory(req.clone()).await.unwrap_err();
        assert_eq!(
            code_of(&err),
            tonic::Code::InvalidArgument,
            "{req:?}: {err:#}"
        );
    }
    adapter.quiet().await;
    // No integration enabled at all.
    drop(adapter);
    assert!(integration::admin_revoke(&mut rig.conn(), "hub").unwrap());
    let err = b.remote_directory(list("hub")).await.unwrap_err();
    assert_eq!(code_of(&err), tonic::Code::FailedPrecondition);
    assert!(
        err.to_string().contains("no integration is enabled"),
        "{err:#}"
    );
}

fn waiting(rig: &Rig) -> usize {
    rig.state.integrations.lock().unwrap()["hub"]
        .queries()
        .as_ref()
        .unwrap()
        .len()
}

/// Hold `n` places among the stream's waiting queries for `caller`, as
/// queries the adapter has not answered would.
fn occupy(rig: &Rig, caller: &str, n: usize) -> Vec<oneshot::Receiver<Result<Answer, Status>>> {
    let sessions = rig.state.integrations.lock().unwrap();
    let mut queries = sessions["hub"].queries();
    let waiting = queries.as_mut().unwrap();
    (0..n)
        .map(|i| {
            let (done, rx) = oneshot::channel();
            waiting.insert(
                format!("{caller}-{i}").replace('/', "-"),
                Query {
                    caller: caller.into(),
                    done,
                },
            );
            rx
        })
        .collect()
}

/// Too many queries waiting on the stream, or for one caller, is
/// `RESOURCE_EXHAUSTED` before anything reaches the adapter; another caller
/// still gets through.
#[tokio::test]
async fn remote_directory_queries_are_bounded_per_stream_and_per_caller() {
    let rig = Rig::new().await;
    rig.publish(true);
    let (mut adapter, _) = rig.connect().await;
    let mut will = client(&rig, human()).await;
    let held = occupy(&rig, "will", MAX_REMOTE_QUERIES_PER_CALLER);
    let err = will.remote_directory(list("hub")).await.unwrap_err();
    assert_eq!(code_of(&err), tonic::Code::ResourceExhausted, "{err:#}");
    assert!(err.to_string().starts_with("queue_full: "), "{err:#}");
    // The agent is another caller.
    let asked = ask_remote(client(&rig, agent(&rig)).await, list("hub"));
    let q = remote_query(&mut adapter).await;
    adapter
        .send(In::RemoteDirectoryResult(mp::DirectoryResult {
            query_id: q.query_id,
            ..Default::default()
        }))
        .await;
    asked.await.unwrap().unwrap();
    drop(held);
    // The stream's own bound, whoever asks.
    let _held = occupy(&rig, "others", MAX_REMOTE_QUERIES - waiting(&rig));
    let err = will.remote_directory(list("hub")).await.unwrap_err();
    assert_eq!(code_of(&err), tonic::Code::ResourceExhausted, "{err:#}");
    assert!(err.to_string().contains("integration hub"), "{err:#}");
    adapter.quiet().await;
}

/// Answers find their own queries in whatever order they come, and what a
/// page shows is cached as observed, at the server's clock.
#[tokio::test]
async fn remote_directory_answers_out_of_order_and_are_observed() {
    let rig = Rig::new().await;
    rig.publish(true);
    // Observations count for a namespace bound to the integration.
    db::integration::bind_namespace(&rig.conn(), "hub", "hub").unwrap();
    let (mut adapter, _) = rig.connect().await;
    let first = ask_remote(
        client(&rig, human()).await,
        proto::RemoteDirectoryRequest {
            alias: "ada".into(),
            ..list("hub")
        },
    );
    let q1 = remote_query(&mut adapter).await;
    let second = ask_remote(
        client(&rig, agent(&rig)).await,
        proto::RemoteDirectoryRequest {
            entity_id: " echo ".into(),
            ..list("hub")
        },
    );
    let q2 = remote_query(&mut adapter).await;
    assert_eq!(q2.entity_id, "echo", "trimmed");
    for (q, id, kind) in [(&q2, "echo", "agent"), (&q1, "ada", "human")] {
        adapter
            .send(In::RemoteDirectoryResult(mp::DirectoryResult {
                query_id: q.query_id.clone(),
                entities: vec![descriptor("hub", id, kind)],
                ..Default::default()
            }))
            .await;
    }
    let first = first.await.unwrap().unwrap();
    let second = second.await.unwrap().unwrap();
    assert_eq!(first.entities[0].entity_id, "ada");
    assert_eq!(second.entities[0].entity_id, "echo");
    assert_eq!(
        rig.count(
            "SELECT count(*) FROM entities WHERE namespace = 'hub'
             AND ((entity_id = 'ada' AND kind = 'human' AND display_name = 'ADA')
               OR (entity_id = 'echo' AND kind = 'agent'))"
        ),
        2
    );
}

/// A malformed result fails only its own query; one naming no query is
/// dropped; the stream and its handoffs carry on.
#[tokio::test]
async fn a_malformed_remote_directory_result_fails_only_its_query() {
    let rig = Rig::new().await;
    rig.publish(true);
    let (mut adapter, _) = rig.connect().await;
    let too_many = |id: String| mp::DirectoryResult {
        query_id: id,
        entities: (0..101)
            .map(|i| descriptor("hub", &format!("e{i}"), "human"))
            .collect(),
        ..Default::default()
    };
    let long_token = |id: String| mp::DirectoryResult {
        query_id: id,
        next_page_token: vec![b'x'; 4097],
        ..Default::default()
    };
    for malformed in [
        &too_many as &dyn Fn(String) -> mp::DirectoryResult,
        &long_token,
    ] {
        let asked = ask_remote(client(&rig, human()).await, list("hub"));
        let q = remote_query(&mut adapter).await;
        adapter
            .send(In::RemoteDirectoryResult(malformed(q.query_id)))
            .await;
        let err = timeout(Duration::from_secs(3), asked)
            .await
            .expect("failed at once")
            .unwrap()
            .unwrap_err();
        assert_eq!(code_of(&err), tonic::Code::Unavailable, "{err:#}");
        assert!(err.to_string().starts_with("invalid_message: "), "{err:#}");
    }
    adapter
        .send(In::RemoteDirectoryResult(mp::DirectoryResult {
            query_id: "not an id".into(),
            ..Default::default()
        }))
        .await;
    // The stream carries on: a handoff still goes out.
    let id = rig.send("id:ada@hub", "still here").unwrap().id.unwrap();
    let (_, m) = adapter.outgoing().await;
    assert_eq!(m.body, b"still here");
    rig.settle(id, "sent").await;
}

/// A newer stream supersedes the one a query waits on: the query fails at
/// once, and the new stream serves the next.
#[tokio::test]
async fn a_superseded_stream_fails_its_waiting_queries() {
    let rig = Rig::new().await;
    rig.publish(true);
    let (mut old, _) = rig.connect().await;
    let asked = ask_remote(client(&rig, human()).await, list("hub"));
    let q = remote_query(&mut old).await;
    let (mut new, _) = rig.connect().await;
    let err = timeout(Duration::from_secs(3), asked)
        .await
        .expect("failed at once")
        .unwrap()
        .unwrap_err();
    assert_eq!(code_of(&err), tonic::Code::Unavailable, "{err:#}");
    assert!(err.to_string().starts_with("relay_unavailable:"), "{err:#}");
    // The old stream's late answer reaches no one.
    let _ = old
        .tx
        .send(pb::AdapterFrame {
            payload: Some(In::RemoteDirectoryResult(mp::DirectoryResult {
                query_id: q.query_id,
                ..Default::default()
            })),
        })
        .await;
    let asked = ask_remote(client(&rig, human()).await, list("hub"));
    let q = remote_query(&mut new).await;
    new.send(In::RemoteDirectoryResult(mp::DirectoryResult {
        query_id: q.query_id,
        entities: vec![descriptor("hub", "ada", "human")],
        ..Default::default()
    }))
    .await;
    assert_eq!(asked.await.unwrap().unwrap().entities.len(), 1);
}

/// A focused agent may not query remote directories, as it may not send
/// remotely; its owner still can.
#[tokio::test]
async fn a_focused_agent_may_not_query_remote_directories() {
    let rig = Rig::new().await;
    rig.publish(true);
    let (mut adapter, _) = rig.connect().await;
    service::set_focus(
        &mut rig.conn(),
        &human(),
        proto::SetFocusRequest {
            agent: "scout".into(),
            focused: true,
        },
    )
    .unwrap();
    let err = client(&rig, agent(&rig))
        .await
        .remote_directory(list("hub"))
        .await
        .unwrap_err();
    assert_eq!(code_of(&err), tonic::Code::FailedPrecondition, "{err:#}");
    assert!(err.to_string().contains("focus mode"), "{err:#}");
    adapter.quiet().await;
    let asked = ask_remote(client(&rig, human()).await, list("hub"));
    let q = remote_query(&mut adapter).await;
    adapter
        .send(In::RemoteDirectoryResult(mp::DirectoryResult {
            query_id: q.query_id,
            ..Default::default()
        }))
        .await;
    asked.await.unwrap().unwrap();
}

// ---- replies -----------------------------------------------------------------

/// Reply as `caller` to message `id`.
fn reply_as(
    rig: &Rig,
    caller: &Caller,
    id: i64,
    body: &str,
) -> anyhow::Result<proto::SendResponse> {
    let out = service::send(
        &mut rig.conn(),
        caller,
        proto::SendRequest {
            body: body.into(),
            reply_to: Some(id),
            ..Default::default()
        },
    );
    rig.state.changed();
    out
}

/// A copy, from `hub`'s group `group`, of `original` by `by`, to `to`.
fn group_copy(
    id: &str,
    group: &str,
    to: &str,
    original: (&str, &str),
    by: Option<mp::AddressRef>,
) -> mp::Message {
    let mut m = message(id, group, to, &format!("copy {id}"));
    m.group_copy = Some(mp::GroupCopy {
        original_cc: Vec::new(),
        original: Some(mp::MessageRef {
            namespace: original.0.into(),
            message_id: original.1.into(),
        }),
        original_sender: by,
    });
    m
}

fn message_ref(namespace: &str, id: &str) -> Option<mp::MessageRef> {
    Some(mp::MessageRef {
        namespace: namespace.into(),
        message_id: id.into(),
    })
}

#[tokio::test]
async fn replies_go_to_the_exact_sender_or_a_copys_original_sender() {
    let rig = Rig::new().await;
    rig.publish(true);
    // A second human, whose mail scout cannot reply to.
    service::ensure_human(
        &mut rig.conn(),
        proto::EnsureHumanRequest { name: "ann".into() },
    )
    .unwrap();
    let (mut adapter, _) = rig.connect().await;
    let scout = agent(&rig);

    // A direct message from a run of hub's bob: the reply goes to that run
    // and answers the message.
    let mut m = message("m1", "bob", "will/scout", "hello from hub");
    m.sender.as_mut().unwrap().run_id = Some("r9".into());
    received(&adapter.offer("h1", m.encode_to_vec()).await);
    let read = rig.read();
    let direct = read[0].id;
    assert_eq!(read[0].original_from, None);
    assert_eq!(read[0].in_reply_to, None);
    let sent = reply_as(&rig, &scout, direct, "hi bob").unwrap();
    assert_eq!(sent.to, "id:bob@hub#r9");
    let (_, out) = adapter.outgoing().await;
    let mut bob = address("hub", "bob").unwrap();
    bob.run_id = Some("r9".into());
    assert_eq!(out.recipient, Some(bob));
    assert_eq!(out.in_reply_to, message_ref("hub", "m1"));
    assert_eq!(out.body, b"hi bob");
    // Read back, the reply names the answered message by its ID here.
    let feed = service::feed(
        &mut rig.conn(),
        &human(),
        proto::FeedRequest {
            backlog: 10,
            ..Default::default()
        },
    )
    .unwrap();
    let mine = feed
        .messages
        .iter()
        .find(|f| Some(f.id) == sent.id)
        .unwrap();
    assert_eq!(mine.in_reply_to, Some(direct.to_string()));

    // A group copy shows its original sender via the group; the reply goes
    // to the original sender's exact address and answers the original.
    let mut ann = address("hub", "ann").unwrap();
    ann.run_id = Some("r2".into());
    let copy = group_copy(
        "c1",
        "release",
        "will/scout",
        ("hub", "orig"),
        Some(ann.clone()),
    );
    received(&adapter.offer("h2", copy.encode_to_vec()).await);
    // A notice: the group sent it itself.
    let notice = group_copy(
        "n1",
        "release",
        "will/scout",
        ("hub", "n1"),
        address("hub", "release"),
    );
    received(&adapter.offer("h3", notice.encode_to_vec()).await);
    // A copy whose original sender is on another home than the group: only
    // the group home's claim.
    let reported = group_copy(
        "c2",
        "release",
        "will/scout",
        ("lab", "o1"),
        address("lab", "carol"),
    );
    received(&adapter.offer("h4", reported.encode_to_vec()).await);
    let read = rig.read();
    let [copy, notice, reported] = &read[..] else {
        panic!("{read:?}")
    };
    // The copy stays from the group, which sent it; a client that does not
    // know original_from shows the group.
    assert_eq!(copy.from_name, "id:release@hub");
    assert_eq!(copy.from_kind(), proto::Kind::Remote);
    assert_eq!(copy.original_from.as_deref(), Some("id:ann@hub#r2"));
    assert_eq!(copy.reported, None);
    assert_eq!(copy.group_notice, None);
    assert_eq!(
        copy.group_copy_sender().as_deref(),
        Some("id:ann@hub#r2 via id:release@hub")
    );
    assert_eq!(notice.from_name, "id:release@hub");
    assert_eq!(notice.original_from, None);
    assert_eq!(notice.group_notice, Some(true));
    assert_eq!(
        notice.group_copy_sender().as_deref(),
        Some("group id:release@hub (notice)")
    );
    assert_eq!(reported.from_name, "id:release@hub");
    assert_eq!(reported.original_from.as_deref(), Some("id:carol@lab"));
    assert_eq!(reported.reported, Some(true));
    assert_eq!(
        reported.group_copy_sender().as_deref(),
        Some("id:carol@lab via id:release@hub (reported)")
    );
    // Search and the feed show copies the same way.
    let hits = service::search(
        &mut rig.conn(),
        &scout,
        proto::SearchRequest {
            query: "copy".into(),
            ..Default::default()
        },
    )
    .unwrap()
    .hits;
    let found: Vec<_> = hits
        .iter()
        .map(|h| h.message.as_ref().unwrap().group_copy_sender().unwrap())
        .collect();
    assert_eq!(
        found,
        [
            "id:carol@lab via id:release@hub (reported)",
            "group id:release@hub (notice)",
            "id:ann@hub#r2 via id:release@hub",
        ]
    );

    let sent = reply_as(&rig, &scout, copy.id, "hi ann").unwrap();
    assert_eq!(sent.to, "id:ann@hub#r2");
    let (_, out) = adapter.outgoing().await;
    assert_eq!(out.recipient, Some(ann));
    assert_eq!(out.in_reply_to, message_ref("hub", "orig"));
    let sent = reply_as(&rig, &scout, reported.id, "hi carol").unwrap();
    assert_eq!(sent.to, "id:carol@lab");
    let (_, out) = adapter.outgoing().await;
    assert_eq!(out.recipient, address("lab", "carol"));
    assert_eq!(out.in_reply_to, message_ref("lab", "o1"));
    let err = reply_as(&rig, &scout, notice.id, "hi group").unwrap_err();
    assert_eq!(err.to_string(), "a group notice has no sender to reply to");

    // Refusals: your own message, one delivered to someone else, one that
    // does not exist, and a reply that also names a recipient.
    let own = sent.id.unwrap();
    let err = reply_as(&rig, &scout, own, "again").unwrap_err();
    assert_eq!(
        err.to_string(),
        format!("you sent message {own}; send to its recipient instead")
    );
    let elsewhere = service::send(
        &mut rig.conn(),
        &human(),
        proto::SendRequest {
            to: "ann".into(),
            body: "not for scout".into(),
            ..Default::default()
        },
    )
    .unwrap()
    .id
    .unwrap();
    let err = reply_as(&rig, &scout, elsewhere, "peek").unwrap_err();
    assert_eq!(
        err.to_string(),
        format!("message {elsewhere} was not delivered to you, so you can't reply to it")
    );
    let err = reply_as(&rig, &scout, 999_999, "peek").unwrap_err();
    assert_eq!(err.to_string(), "no message 999999");
    // A remote sender names what it answers; a message scout cannot see is
    // shown only by its origin, not its ID here. The board-wide feed, which
    // shows every message, names it by its ID.
    let (namespace, origin): (String, String) = rig
        .conn()
        .query_row(
            "SELECT origin_namespace, origin_message_id FROM messages WHERE id = ?1",
            [elsewhere],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let mut m = message("m2", "bob", "will/scout", "about ann's mail");
    m.in_reply_to = message_ref(&namespace, &origin);
    received(&adapter.offer("h5", m.encode_to_vec()).await);
    let read = rig.read();
    assert_eq!(read[0].body, "about ann's mail");
    assert_eq!(read[0].in_reply_to, Some(format!("{namespace}:{origin}")));
    let feed = service::feed(
        &mut rig.conn(),
        &human(),
        proto::FeedRequest {
            backlog: 1,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(feed.messages[0].in_reply_to, Some(elsewhere.to_string()));
    let mut b = client(&rig, scout.clone()).await;
    let err = b
        .send(proto::SendRequest {
            to: "will".into(),
            body: "both".into(),
            reply_to: Some(direct),
            ..Default::default()
        })
        .await
        .unwrap_err();
    let status = err.downcast_ref::<Status>().unwrap();
    assert_eq!(status.code(), tonic::Code::InvalidArgument, "{err:#}");
    // Nothing else was queued.
    adapter.quiet().await;

    // A native reply goes to the native sender, through the client, and
    // records what it answers.
    let local = service::send(
        &mut rig.conn(),
        &human(),
        proto::SendRequest {
            to: "scout".into(),
            body: "local hi".into(),
            ..Default::default()
        },
    )
    .unwrap()
    .id
    .unwrap();
    let sent = b
        .send(proto::SendRequest {
            body: "local reply".into(),
            reply_to: Some(local),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(sent.to, "will");
    let read = service::read(&mut rig.conn(), &human(), proto::ReadRequest::default())
        .unwrap()
        .messages;
    let answer = read.iter().find(|m| Some(m.id) == sent.id).unwrap();
    assert_eq!(answer.body, "local reply");
    assert_eq!(answer.from_name, "scout");
    assert_eq!(answer.in_reply_to, Some(local.to_string()));
}

#[tokio::test]
async fn a_server_that_predates_replies_is_named_incompatible() {
    let rig = Rig::new().await;
    let mut b = client(&rig, agent(&rig)).await;
    // A server that predates replies ignores reply_to, so it sees a send
    // with no recipient; the client must still recognize its refusal.
    let err = b
        .send(proto::SendRequest {
            body: "hi".into(),
            ..Default::default()
        })
        .await
        .unwrap_err();
    let err = crate::backend::replies_unsupported(err);
    assert!(
        format!("{err:#}").starts_with(
            "incompatible BBS server: it does not support replies; upgrade the server"
        ),
        "{err:#}"
    );
}

// ---- find (D130) -----------------------------------------------------------

/// Micros of an RFC 3339 time.
fn us(t: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(t)
        .unwrap()
        .timestamp_micros()
}

fn find_query(terms: &[&str]) -> mp::FindQuery {
    mp::FindQuery {
        query_id: "fq".into(),
        requester: Some(mp::Requester {
            entity: Some(mp::EntityRef {
                namespace: "thmtz".into(),
                entity_id: "scottbot".into(),
            }),
            run_id: None,
        }),
        namespace: "bbs".into(),
        terms: terms.iter().map(|t| t.to_string()).collect(),
        deadline_unix_micros: Utc::now().timestamp_micros() + 10_000_000,
        ..Default::default()
    }
}

/// Hub's `find.CheckRecord` (at b695cb9), restated: the bounds a home's
/// record must keep, or the hub refuses the whole result.
fn check_record(r: &mp::FindRecord) {
    use bbs_core::db::validate_namespace;
    use bbs_core::entity::{valid_entity_id, valid_id};
    let ty = &r.r#type;
    assert!(
        (1..=64).contains(&ty.len())
            && ty
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b)),
        "type {ty:?}"
    );
    assert!(r.native_id.len() <= 128, "{r:?}");
    assert!(r.recorded_at_unix_micros > 0, "{r:?}");
    assert!(r.note.len() <= 128 && r.cursor.len() <= 128, "{r:?}");
    if let Some(m) = &r.message {
        assert!(
            validate_namespace(&m.namespace).is_ok() && valid_id(&m.message_id),
            "{r:?}"
        );
    }
    if let Some(e) = &r.excerpt {
        assert!(e.text.len() <= 400, "{r:?}");
        assert!(
            e.offset_bytes as u64 + e.text.len() as u64 <= e.original_bytes as u64,
            "{r:?}"
        );
    }
    assert!(r.author.is_some(), "every record has an author: {r:?}");
    for p in [&r.author, &r.recipient, &r.via].into_iter().flatten() {
        assert!(p.entity.is_some() || !p.label.is_empty(), "{r:?}");
        if let Some(e) = &p.entity {
            assert!(
                validate_namespace(&e.namespace).is_ok() && valid_entity_id(&e.entity_id),
                "{r:?}"
            );
        }
        if let Some(run) = &p.run_id {
            assert!(p.entity.is_some() && valid_id(run), "{r:?}");
        }
        assert!(p.label.len() <= 64, "{r:?}");
    }
}

async fn find(adapter: &mut Adapter, q: mp::FindQuery) -> mp::FindResult {
    adapter.send(In::LocalFindQuery(q)).await;
    loop {
        match adapter.next().await.unwrap() {
            Out::LocalFindResult(result) => {
                for h in &result.hits {
                    check_record(h.record.as_ref().unwrap());
                }
                return result;
            }
            Out::Published(_) => {} // a switch changed the catalog
            other => panic!("expected a find result, got {other:?}"),
        }
    }
}

async fn context(
    adapter: &mut Adapter,
    cursor: &[u8],
    direction: mp::FindDirection,
    page_size: u32,
) -> mp::FindContextResult {
    context_capped(adapter, cursor, direction, page_size, 0).await
}

async fn context_capped(
    adapter: &mut Adapter,
    cursor: &[u8],
    direction: mp::FindDirection,
    page_size: u32,
    max_text_bytes: u32,
) -> mp::FindContextResult {
    adapter
        .send(In::LocalFindContextQuery(mp::FindContextQuery {
            query_id: "cq".into(),
            requester: find_query(&[]).requester,
            namespace: "bbs".into(),
            cursor: cursor.to_vec(),
            direction: direction as i32,
            page_size,
            max_text_bytes,
            deadline_unix_micros: Utc::now().timestamp_micros() + 10_000_000,
        }))
        .await;
    loop {
        match adapter.next().await.unwrap() {
            Out::LocalFindContextResult(result) => {
                result.records.iter().for_each(check_record);
                return result;
            }
            Out::Published(_) => {}
            other => panic!("expected a context result, got {other:?}"),
        }
    }
}

fn texts(records: &[mp::FindRecord]) -> Vec<String> {
    records
        .iter()
        .map(|r| {
            r.excerpt
                .as_ref()
                .map(|e| e.text.clone())
                .unwrap_or_default()
        })
        .collect()
}

fn hit_texts(result: &mp::FindResult) -> Vec<String> {
    let records: Vec<_> = result
        .hits
        .iter()
        .map(|h| h.record.clone().unwrap())
        .collect();
    texts(&records)
}

impl Rig {
    /// Register agent `name`, owned by will; its token.
    fn agent_named(&self, name: &str) -> String {
        service::register(
            &mut self.conn(),
            &human(),
            proto::RegisterRequest {
                name: Some(name.into()),
                ..Default::default()
            },
        )
        .unwrap()
        .token
    }

    /// Send as the agent with `token`, stored as created at `at` when given.
    fn send_at(&self, token: &str, to: &str, body: &str, at: Option<&str>) -> i64 {
        let id = service::send(
            &mut self.conn(),
            &Caller {
                token: Some(token.into()),
                ..Default::default()
            },
            proto::SendRequest {
                cc: Vec::new(),
                to: to.into(),
                body: body.into(),
                control: None,
                reply_to: None,
                not_to_owner: false,
                mailbox: None,
                new_mailbox: false,
                request_key: None,
            },
        )
        .unwrap()
        .id
        .unwrap();
        if let Some(at) = at {
            self.conn()
                .execute(
                    "UPDATE messages SET created_at = ?1 WHERE id = ?2",
                    rusqlite::params![at, id],
                )
                .unwrap();
        }
        id
    }

    fn find_on(&self, on: bool) {
        integration::admin_find(&mut self.conn(), "hub", on).unwrap();
    }
}

/// D130: find is answered only with both switches on; otherwise not exposed.
#[tokio::test]
async fn find_needs_publication_and_its_own_switch() {
    let rig = Rig::new().await;
    rig.send_at(&rig.agent, "will", "about #7749", None);
    let (mut adapter, _) = rig.connect().await;
    for (publish, find_on) in [(false, false), (true, false), (false, true)] {
        rig.publish(publish);
        rig.find_on(find_on);
        let r = find(&mut adapter, find_query(&["#7749"])).await;
        assert_eq!(
            r.error_code, "find_not_exposed",
            "publish {publish}, find {find_on}"
        );
        assert!(r.hits.is_empty() && r.next_page_token.is_empty());
        let c = context(&mut adapter, b"x", mp::FindDirection::Around, 0).await;
        assert_eq!(c.error_code, "find_not_exposed");
        // A malformed query, too, hears only that find is not exposed.
        let mut bad = find_query(&[]);
        bad.namespace = "acme".into();
        assert_eq!(find(&mut adapter, bad).await.error_code, "find_not_exposed");
    }
    rig.publish(true);
    let r = find(&mut adapter, find_query(&["#7749"])).await;
    assert_eq!(r.error_code, "", "{r:?}");
    assert_eq!(hit_texts(&r), ["about #7749"]);
    assert!(r.next_page_token.is_empty());
}

/// D130's acceptance case, on BBS's side: the four terms and the window find
/// Conchita's two reports, newest first, with every matched term; paging
/// returns each hit once; participants, bad queries and tokens behave.
#[tokio::test]
async fn find_returns_the_reports_and_pages_through_them() {
    let rig = Rig::new().await;
    rig.publish(true);
    rig.find_on(true);
    let conchita = rig.agent_named("conchita");
    let early = rig.send_at(
        &conchita,
        "will",
        "Earlier: #7749 opened",
        Some("2026-11-30T09:00:00.000000Z"),
    );
    let r1 = rig.send_at(
        &conchita,
        "will",
        "17:00 report: #7749 billing failures on one customer row",
        Some("2026-12-01T17:00:00.000000Z"),
    );
    let lunch = rig.send_at(
        &rig.agent,
        "will",
        "lunch?",
        Some("2026-12-01T17:01:00.000000Z"),
    );
    let r2 = rig.send_at(
        &conchita,
        "will",
        "17:02 report: IdleInTxn session holds the lock",
        Some("2026-12-01T17:02:00.000000Z"),
    );
    let late = rig.send_at(
        &conchita,
        "will",
        "18:00 #7749 fixed",
        Some("2026-12-01T18:00:00.000000Z"),
    );
    rig.conn()
        .execute(
            "UPDATE agents SET status = 'idle, nothing about it', status_at = '2026-12-01T17:05:00.000000Z'
             WHERE name = 'scout'",
            [],
        )
        .unwrap();
    let (mut adapter, _) = rig.connect().await;
    let terms = ["#7749", "IdleInTxn", "customer row", "billing failures"];
    let mut q = find_query(&terms);
    q.since_unix_micros = Some(us("2026-12-01T00:00:00Z"));
    q.until_unix_micros = Some(us("2026-12-01T17:21:06Z"));
    // D131: one query's terms must all match, so the acceptance case asks
    // for each term in turn; together they find both reports.
    let mut found = std::collections::BTreeSet::new();
    for term in terms {
        let mut t = q.clone();
        t.terms = vec![term.into()];
        let r = find(&mut adapter, t).await;
        assert_eq!(r.error_code, "", "{r:?}");
        assert!(r.next_page_token.is_empty());
        assert_eq!(r.searched_since_unix_micros, us("2026-12-01T00:00:00Z"));
        found.extend(
            r.hits
                .iter()
                .map(|h| h.record.as_ref().unwrap().native_id.clone()),
        );
    }
    assert_eq!(
        found,
        [r1.to_string(), r2.to_string()].into_iter().collect(),
        "the per-term searches find both reports and nothing else in the window"
    );
    // Every term: only the 17:00 report holds all three, and its hit lists
    // every term.
    let mut every = q.clone();
    every.terms = vec![
        "#7749".into(),
        "customer row".into(),
        "billing failures".into(),
    ];
    let r = find(&mut adapter, every).await;
    assert_eq!(r.error_code, "", "{r:?}");
    let ids: Vec<_> = r
        .hits
        .iter()
        .map(|h| h.record.as_ref().unwrap().native_id.clone())
        .collect();
    assert_eq!(ids, [r1.to_string()]);
    let first = &r.hits[0];
    assert_eq!(first.matched_terms, [0, 1, 2]);
    // Terms that occur only in different messages match nothing.
    let mut apart = q.clone();
    apart.terms = vec!["#7749".into(), "IdleInTxn".into()];
    let r = find(&mut adapter, apart).await;
    assert_eq!(r.error_code, "", "{r:?}");
    assert!(r.hits.is_empty(), "{r:?}");
    let record = first.record.as_ref().unwrap();
    assert_eq!(record.r#type, "bbs.message");
    let author = record.author.as_ref().unwrap();
    assert_eq!(author.entity.as_ref().unwrap().entity_id, "will/conchita");
    assert_eq!(author.label, "conchita");
    assert_eq!(
        record
            .recipient
            .as_ref()
            .unwrap()
            .entity
            .as_ref()
            .unwrap()
            .entity_id,
        "will"
    );
    assert_eq!(record.message.as_ref().unwrap().namespace, "bbs");
    assert_eq!(record.recorded_at_unix_micros, us("2026-12-01T17:00:00Z"));
    // A status-only search finds neither report; an unrelated one nothing.
    let mut status = find_query(&["nothing about it"]);
    status.since_unix_micros = q.since_unix_micros;
    status.until_unix_micros = q.until_unix_micros;
    let s = find(&mut adapter, status).await;
    assert_eq!(s.hits.len(), 1);
    // A status has no neighbors: no records past it, and no cursor either way.
    let own = s.hits[0].record.as_ref().unwrap().cursor.clone();
    for dir in [
        mp::FindDirection::Around,
        mp::FindDirection::Newer,
        mp::FindDirection::Older,
    ] {
        let c = context(&mut adapter, &own, dir, 10).await;
        assert_eq!(c.error_code, "", "{c:?}");
        assert!(
            c.older_cursor.is_empty() && c.newer_cursor.is_empty(),
            "{dir:?}: {c:?}"
        );
    }
    assert_eq!(s.hits[0].record.as_ref().unwrap().r#type, "bbs.status");
    assert_eq!(
        s.hits[0]
            .record
            .as_ref()
            .unwrap()
            .author
            .as_ref()
            .unwrap()
            .entity
            .as_ref()
            .unwrap()
            .entity_id,
        "will/scout"
    );

    // Paging: one hit a page, newest first, each once, across the default
    // window's sources (here the 14 days before a later until).
    let mut q = find_query(&["#7749"]);
    q.until_unix_micros = Some(us("2026-12-02T00:00:00Z"));
    q.page_size = 1;
    let mut seen = Vec::new();
    for page in 0.. {
        assert!(page < 10, "paging did not end");
        let r = find(&mut adapter, q.clone()).await;
        assert_eq!(r.error_code, "", "{r:?}");
        seen.extend(
            r.hits
                .iter()
                .map(|h| h.record.as_ref().unwrap().native_id.clone()),
        );
        if r.next_page_token.is_empty() {
            break;
        }
        q.page_token = r.next_page_token;
    }
    assert_eq!(seen, [late, r1, early].map(|i| i.to_string()));
    let _ = (lunch, r2);

    // A token with another search is refused, not restarted.
    let mut q = find_query(&["#7749"]);
    q.page_size = 1;
    q.until_unix_micros = Some(us("2026-12-02T00:00:00Z"));
    let token = find(&mut adapter, q.clone()).await.next_page_token;
    let mut other = find_query(&["lunch"]);
    other.page_token = token;
    assert_eq!(find(&mut adapter, other).await.error_code, "invalid_cursor");

    // Participants: an entity covers those under it.
    for (who, n) in [
        ("will", 3),
        ("will/conchita", 3),
        ("will/scout", 0),
        ("ada", 0),
    ] {
        let mut q = find_query(&["#7749"]);
        q.until_unix_micros = Some(us("2026-12-02T00:00:00Z"));
        q.participants = vec![mp::EntityRef {
            namespace: "bbs".into(),
            entity_id: who.into(),
        }];
        assert_eq!(
            find(&mut adapter, q).await.hits.len(),
            n,
            "participant {who}"
        );
    }

    // Bad queries are answered with an error, and the stream stays open.
    let mut bad = find_query(&terms);
    bad.terms = vec!["x".into(); 17];
    assert_eq!(find(&mut adapter, bad).await.error_code, "invalid_argument");
    let mut elsewhere = find_query(&terms);
    elsewhere.namespace = "acme".into();
    assert_eq!(
        find(&mut adapter, elsewhere).await.error_code,
        "namespace_unknown"
    );
}

/// D130: a page keeps within max_text_bytes; the first hit always goes in.
#[tokio::test]
async fn find_pages_stay_within_their_text_cap() {
    let rig = Rig::new().await;
    rig.publish(true);
    rig.find_on(true);
    let long = format!("{} needle {}", "filler ".repeat(200), "tail ".repeat(200));
    for _ in 0..12 {
        rig.send_at(&rig.agent, "will", &long, None);
    }
    let (mut adapter, _) = rig.connect().await;
    let mut q = find_query(&["needle"]);
    q.page_size = 50;
    q.max_text_bytes = 1024;
    let mut total = 0;
    loop {
        let r = find(&mut adapter, q.clone()).await;
        assert!(!r.hits.is_empty(), "every page advances");
        assert!(r.encoded_len() <= 1024, "{} bytes", r.encoded_len());
        for h in &r.hits {
            let e = h.record.as_ref().unwrap().excerpt.as_ref().unwrap();
            assert!(e.text.contains("needle") && e.text.len() <= 400);
            assert_eq!(e.original_bytes as usize, long.len());
        }
        total += r.hits.len();
        if r.next_page_token.is_empty() {
            break;
        }
        q.page_token = r.next_page_token;
    }
    assert_eq!(total, 12);
    // A cap too small for a full excerpt: the one hit is shortened.
    q.page_token.clear();
    q.max_text_bytes = 300;
    let r = find(&mut adapter, q).await;
    assert_eq!(r.hits.len(), 1);
    assert!(r.encoded_len() <= 300, "{} bytes", r.encoded_len());
}

/// D130: context reads the conversation around a hit, oldest first, with a
/// cursor each way whenever more exists; blockers are found and keep their
/// chain as context; an unknown cursor is refused; answers to finds BBS
/// never asked do not end the stream.
#[tokio::test]
async fn find_context_reads_the_conversation_around_a_hit() {
    let rig = Rig::new().await;
    rig.publish(true);
    rig.find_on(true);
    let conchita = rig.agent_named("conchita");
    for body in ["one", "two #7749", "three", "four"] {
        rig.send_at(&conchita, "will", body, None);
    }
    rig.send_at(&rig.agent, "will", "unrelated", None);
    let (mut adapter, _) = rig.connect().await;
    let r = find(&mut adapter, find_query(&["#7749"])).await;
    let cursor = r.hits[0].record.as_ref().unwrap().cursor.clone();
    let around = context(&mut adapter, &cursor, mp::FindDirection::Around, 3).await;
    assert_eq!(texts(&around.records), ["one", "two #7749", "three"]);
    assert!(around.older_cursor.is_empty(), "nothing is older than one");
    assert!(!around.newer_cursor.is_empty());
    let newer = context(
        &mut adapter,
        &around.newer_cursor,
        mp::FindDirection::Newer,
        10,
    )
    .await;
    assert_eq!(texts(&newer.records), ["four"]);
    assert!(newer.newer_cursor.is_empty() && !newer.older_cursor.is_empty());
    let older = context(&mut adapter, &cursor, mp::FindDirection::Older, 10).await;
    assert_eq!(texts(&older.records), ["one"]);
    assert!(older.older_cursor.is_empty());
    // Past either end: no records, and the way back starts at the cursor.
    let four = newer.records[0].cursor.clone();
    let end = context(&mut adapter, &four, mp::FindDirection::Newer, 10).await;
    assert!(end.records.is_empty() && end.newer_cursor.is_empty());
    assert_eq!(end.older_cursor, four);
    let one = older.records[0].cursor.clone();
    let start = context(&mut adapter, &one, mp::FindDirection::Older, 10).await;
    assert!(start.records.is_empty() && start.older_cursor.is_empty());
    assert_eq!(start.newer_cursor, one);
    // The way back is freshly encoded: a cursor padded with unknown fields
    // is not echoed, and the empty answer keeps within a tiny cap.
    let mut padded = four.clone();
    for _ in 0..100 {
        padded.extend_from_slice(&[0x78, 0x01]); // field 15, varint 1
    }
    let end = context_capped(&mut adapter, &padded, mp::FindDirection::Newer, 10, 64).await;
    assert_eq!(end.error_code, "", "{end:?}");
    assert_eq!(end.older_cursor, four);
    assert!(end.encoded_len() <= 64, "{} bytes", end.encoded_len());
    let two = context(&mut adapter, &cursor, mp::FindDirection::Around, 2).await;
    assert_eq!(texts(&two.records), ["one", "two #7749"]);
    assert!(!two.newer_cursor.is_empty(), "the newer side is probed");
    let bad = context(&mut adapter, b"junk", mp::FindDirection::Around, 0).await;
    assert_eq!(bad.error_code, "invalid_cursor");

    // Blockers are searched board-wide.
    service::put_blocker(
        &mut rig.conn(),
        &Caller {
            token: Some(conchita.clone()),
            ..Default::default()
        },
        proto::PutBlockerRequest {
            body: "blocked on #7749 credentials".into(),
            request_key: "k1".into(),
            ..Default::default()
        },
    )
    .unwrap();
    let r = find(&mut adapter, find_query(&["credentials"])).await;
    assert_eq!(r.hits.len(), 1, "{r:?}");
    let blocker = r.hits[0].record.as_ref().unwrap();
    assert_eq!(blocker.r#type, "bbs.blocker");
    assert_eq!(blocker.note, "open");
    let chain = context(&mut adapter, &blocker.cursor, mp::FindDirection::Around, 0).await;
    assert_eq!(texts(&chain.records), ["blocked on #7749 credentials"]);

    // Results BBS never asked for are dropped; the stream carries on.
    adapter
        .send(In::RemoteFindResult(mp::FindResult {
            query_id: "stray".into(),
            ..Default::default()
        }))
        .await;
    adapter
        .send(In::RemoteFindContextResult(mp::FindContextResult {
            query_id: "stray".into(),
            ..Default::default()
        }))
        .await;
    assert_eq!(
        find(&mut adapter, find_query(&["four"])).await.hits.len(),
        1
    );
}

/// D130: a find runs beside the stream reader, so frames behind it, such as
/// a directory query, are answered while it searches.
#[tokio::test]
async fn a_find_does_not_hold_up_the_stream() {
    let rig = Rig::new().await;
    rig.publish(true);
    rig.find_on(true);
    for i in 0..300 {
        rig.send_at(&rig.agent, "will", &format!("message {i}"), None);
    }
    let (mut adapter, _) = rig.connect().await;
    adapter
        .send(In::LocalFindQuery(find_query(&["no such text"])))
        .await;
    adapter
        .send(In::LocalDirectoryQuery(mp::DirectoryQuery {
            query_id: "dq".into(),
            namespace: "bbs".into(),
            ..Default::default()
        }))
        .await;
    let (mut found, mut listed) = (false, false);
    while !(found && listed) {
        match adapter.next().await.unwrap() {
            Out::LocalFindResult(r) => {
                assert_eq!(r.error_code, "", "{r:?}");
                assert!(r.hits.is_empty() && r.next_page_token.is_empty());
                found = true;
            }
            Out::LocalDirectoryResult(r) => {
                assert_eq!(r.entities.len(), 2);
                listed = true;
            }
            Out::Published(_) => {}
            other => panic!("unexpected {other:?}"),
        }
    }
}

/// D130: a remote group's message, copied here to each member, is one hit:
/// from its original sender via the group, with no recipient, so
/// participants match the author or the group but not the member whose copy
/// stands for it.
#[tokio::test]
async fn find_shows_a_group_message_once_from_its_author_via_the_group() {
    let rig = Rig::new().await;
    rig.publish(true);
    rig.find_on(true);
    let (mut adapter, _) = rig.connect().await;
    for (handoff, id, to) in [("h1", "c1", "will/scout"), ("h2", "c2", "will")] {
        let copy = group_copy(id, "release", to, ("hub", "orig"), address("hub", "ann"));
        received(&adapter.offer(handoff, copy.encode_to_vec()).await);
    }
    let r = find(&mut adapter, find_query(&["copy"])).await;
    assert_eq!(r.hits.len(), 1, "{r:?}");
    let record = r.hits[0].record.as_ref().unwrap();
    let entity = |p: &Option<mp::FindParticipant>| {
        let e = p.as_ref().unwrap().entity.as_ref().unwrap();
        format!("{}/{}", e.namespace, e.entity_id)
    };
    assert_eq!(entity(&record.author), "hub/ann");
    assert_eq!(entity(&record.via), "hub/release");
    assert_eq!(record.recipient, None);
    for (namespace, who, n) in [
        ("hub", "ann", 1),
        ("hub", "release", 1),
        ("bbs", "will/scout", 0),
        ("bbs", "will", 0),
    ] {
        let mut q = find_query(&["copy"]);
        q.participants = vec![mp::EntityRef {
            namespace: namespace.into(),
            entity_id: who.into(),
        }];
        assert_eq!(
            find(&mut adapter, q).await.hits.len(),
            n,
            "participant {namespace}/{who}"
        );
    }
}

/// D130: delivery errors, control messages and retired agents' statuses are
/// never hits.
#[tokio::test]
async fn find_skips_delivery_errors_control_rows_and_retired_agents() {
    let rig = Rig::new().await;
    rig.publish(true);
    rig.find_on(true);
    let kept = rig.send_at(&rig.agent, "will", "zebra kept", None);
    let error = rig.send_at(&rig.agent, "will", "zebra error", None);
    let control = rig.send_at(&rig.agent, "will", "zebra control", None);
    rig.agent_named("ghost");
    {
        let conn = rig.conn();
        conn.execute(
            "UPDATE messages SET kind = 'delivery_error' WHERE id = ?1",
            [error],
        )
        .unwrap();
        conn.execute(
            "UPDATE messages SET control = 'ping' WHERE id = ?1",
            [control],
        )
        .unwrap();
        conn.execute(
            "UPDATE agents SET status = 'zebra status', status_at = ?1
             WHERE name IN ('scout', 'ghost')",
            [Utc::now().format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()],
        )
        .unwrap();
    }
    service::retire_agent(
        &mut rig.conn(),
        &human(),
        proto::RetireRequest {
            agent: "ghost".into(),
        },
    )
    .unwrap();
    let (mut adapter, _) = rig.connect().await;
    let r = find(&mut adapter, find_query(&["zebra"])).await;
    let mut found: Vec<_> = r
        .hits
        .iter()
        .map(|h| {
            let r = h.record.as_ref().unwrap();
            (r.r#type.clone(), texts(std::slice::from_ref(r)).remove(0))
        })
        .collect();
    found.sort();
    assert_eq!(
        found,
        [
            ("bbs.message".to_string(), "zebra kept".to_string()),
            ("bbs.status".to_string(), "zebra status".to_string()),
        ],
        "{r:?}"
    );
    assert_eq!(
        r.hits
            .iter()
            .find(|h| h.record.as_ref().unwrap().r#type == "bbs.message")
            .unwrap()
            .record
            .as_ref()
            .unwrap()
            .native_id,
        kept.to_string()
    );
}

/// D130: a find already past its deadline still takes one step, so its page
/// token moves on and paging reaches the end.
#[tokio::test]
async fn a_find_past_its_deadline_still_advances() {
    let rig = Rig::new().await;
    rig.publish(true);
    rig.find_on(true);
    rig.send_at(&rig.agent, "will", "needle", None);
    for i in 0..150 {
        rig.send_at(&rig.agent, "will", &format!("filler {i}"), None);
    }
    let (mut adapter, _) = rig.connect().await;
    let mut q = find_query(&["needle"]);
    q.deadline_unix_micros = 1; // long past
    let (mut pages, mut hits) = (0, Vec::new());
    loop {
        pages += 1;
        assert!(pages < 10, "paging did not end");
        let r = find(&mut adapter, q.clone()).await;
        assert_eq!(r.error_code, "", "{r:?}");
        hits.extend(hit_texts(&r));
        if r.next_page_token.is_empty() {
            break;
        }
        assert_ne!(r.next_page_token, q.page_token, "each page advances");
        q.page_token = r.next_page_token;
    }
    assert_eq!(hits, ["needle"]);
    assert!(pages > 1, "the first page was cut short");
}

/// D130: a blocker sorts, pages and falls in the window at its latest
/// event, the state its note shows.
#[tokio::test]
async fn an_answered_blocker_is_found_at_its_answer() {
    let rig = Rig::new().await;
    rig.publish(true);
    rig.find_on(true);
    let conchita = rig.agent_named("conchita");
    let blocker = service::put_blocker(
        &mut rig.conn(),
        &Caller {
            token: Some(conchita.clone()),
            ..Default::default()
        },
        proto::PutBlockerRequest {
            body: "blocked on keys".into(),
            request_key: "k1".into(),
            ..Default::default()
        },
    )
    .unwrap()
    .blocker
    .unwrap()
    .id;
    // Put, then the message, then the answer, a second apart, recently.
    let ago = |s| {
        (Utc::now() - chrono::Duration::seconds(s))
            .to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
    };
    let (put, sent, answered) = (ago(3), ago(2), ago(1));
    rig.send_at(&conchita, "will", "keys yet?", Some(&sent));
    service::answer_blocker(
        &mut rig.conn(),
        &human(),
        proto::AnswerBlockerRequest {
            id: blocker,
            answer: "here".into(),
            request_key: "a1".into(),
            ..Default::default()
        },
    )
    .unwrap();
    // Blocker history is immutable: its times are set with the guard lifted.
    rig.conn()
        .execute_batch(&format!(
            "DROP TRIGGER blocker_events_no_update;
             UPDATE blocker_events
               SET created_at = CASE kind WHEN 'created' THEN '{put}' ELSE '{answered}' END
             WHERE blocker_id = {blocker};"
        ))
        .unwrap();
    let (mut adapter, _) = rig.connect().await;
    let r = find(&mut adapter, find_query(&["keys"])).await;
    let records: Vec<_> = r.hits.iter().map(|h| h.record.clone().unwrap()).collect();
    let types: Vec<_> = records.iter().map(|r| r.r#type.as_str()).collect();
    assert_eq!(types, ["bbs.blocker", "bbs.message"], "{r:?}");
    assert_eq!(records[0].note, "answered");
    assert_eq!(records[0].native_id, blocker.to_string());
    assert!(records[0].recorded_at_unix_micros > records[1].recorded_at_unix_micros);
    // A window that starts after the blocker was put still holds its answer.
    let mut q = find_query(&["keys"]);
    q.since_unix_micros = Some(records[1].recorded_at_unix_micros);
    assert_eq!(find(&mut adapter, q).await.hits.len(), 2);
}

/// D130: a context read keeps within max_text_bytes; a lone record past it
/// is shortened.
#[tokio::test]
async fn find_context_stays_within_its_text_cap() {
    let rig = Rig::new().await;
    rig.publish(true);
    rig.find_on(true);
    for i in 0..5 {
        let body = format!("{i} {}", "word ".repeat(100));
        rig.send_at(&rig.agent, "will", &body, None);
    }
    let (mut adapter, _) = rig.connect().await;
    let r = find(&mut adapter, find_query(&["2 word"])).await;
    let cursor = r.hits[0].record.as_ref().unwrap().cursor.clone();
    let wide = context_capped(&mut adapter, &cursor, mp::FindDirection::Around, 5, 1024).await;
    assert_eq!(wide.error_code, "", "{wide:?}");
    assert!(wide.encoded_len() <= 1024, "{} bytes", wide.encoded_len());
    assert!(!wide.records.is_empty() && wide.records.len() < 5);
    assert!(!wide.older_cursor.is_empty() && !wide.newer_cursor.is_empty());
    let narrow = context_capped(&mut adapter, &cursor, mp::FindDirection::Around, 5, 200).await;
    assert_eq!(narrow.records.len(), 1);
    assert!(
        narrow.encoded_len() <= 200,
        "{} bytes",
        narrow.encoded_len()
    );
}

// ---- bbs_find (D130 step 6) -------------------------------------------------

use bbs_core::service::find::{context_result_of, result_of};
use proto::FindOutcome as O;

/// A hello from an adapter with find.v1.
fn find_hello(id: &str) -> pb::AdapterHello {
    pb::AdapterHello {
        capabilities: vec!["find.v1".into(), "namespaces.v1".into()],
        ..hello(id)
    }
}

impl Rig {
    /// Connect as `hub` with find.v1.
    async fn connect_find(&self) -> Adapter {
        let adapter = self
            .connect_with(&self.token, find_hello("hub"))
            .await
            .unwrap();
        Self::greeted(adapter, "hub").await.0
    }

    fn bind(&self, namespace: &str) {
        db::integration::bind_namespace(&self.conn(), namespace, "hub").unwrap();
    }
}

impl Adapter {
    /// List `namespaces` as enrolled, and wait until BBS has taken the list.
    async fn enroll(&mut self, namespaces: &[&str]) {
        self.enroll_frame(pb::EnrolledNamespaces {
            namespaces: namespaces.iter().map(|n| n.to_string()).collect(),
            over_limit: false,
        })
        .await;
    }

    /// Send `e`, then wait until BBS has read it.
    async fn enroll_frame(&mut self, e: pb::EnrolledNamespaces) {
        self.send(In::Enrolled(e)).await;
        self.send(In::Ping(pb::Ping { nonce: 42 })).await;
        loop {
            match self.next().await.unwrap() {
                Out::Pong(p) if p.nonce == 42 => return,
                Out::Published(_) => {}
                other => panic!("expected a pong, got {other:?}"),
            }
        }
    }
}

fn terms(terms: &[&str]) -> proto::FindRequest {
    proto::FindRequest {
        terms: terms.iter().map(|t| t.to_string()).collect(),
        ..Default::default()
    }
}

/// Find in the background; the test plays the adapter meanwhile.
fn ask_find(
    mut b: crate::backend::Backend,
    req: proto::FindRequest,
) -> tokio::task::JoinHandle<anyhow::Result<proto::FindResponse>> {
    tokio::spawn(async move { b.find(req).await })
}

/// The next find query the adapter is asked, skipping catalogs.
async fn remote_find_query(adapter: &mut Adapter) -> mp::FindQuery {
    loop {
        match adapter.next().await.unwrap() {
            Out::RemoteFindQuery(q) => return q,
            Out::Published(_) => {}
            other => panic!("expected a remote find query, got {other:?}"),
        }
    }
}

fn outcomes(r: &proto::FindResponse) -> Vec<String> {
    r.namespaces
        .iter()
        .map(|n| {
            let code = result_of(n).error_code;
            let o = format!("{:?}", n.outcome());
            if code.is_empty() {
                format!("{}={o}", n.namespace)
            } else {
                format!("{}={o}({code})", n.namespace)
            }
        })
        .collect()
}

fn remote_hit(text: &str) -> mp::FindHit {
    mp::FindHit {
        matched_terms: vec![0],
        record: Some(mp::FindRecord {
            r#type: "hub.message".into(),
            author: Some(mp::FindParticipant {
                entity: Some(mp::EntityRef {
                    namespace: "hub".into(),
                    entity_id: "ada".into(),
                }),
                ..Default::default()
            }),
            recorded_at_unix_micros: us("2026-12-01T17:00:00Z"),
            excerpt: Some(mp::FindExcerpt {
                text: text.into(),
                offset_bytes: 0,
                original_bytes: text.len() as u32,
            }),
            cursor: b"c1".to_vec(),
            ..Default::default()
        }),
    }
}

/// This namespace and hub, by name.
fn both() -> proto::FindRequest {
    proto::FindRequest {
        namespaces: vec!["bbs".into(), "hub".into()],
        ..terms(&["#7749"])
    }
}

/// Local find needs neither switch nor an integration: a board's own
/// users already read its history.
#[tokio::test]
async fn bbs_find_searches_this_namespace_with_no_switch() {
    let rig = Rig::new().await;
    rig.send_at(&rig.agent, "will", "the #7749 report", None);
    rig.send_at(&rig.agent, "will", "lunch?", None);
    for caller in [agent(&rig), human()] {
        let r = client(&rig, caller)
            .await
            .find(terms(&["#7749"]))
            .await
            .unwrap();
        assert_eq!(outcomes(&r), ["bbs=Complete"]);
        assert_eq!(
            hit_texts(&result_of(&r.namespaces[0])),
            ["the #7749 report"]
        );
    }
}

/// Other namespaces are asked through the adapter at once, as the caller,
/// each with an even share of the text; answers come back in the order
/// asked, beside this namespace's own.
#[tokio::test]
async fn bbs_find_asks_other_namespaces_through_the_adapter() {
    let rig = Rig::new().await;
    rig.publish(true);
    rig.send_at(&rig.agent, "will", "about #7749 here", None);
    let mut adapter = rig.connect_find().await;
    adapter.enroll(&["thmtz", "hub", "bbs"]).await;
    let asked = ask_find(
        client(&rig, agent(&rig)).await,
        proto::FindRequest {
            participants: vec![proto::FindEntity {
                namespace: "hub".into(),
                entity_id: "ada".into(),
            }],
            since_unix_micros: Some(us("2026-11-01T00:00:00Z")),
            ..terms(&["#7749", "IdleInTxn"])
        },
    );
    let mut qs = vec![
        remote_find_query(&mut adapter).await,
        remote_find_query(&mut adapter).await,
    ];
    qs.sort_by(|a, b| a.namespace.cmp(&b.namespace));
    assert_eq!(qs[0].namespace, "hub");
    assert_eq!(qs[1].namespace, "thmtz");
    for q in &qs {
        let who = q.requester.clone().unwrap().entity.unwrap();
        assert_eq!(
            (who.namespace.as_str(), who.entity_id.as_str()),
            ("bbs", "will/scout")
        );
        assert_eq!(q.terms, ["#7749", "IdleInTxn"]);
        assert_eq!(q.participants[0].entity_id, "ada");
        assert_eq!(q.since_unix_micros, Some(us("2026-11-01T00:00:00Z")));
        assert_eq!(q.max_text_bytes, 8192 / 3, "an even share of three");
        let left = q.deadline_unix_micros - Utc::now().timestamp_micros();
        assert!((9_000_000..=10_000_000).contains(&left), "{left}");
    }
    assert_ne!(qs[0].query_id, qs[1].query_id);
    adapter
        .send(In::RemoteFindResult(mp::FindResult {
            query_id: qs[1].query_id.clone(),
            hits: vec![remote_hit("#7749 in thmtz")],
            next_page_token: b"more".to_vec(),
            ..Default::default()
        }))
        .await;
    adapter
        .send(In::RemoteFindResult(mp::FindResult {
            query_id: qs[0].query_id.clone(),
            error_code: "find_not_exposed".into(),
            detail: "Hub does not answer remote find".into(),
            ..Default::default()
        }))
        .await;
    let r = asked.await.unwrap().unwrap();
    assert_eq!(
        outcomes(&r),
        [
            "bbs=Complete",
            "hub=NotExposed(find_not_exposed)",
            "thmtz=More"
        ]
    );
    // The participant filter is applied here too: nothing here involves ada.
    assert!(result_of(&r.namespaces[0]).hits.is_empty());
    let thmtz = result_of(&r.namespaces[2]);
    assert_eq!(hit_texts(&thmtz), ["#7749 in thmtz"]);
    assert_eq!(thmtz.next_page_token, b"more");
    assert_eq!(waiting(&rig), 0, "no waiter is left behind");
}

/// Each way a namespace can go unanswered is its own outcome, and none
/// fails the call or the other namespaces.
#[tokio::test]
async fn bbs_find_reports_each_failure_as_its_namespace_outcome() {
    let rig = Rig::new().await;
    rig.bind("hub");
    rig.send_at(&rig.agent, "will", "#7749", None);
    // Publication off: not asked.
    let r = client(&rig, agent(&rig)).await.find(both()).await.unwrap();
    assert_eq!(
        outcomes(&r),
        ["bbs=Complete", "hub=Error(permission_denied)"]
    );
    rig.publish(true);
    // No adapter connected.
    let r = client(&rig, agent(&rig)).await.find(both()).await.unwrap();
    assert_eq!(
        outcomes(&r),
        ["bbs=Complete", "hub=Offline(relay_unavailable)"]
    );
    // An adapter without find.v1 is sent nothing.
    let (mut old, _) = rig.connect().await;
    let r = client(&rig, agent(&rig)).await.find(both()).await.unwrap();
    assert_eq!(
        outcomes(&r),
        ["bbs=Complete", "hub=Unsupported(find_unsupported)"]
    );
    old.quiet().await;
    drop(old);
    // The adapter's codes for the way there.
    let mut adapter = rig.connect_find().await;
    for (code, want) in [
        ("find_unsupported", "Unsupported"),
        ("home_offline", "Offline"),
        ("relay_unavailable", "Offline"),
        ("find_timeout", "TimedOut"),
        ("find_not_exposed", "NotExposed"),
        ("invalid_signature", "Error"),
        ("namespace_unknown", "Error"),
    ] {
        let asked = ask_find(
            client(&rig, agent(&rig)).await,
            proto::FindRequest {
                namespaces: vec!["hub".into()],
                ..terms(&["#7749"])
            },
        );
        let q = remote_find_query(&mut adapter).await;
        adapter
            .send(In::RemoteFindResult(mp::FindResult {
                query_id: q.query_id,
                error_code: code.into(),
                detail: "said the relay".into(),
                ..Default::default()
            }))
            .await;
        let r = asked.await.unwrap().unwrap();
        assert_eq!(outcomes(&r), [format!("hub={want}({code})")]);
        assert_eq!(result_of(&r.namespaces[0]).detail, "said the relay");
    }
    // No answer in time from one namespace does not hold up another's.
    adapter.enroll(&["hub", "thmtz"]).await;
    let asked = ask_find(client(&rig, agent(&rig)).await, terms(&["#7749"]));
    let (a, b) = (
        remote_find_query(&mut adapter).await,
        remote_find_query(&mut adapter).await,
    );
    let (q, answered) = if a.namespace == "hub" { (a, b) } else { (b, a) };
    adapter
        .send(In::RemoteFindResult(mp::FindResult {
            query_id: answered.query_id,
            hits: vec![remote_hit("#7749 in thmtz")],
            ..Default::default()
        }))
        .await;
    let r = timeout(Duration::from_secs(15), asked)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        outcomes(&r),
        [
            "bbs=Complete",
            "hub=TimedOut(find_timeout)",
            "thmtz=Complete"
        ]
    );
    assert_eq!(hit_texts(&result_of(&r.namespaces[2])), ["#7749 in thmtz"]);
    assert_eq!(waiting(&rig), 0, "the timed-out waiter is gone");
    // Its late answer is dropped, and the stream carries on.
    adapter
        .send(In::RemoteFindResult(mp::FindResult {
            query_id: q.query_id,
            ..Default::default()
        }))
        .await;
    adapter.send(In::Ping(pb::Ping { nonce: 9 })).await;
    let Out::Pong(pong) = adapter.next().await.unwrap() else {
        panic!("expected a pong");
    };
    assert_eq!(pong.nonce, 9);
    // A stream that ends while a find waits fails it at once.
    let asked = ask_find(
        client(&rig, agent(&rig)).await,
        proto::FindRequest {
            namespaces: vec!["bbs".into(), "hub".into()],
            ..terms(&["#7749"])
        },
    );
    remote_find_query(&mut adapter).await;
    drop(adapter);
    let r = timeout(Duration::from_secs(3), asked)
        .await
        .expect("answered before the timeout")
        .unwrap()
        .unwrap();
    assert_eq!(
        outcomes(&r),
        ["bbs=Complete", "hub=Offline(relay_unavailable)"]
    );
}

/// At most 8 namespaces are asked, this one first and the rest by name;
/// later ones are skipped. A name no integration reaches is an error that
/// takes no place among the 8.
#[tokio::test]
async fn bbs_find_asks_at_most_eight_namespaces() {
    let rig = Rig::new().await;
    rig.publish(true);
    let names: Vec<String> = (1..=10).map(|i| format!("n{i:02}")).collect();
    for n in names.iter().rev() {
        rig.bind(n);
    }
    let mut adapter = rig.connect_find().await;
    let listed: Vec<&str> = names.iter().map(String::as_str).collect();
    adapter.enroll(&listed).await;
    let asked = ask_find(client(&rig, agent(&rig)).await, terms(&["x"]));
    let mut asked_names = Vec::new();
    for _ in 0..7 {
        let q = remote_find_query(&mut adapter).await;
        assert_eq!(q.max_text_bytes, 1024, "an eighth of 8 KiB each");
        asked_names.push(q.namespace.clone());
        adapter
            .send(In::RemoteFindResult(mp::FindResult {
                query_id: q.query_id,
                ..Default::default()
            }))
            .await;
    }
    asked_names.sort();
    assert_eq!(asked_names, names[..7]);
    let r = asked.await.unwrap().unwrap();
    let mut want = vec!["bbs=Complete".to_string()];
    want.extend(names[..7].iter().map(|n| format!("{n}=Complete")));
    want.extend(names[7..].iter().map(|n| format!("{n}=Skipped")));
    assert_eq!(outcomes(&r), want);
    assert!(
        r.namespaces[8].result.is_empty(),
        "a skipped namespace has no result"
    );
    adapter.quiet().await;

    // With two integrations, an unbound name reaches neither.
    integration::admin_add(&mut rig.conn(), "other").unwrap();
    let mut named: Vec<String> = vec!["acme".into()];
    named.extend(names[..8].iter().cloned());
    let asked = ask_find(
        client(&rig, agent(&rig)).await,
        proto::FindRequest {
            namespaces: named,
            ..terms(&["x"])
        },
    );
    for _ in 0..8 {
        let q = remote_find_query(&mut adapter).await;
        adapter
            .send(In::RemoteFindResult(mp::FindResult {
                query_id: q.query_id,
                ..Default::default()
            }))
            .await;
    }
    let r = asked.await.unwrap().unwrap();
    let got = outcomes(&r);
    assert_eq!(got[0], "acme=Error(namespace_unknown)");
    assert!(got[1..].iter().all(|o| o.ends_with("=Complete")), "{got:?}");
}

/// A bad request is refused whole, before any namespace is asked.
#[tokio::test]
async fn bbs_find_refuses_bad_requests_before_asking() {
    let rig = Rig::new().await;
    rig.publish(true);
    rig.bind("hub");
    let mut adapter = rig.connect_find().await;
    let mut b = client(&rig, agent(&rig)).await;
    let ns = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
    let entity = |id: &str| proto::FindEntity {
        namespace: "hub".into(),
        entity_id: id.into(),
    };
    let cases: Vec<(&str, proto::FindRequest)> = vec![
        ("no terms", terms(&[])),
        ("17 terms", terms(&["t"; 17])),
        ("an empty term", terms(&[""])),
        ("a long term", terms(&[&"x".repeat(257)])),
        (
            "bad namespace",
            proto::FindRequest {
                namespaces: ns(&["Hub"]),
                ..terms(&["x"])
            },
        ),
        (
            "named twice",
            proto::FindRequest {
                namespaces: ns(&["hub", "hub"]),
                ..terms(&["x"])
            },
        ),
        (
            "token without namespace",
            proto::FindRequest {
                page_token: b"t".to_vec(),
                ..terms(&["x"])
            },
        ),
        (
            "token with two",
            proto::FindRequest {
                namespaces: ns(&["bbs", "hub"]),
                page_token: b"t".to_vec(),
                ..terms(&["x"])
            },
        ),
        (
            "17 participants",
            proto::FindRequest {
                participants: vec![entity("ada"); 17],
                ..terms(&["x"])
            },
        ),
        (
            "bad participant",
            proto::FindRequest {
                participants: vec![entity("Ada!")],
                ..terms(&["x"])
            },
        ),
        (
            "since after until",
            proto::FindRequest {
                since_unix_micros: Some(2),
                until_unix_micros: Some(1),
                ..terms(&["x"])
            },
        ),
        (
            "page size",
            proto::FindRequest {
                page_size: 51,
                ..terms(&["x"])
            },
        ),
        (
            "oversize",
            proto::FindRequest {
                namespaces: (0..2000).map(|i| format!("n{i}")).collect(),
                ..terms(&["x"])
            },
        ),
    ];
    for (why, req) in cases {
        let err = b.find(req).await.unwrap_err();
        assert_eq!(
            code_of(&err),
            tonic::Code::InvalidArgument,
            "{why}: {err:#}"
        );
    }
    for (why, req) in [
        (
            "no cursor",
            proto::FindContextRequest {
                namespace: "hub".into(),
                ..Default::default()
            },
        ),
        (
            "bad namespace",
            proto::FindContextRequest {
                namespace: "Hub".into(),
                cursor: b"c".to_vec(),
                ..Default::default()
            },
        ),
        (
            "direction",
            proto::FindContextRequest {
                namespace: "hub".into(),
                cursor: b"c".to_vec(),
                direction: 9,
                ..Default::default()
            },
        ),
        (
            "page size",
            proto::FindContextRequest {
                namespace: "hub".into(),
                cursor: b"c".to_vec(),
                page_size: 51,
                ..Default::default()
            },
        ),
    ] {
        let err = b.find_context(req).await.unwrap_err();
        assert_eq!(
            code_of(&err),
            tonic::Code::InvalidArgument,
            "{why}: {err:#}"
        );
    }
    adapter.quiet().await;
}

/// A page token pages one namespace: this one's own, or another's, which is
/// passed on unchanged.
#[tokio::test]
async fn bbs_find_pages_one_namespace_at_a_time() {
    let rig = Rig::new().await;
    rig.publish(true);
    rig.bind("hub");
    for (i, at) in [
        "2026-12-01T10:00:00.000000Z",
        "2026-12-01T11:00:00.000000Z",
        "2026-12-01T12:00:00.000000Z",
    ]
    .iter()
    .enumerate()
    {
        rig.send_at(&rig.agent, "will", &format!("#7749 note {i}"), Some(at));
    }
    let mut b = client(&rig, agent(&rig)).await;
    let page = |token: Vec<u8>| proto::FindRequest {
        namespaces: vec!["bbs".into()],
        page_size: 2,
        since_unix_micros: Some(us("2026-12-01T00:00:00Z")),
        until_unix_micros: Some(us("2026-12-02T00:00:00Z")),
        page_token: token,
        ..terms(&["#7749"])
    };
    let r = b.find(page(Vec::new())).await.unwrap();
    assert_eq!(outcomes(&r), ["bbs=More"]);
    let first = result_of(&r.namespaces[0]);
    assert_eq!(hit_texts(&first), ["#7749 note 2", "#7749 note 1"]);
    let r = b.find(page(first.next_page_token)).await.unwrap();
    assert_eq!(outcomes(&r), ["bbs=Complete"]);
    assert_eq!(hit_texts(&result_of(&r.namespaces[0])), ["#7749 note 0"]);
    // A token from another search is the namespace's own error.
    let r = b
        .find(proto::FindRequest {
            page_token: b"bogus".to_vec(),
            ..page(Vec::new())
        })
        .await
        .unwrap();
    assert_eq!(outcomes(&r), ["bbs=Error(invalid_cursor)"]);

    let mut adapter = rig.connect_find().await;
    let asked = ask_find(
        b,
        proto::FindRequest {
            namespaces: vec!["hub".into()],
            page_token: b"hub-token".to_vec(),
            ..terms(&["#7749"])
        },
    );
    let q = remote_find_query(&mut adapter).await;
    assert_eq!(q.page_token, b"hub-token");
    assert_eq!(q.max_text_bytes, 8192, "one namespace has all the text");
    adapter
        .send(In::RemoteFindResult(mp::FindResult {
            query_id: q.query_id,
            ..Default::default()
        }))
        .await;
    assert_eq!(outcomes(&asked.await.unwrap().unwrap()), ["hub=Complete"]);
}

/// Context is read here for this namespace, with no switch, and asked of
/// the adapter for another, as the caller.
#[tokio::test]
async fn bbs_find_context_reads_here_and_asks_elsewhere() {
    let rig = Rig::new().await;
    rig.bind("hub");
    for body in ["before", "the #7749 hit", "after"] {
        rig.send_at(&rig.agent, "will", body, None);
    }
    let mut b = client(&rig, agent(&rig)).await;
    let r = b.find(terms(&["#7749"])).await.unwrap();
    let hit = result_of(&r.namespaces[0]).hits[0].record.clone().unwrap();
    let c = b
        .find_context(proto::FindContextRequest {
            namespace: "bbs".into(),
            cursor: hit.cursor.clone(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(c.outcome(), O::Complete);
    assert_eq!(
        texts(&context_result_of(&c).records),
        ["before", "the #7749 hit", "after"]
    );
    let c = b
        .find_context(proto::FindContextRequest {
            namespace: "bbs".into(),
            cursor: hit.cursor.clone(),
            direction: mp::FindDirection::Older as i32,
            page_size: 1,
        })
        .await
        .unwrap();
    assert_eq!(c.outcome(), O::More, "the hit itself lies newer");
    assert_eq!(texts(&context_result_of(&c).records), ["before"]);

    // Another namespace: refused while publication is off, then asked.
    let hub = |b: crate::backend::Backend| {
        let mut b = b;
        tokio::spawn(async move {
            b.find_context(proto::FindContextRequest {
                namespace: "hub".into(),
                cursor: b"c1".to_vec(),
                direction: mp::FindDirection::Newer as i32,
                page_size: 3,
            })
            .await
        })
    };
    let c = hub(client(&rig, agent(&rig)).await).await.unwrap().unwrap();
    assert_eq!(c.outcome(), O::Error);
    assert_eq!(context_result_of(&c).error_code, "permission_denied");
    rig.publish(true);
    let (mut old, _) = rig.connect().await;
    let c = hub(client(&rig, agent(&rig)).await).await.unwrap().unwrap();
    assert_eq!(c.outcome(), O::Unsupported);
    old.quiet().await;
    drop(old);
    let mut adapter = rig.connect_find().await;
    let asked = hub(client(&rig, agent(&rig)).await);
    let q = loop {
        match adapter.next().await.unwrap() {
            Out::RemoteFindContextQuery(q) => break q,
            Out::Published(_) => {}
            other => panic!("expected a context query, got {other:?}"),
        }
    };
    assert_eq!(q.namespace, "hub");
    assert_eq!(q.cursor, b"c1");
    assert_eq!(q.direction, mp::FindDirection::Newer as i32);
    assert_eq!(q.page_size, 3);
    assert_eq!(q.max_text_bytes, 8192);
    assert_eq!(q.requester.unwrap().entity.unwrap().entity_id, "will/scout");
    adapter
        .send(In::RemoteFindContextResult(mp::FindContextResult {
            query_id: q.query_id,
            records: vec![remote_hit("next one").record.unwrap()],
            newer_cursor: b"c2".to_vec(),
            ..Default::default()
        }))
        .await;
    let c = asked.await.unwrap().unwrap();
    assert_eq!(c.outcome(), O::More);
    let r = context_result_of(&c);
    assert_eq!(texts(&r.records), ["next one"]);
    assert_eq!(r.newer_cursor, b"c2");
    assert_eq!(waiting(&rig), 0);
}

/// This namespace comes first even when another sorts before it, and a
/// known namespace that is refused still takes a place among the 8; only an
/// unknown one does not.
#[tokio::test]
async fn bbs_find_orders_and_places_namespaces_as_hub_does() {
    let rig = Rig::new().await;
    rig.publish(true);
    // acme is reached through integration other, which does not publish.
    integration::admin_add(&mut rig.conn(), "other").unwrap();
    db::integration::bind_namespace(&rig.conn(), "acme", "other").unwrap();
    let names: Vec<String> = (1..=8).map(|i| format!("n{i:02}")).collect();
    for n in &names {
        rig.bind(n);
    }
    let mut adapter = rig.connect_find().await;
    let mut listed: Vec<&str> = names.iter().map(String::as_str).collect();
    listed.push("acme");
    adapter.enroll(&listed).await;
    let asked = ask_find(client(&rig, agent(&rig)).await, terms(&["x"]));
    for _ in 0..6 {
        let q = remote_find_query(&mut adapter).await;
        adapter
            .send(In::RemoteFindResult(mp::FindResult {
                query_id: q.query_id,
                ..Default::default()
            }))
            .await;
    }
    let r = asked.await.unwrap().unwrap();
    let mut want = vec![
        "bbs=Complete".to_string(),
        "acme=Error(permission_denied)".to_string(),
    ];
    want.extend(names[..6].iter().map(|n| format!("{n}=Complete")));
    want.extend(names[6..].iter().map(|n| format!("{n}=Skipped")));
    assert_eq!(outcomes(&r), want);
    adapter.quiet().await;
}

/// A find's asks count against the caller's share of the stream's waiting
/// queries, which directories share; one that finds it full fails alone.
#[tokio::test]
async fn bbs_find_counts_against_the_callers_waiting_queries() {
    let rig = Rig::new().await;
    rig.publish(true);
    let mut adapter = rig.connect_find().await;
    adapter.enroll(&["hub", "thmtz"]).await;
    let held = occupy(&rig, "will/scout", MAX_REMOTE_QUERIES_PER_CALLER - 1);
    let asked = ask_find(client(&rig, agent(&rig)).await, terms(&["x"]));
    let q = remote_find_query(&mut adapter).await;
    adapter
        .send(In::RemoteFindResult(mp::FindResult {
            query_id: q.query_id.clone(),
            ..Default::default()
        }))
        .await;
    let r = asked.await.unwrap().unwrap();
    let got = outcomes(&r);
    let full = if q.namespace == "hub" { "thmtz" } else { "hub" };
    assert!(
        got.contains(&format!("{}=Complete", q.namespace)),
        "{got:?}"
    );
    assert!(
        got.contains(&format!("{full}=Error(queue_full)")),
        "{got:?}"
    );
    adapter.quiet().await;
    drop(held);
}

/// A call dropped while its namespaces wait gives up their places at once.
#[tokio::test]
async fn a_dropped_bbs_find_gives_up_its_waiting_queries() {
    let rig = Rig::new().await;
    rig.publish(true);
    let mut adapter = rig.connect_find().await;
    adapter.enroll(&["hub"]).await;
    let asked = ask_find(client(&rig, agent(&rig)).await, terms(&["x"]));
    remote_find_query(&mut adapter).await;
    assert_eq!(waiting(&rig), 1);
    // Stand in for the query's result channel, keeping the asker's: ours
    // closes as the asker's place is given up.
    let (stand_in, mut given_up) = oneshot::channel();
    let _asker = {
        let sessions = rig.state.integrations.lock().unwrap();
        let mut queries = sessions["hub"].queries();
        let query = queries.as_mut().unwrap().values_mut().next().unwrap();
        std::mem::replace(&mut query.done, stand_in)
    };
    asked.abort();
    let left = timeout(Duration::from_secs(3), &mut given_up)
        .await
        .expect("the waiter left well before the deadline");
    assert!(left.is_err(), "the stand-in was answered");
    assert_eq!(waiting(&rig), 0);
}

/// The adapter's enrolled list (namespaces.v1) is bbs_find's default, after
/// this namespace; a listed namespace goes through the integration that
/// listed it, even when several integrations leave it otherwise unknown.
/// Each list replaces the last; a rejected one (malformed, or over 4,096)
/// clears it, so the list is unknown; the list goes with the stream.
#[tokio::test]
async fn the_enrolled_list_is_the_default_and_routes_through_its_lister() {
    let rig = Rig::new().await;
    rig.publish(true);
    integration::admin_add(&mut rig.conn(), "other").unwrap();
    integration::admin_publish(&mut rig.conn(), "other", true).unwrap();
    let mut adapter = rig.connect_find().await;
    let mut b = client(&rig, agent(&rig)).await;
    // Before any list: this namespace, and the enrolled ones are unknown.
    let r = b.find(terms(&["x"])).await.unwrap();
    assert_eq!(outcomes(&r), ["bbs=Complete"]);
    assert_eq!(r.enrolled_unknown, ["hub"]);
    // Its own namespace and repeats are dropped; order is by name.
    adapter.enroll(&["thmtz", "bbs", "acme", "thmtz"]).await;
    let asked = ask_find(client(&rig, agent(&rig)).await, terms(&["x"]));
    let mut names = Vec::new();
    for _ in 0..2 {
        let q = remote_find_query(&mut adapter).await;
        names.push(q.namespace.clone());
        adapter
            .send(In::RemoteFindResult(mp::FindResult {
                query_id: q.query_id,
                ..Default::default()
            }))
            .await;
    }
    names.sort();
    assert_eq!(names, ["acme", "thmtz"]);
    let r = asked.await.unwrap().unwrap();
    assert_eq!(
        outcomes(&r),
        ["bbs=Complete", "acme=Complete", "thmtz=Complete"]
    );
    assert!(r.enrolled_unknown.is_empty(), "{r:?}");
    // A name nobody lists, with two integrations, is unknown.
    let r = b
        .find(proto::FindRequest {
            namespaces: vec!["zed".into()],
            ..terms(&["x"])
        })
        .await
        .unwrap();
    assert_eq!(outcomes(&r), ["zed=Error(namespace_unknown)"]);
    // A rejected list clears the last: the enrolled namespaces are unknown.
    adapter.enroll(&["thmtz", "Bad!"]).await;
    let r = b.find(terms(&["x"])).await.unwrap();
    assert_eq!(outcomes(&r), ["bbs=Complete"]);
    assert_eq!(r.enrolled_unknown, ["hub"]);
    adapter.enroll(&["thmtz"]).await;
    let over: Vec<String> = (0..4097).map(|i| format!("n{i}")).collect();
    adapter
        .enroll(&over.iter().map(String::as_str).collect::<Vec<_>>())
        .await;
    let r = b.find(terms(&["x"])).await.unwrap();
    assert_eq!(outcomes(&r), ["bbs=Complete"]);
    assert_eq!(r.enrolled_unknown, ["hub"]);
    // over_limit is no list, with names or without.
    for names in [vec![], vec!["thmtz".to_string()]] {
        adapter.enroll(&["thmtz"]).await;
        adapter
            .enroll_frame(pb::EnrolledNamespaces {
                namespaces: names,
                over_limit: true,
            })
            .await;
        let r = b.find(terms(&["x"])).await.unwrap();
        assert_eq!(outcomes(&r), ["bbs=Complete"]);
        assert_eq!(r.enrolled_unknown, ["hub"]);
    }
    adapter.enroll(&["thmtz"]).await;
    let asked = ask_find(client(&rig, agent(&rig)).await, terms(&["x"]));
    let q = remote_find_query(&mut adapter).await;
    assert_eq!(q.namespace, "thmtz");
    adapter
        .send(In::RemoteFindResult(mp::FindResult {
            query_id: q.query_id,
            ..Default::default()
        }))
        .await;
    assert_eq!(
        outcomes(&asked.await.unwrap().unwrap()),
        ["bbs=Complete", "thmtz=Complete"]
    );
    // Context routes the same way.
    let asked = tokio::spawn({
        let mut b = client(&rig, agent(&rig)).await;
        async move {
            b.find_context(proto::FindContextRequest {
                namespace: "thmtz".into(),
                cursor: b"c".to_vec(),
                ..Default::default()
            })
            .await
        }
    });
    let q = loop {
        match adapter.next().await.unwrap() {
            Out::RemoteFindContextQuery(q) => break q,
            Out::Published(_) => {}
            other => panic!("expected a context query, got {other:?}"),
        }
    };
    adapter
        .send(In::RemoteFindContextResult(mp::FindContextResult {
            query_id: q.query_id,
            ..Default::default()
        }))
        .await;
    assert_eq!(asked.await.unwrap().unwrap().outcome(), O::Complete);
    // The list goes with the stream.
    let gone = rig.link_gone();
    drop(adapter);
    gone.await;
    assert!(!rig.state.integrations.lock().unwrap().contains_key("hub"));
    let r = b.find(terms(&["x"])).await.unwrap();
    assert_eq!(outcomes(&r), ["bbs=Complete"]);
    assert!(r.enrolled_unknown.is_empty(), "nothing is connected");
}

/// An adapter whose hello lacks namespaces.v1 sends no enrolled list: a
/// find says the enrolled namespaces are unknown, and a list it sends
/// anyway is not used.
#[tokio::test]
async fn bbs_find_says_when_an_adapter_lists_no_enrolled_namespaces() {
    let rig = Rig::new().await;
    rig.publish(true);
    let mut adapter = rig
        .connect_with(&rig.token, find_hello_without_namespaces("hub"))
        .await
        .unwrap();
    adapter = Rig::greeted(adapter, "hub").await.0;
    let mut b = client(&rig, agent(&rig)).await;
    let r = b.find(terms(&["x"])).await.unwrap();
    assert_eq!(outcomes(&r), ["bbs=Complete"]);
    assert_eq!(r.enrolled_unknown, ["hub"]);
    adapter.enroll(&["thmtz"]).await;
    let r = b.find(terms(&["x"])).await.unwrap();
    assert_eq!(outcomes(&r), ["bbs=Complete"]);
    assert_eq!(r.enrolled_unknown, ["hub"]);
}

fn find_hello_without_namespaces(id: &str) -> pb::AdapterHello {
    pb::AdapterHello {
        capabilities: vec!["find.v1".into()],
        ..hello(id)
    }
}

// ---- Hub groups (D134) ------------------------------------------------------

fn group_hello(id: &str) -> pb::AdapterHello {
    pb::AdapterHello {
        capabilities: vec![
            "find.v1".into(),
            "namespaces.v1".into(),
            "group-read.v1".into(),
        ],
        ..hello(id)
    }
}

impl Rig {
    /// Connect as `hub` with group-read.v1.
    async fn connect_groups(&self) -> Adapter {
        let adapter = self
            .connect_with(&self.token, group_hello("hub"))
            .await
            .unwrap();
        Self::greeted(adapter, "hub").await.0
    }
}

/// A web-style request, as `who` (a human name, or an agent's token).
fn as_who<T>(message: T, who: &str, token: Option<&str>) -> Request<T> {
    let mut req = Request::new(message);
    let m = req.metadata_mut();
    m.insert(
        "bbs-protocol-epoch",
        bbs_core::protocol::EPOCH.to_string().parse().unwrap(),
    );
    m.insert(
        "bbs-client-version",
        bbs_core::release::VERSION.parse().unwrap(),
    );
    match token {
        Some(t) => m.insert("bbs-token", t.parse().unwrap()),
        None => m.insert("bbs-human", who.parse().unwrap()),
    };
    req
}

fn will<T>(message: T) -> Request<T> {
    as_who(message, "will", None)
}

fn server(rig: &Rig) -> super::super::Server {
    super::super::Server(rig.state.clone())
}

/// The next group query the adapter is asked, skipping catalogs.
async fn remote_group_query(adapter: &mut Adapter) -> mp::GroupQuery {
    loop {
        match adapter.next().await.unwrap() {
            Out::RemoteGroupQuery(q) => return q,
            Out::Published(_) => {}
            other => panic!("expected a remote group query, got {other:?}"),
        }
    }
}

fn hub_group(ns: &str, id: &str) -> mp::EntityDescriptor {
    mp::EntityDescriptor {
        entity: Some(mp::EntityRef {
            namespace: ns.into(),
            entity_id: id.into(),
        }),
        kind: "group".into(),
        display_name: id.to_uppercase(),
        ..Default::default()
    }
}

fn scout_party(write: bool) -> mp::GroupParty {
    mp::GroupParty {
        entity: Some(mp::EntityRef {
            namespace: "bbs".into(),
            entity_id: "will/scout".into(),
        }),
        member: true,
        write,
    }
}

fn group_list(q: &mp::GroupQuery, ids: &[&str], token: &[u8]) -> mp::GroupResult {
    mp::GroupResult {
        query_id: q.query_id.clone(),
        result: Some(mp::group_result::Result::Groups(mp::GroupList {
            groups: ids
                .iter()
                .map(|id| mp::GroupSummary {
                    group: Some(hub_group(&q.namespace, id)),
                    member_count: 3,
                    requester_members: vec![scout_party(true)],
                })
                .collect(),
        })),
        next_page_token: token.to_vec(),
        ..Default::default()
    }
}

fn group_outcomes(r: &proto::HubGroupsResponse) -> Vec<String> {
    r.namespaces
        .iter()
        .map(|n| {
            let o = format!("{:?}", n.outcome());
            if n.error_code.is_empty() {
                format!("{}={o}", n.namespace)
            } else {
                format!("{}={o}({})", n.namespace, n.error_code)
            }
        })
        .collect()
}

/// The enrolled namespaces are asked at once as this home, for groups with
/// a member here; each answer is checked and becomes that namespace's
/// outcome, and a next page is checked against the last group before it.
#[tokio::test]
async fn hub_groups_asks_enrolled_namespaces_as_this_home() {
    let rig = Rig::new().await;
    let mut adapter = rig.connect_groups().await;
    adapter.enroll(&["thmtz", "hub", "bbs"]).await;
    let srv = server(&rig);
    let asked = tokio::spawn(async move {
        srv.hub_groups(will(proto::HubGroupsRequest::default()))
            .await
            .map(|r| r.into_inner())
    });
    let mut qs = vec![
        remote_group_query(&mut adapter).await,
        remote_group_query(&mut adapter).await,
    ];
    qs.sort_by(|a, b| a.namespace.cmp(&b.namespace));
    for q in &qs {
        assert_eq!(q.requester.as_ref().unwrap().namespace, "bbs");
        let Some(mp::group_query::Query::Groups(g)) = &q.query else {
            panic!("a groups query");
        };
        assert_eq!(g.member_namespace, None, "the home decides what it shares");
        let left = q.deadline_unix_micros - Utc::now().timestamp_micros();
        assert!((9_000_000..=10_000_000).contains(&left), "{left}");
    }
    adapter
        .send(In::RemoteGroupResult(group_list(
            &qs[0],
            &["dev", "ops"],
            b"t1",
        )))
        .await;
    adapter
        .send(In::RemoteGroupResult(mp::GroupResult {
            query_id: qs[1].query_id.clone(),
            error_code: "group_not_exposed".into(),
            ..Default::default()
        }))
        .await;
    let r = asked.await.unwrap().unwrap();
    assert_eq!(
        group_outcomes(&r),
        ["hub=More", "thmtz=NotExposed(group_not_exposed)"]
    );
    assert!(r.next_after.is_empty());
    let hub = &r.namespaces[0];
    assert_eq!(hub.groups.len(), 2);
    assert_eq!(hub.groups[1].display_name, "OPS");
    let scout = &hub.groups[1].bbs_members[0];
    assert_eq!((scout.sender.as_str(), scout.write), ("scout", true));
    assert!(
        hub.next_page_token.starts_with("ops."),
        "{}",
        hub.next_page_token
    );

    // The next page carries the home's token, and must go past ops.
    let srv = server(&rig);
    let token = hub.next_page_token.clone();
    let asked = tokio::spawn(async move {
        srv.hub_groups(will(proto::HubGroupsRequest {
            namespace: "hub".into(),
            page_token: token,
            ..Default::default()
        }))
        .await
        .map(|r| r.into_inner())
    });
    let q = remote_group_query(&mut adapter).await;
    let Some(mp::group_query::Query::Groups(g)) = &q.query else {
        panic!("a groups query");
    };
    assert_eq!(g.page_token, b"t1");
    adapter
        .send(In::RemoteGroupResult(group_list(&q, &["aaa"], b"")))
        .await;
    let r = asked.await.unwrap().unwrap();
    assert_eq!(group_outcomes(&r), ["hub=Error(invalid_message)"]);
    assert!(
        r.namespaces[0].detail.contains("across pages"),
        "{:?}",
        r.namespaces[0]
    );
    assert_eq!(waiting(&rig), 0, "no waiter is left behind");
}

/// Past 8 enrolled namespaces, the call says where to go on from.
#[tokio::test]
async fn hub_groups_asks_eight_at_a_time() {
    let rig = Rig::new().await;
    let mut adapter = rig.connect_groups().await;
    let names: Vec<String> = (0..10).map(|i| format!("ns{i:02}")).collect();
    adapter
        .enroll(&names.iter().map(String::as_str).collect::<Vec<_>>())
        .await;
    let srv = server(&rig);
    let asked = tokio::spawn(async move {
        srv.hub_groups(will(proto::HubGroupsRequest::default()))
            .await
            .map(|r| r.into_inner())
    });
    for _ in 0..8 {
        let q = remote_group_query(&mut adapter).await;
        adapter
            .send(In::RemoteGroupResult(group_list(&q, &[], b"")))
            .await;
    }
    let r = asked.await.unwrap().unwrap();
    assert_eq!(r.namespaces.len(), 8);
    assert_eq!(r.next_after, "ns07");
    let srv = server(&rig);
    let asked = tokio::spawn(async move {
        srv.hub_groups(will(proto::HubGroupsRequest {
            after: "ns07".into(),
            ..Default::default()
        }))
        .await
        .map(|r| r.into_inner())
    });
    for _ in 0..2 {
        let q = remote_group_query(&mut adapter).await;
        adapter
            .send(In::RemoteGroupResult(group_list(&q, &[], b"")))
            .await;
    }
    let r = asked.await.unwrap().unwrap();
    assert_eq!(group_outcomes(&r), ["ns08=Complete", "ns09=Complete"]);
    assert!(r.next_after.is_empty());
}

/// An agent reads Hub groups as a person does. An adapter without
/// group-read.v1 is unsupported, and no enrolled list is reported.
#[tokio::test]
async fn hub_groups_need_group_read() {
    let rig = Rig::new().await;
    let r = server(&rig)
        .hub_groups(as_who(
            proto::HubGroupsRequest::default(),
            "",
            Some(&rig.agent),
        ))
        .await
        .unwrap()
        .into_inner();
    assert!(r.namespaces.is_empty());

    let mut adapter = rig.connect_find().await;
    let r = server(&rig)
        .hub_groups(will(proto::HubGroupsRequest::default()))
        .await
        .unwrap()
        .into_inner();
    assert!(r.namespaces.is_empty());
    assert_eq!(r.enrolled_unknown, ["hub"]);
    adapter.enroll(&["thmtz"]).await;
    let r = server(&rig)
        .hub_groups(will(proto::HubGroupsRequest::default()))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(group_outcomes(&r), ["thmtz=Unsupported(group_unsupported)"]);
    assert!(r.enrolled_unknown.is_empty());
}

fn ops_ref() -> proto::HubEntity {
    proto::HubEntity {
        namespace: "hub".into(),
        entity_id: "ops".into(),
    }
}

/// Another person's agent is never offered, even with a write grant.
#[tokio::test]
async fn hub_group_senders_are_the_caller_first_then_only_their_own_agents() {
    let rig = Rig::new().await;
    let mut adapter = rig.connect_groups().await;
    adapter.enroll(&["hub"]).await;
    {
        let mut conn = rig.conn();
        service::ensure_human(&mut conn, proto::EnsureHumanRequest { name: "ann".into() }).unwrap();
        service::register(
            &mut conn,
            &Caller {
                human: Some("ann".into()),
                ..Default::default()
            },
            proto::RegisterRequest {
                name: Some("eve".into()),
                ..Default::default()
            },
        )
        .unwrap();
    }
    let writer = |id: &str| mp::GroupParty {
        entity: Some(mp::EntityRef {
            namespace: "bbs".into(),
            entity_id: id.into(),
        }),
        member: false,
        write: true,
    };

    let srv = server(&rig);
    let asked = tokio::spawn(async move {
        srv.hub_group(will(proto::HubGroupRequest {
            group: Some(ops_ref()),
            senders: true,
            ..Default::default()
        }))
        .await
        .map(|r| r.into_inner())
    });
    let q = remote_group_query(&mut adapter).await;
    // Hub lists parties in ID order, which puts another person's agent ahead
    // of will.
    adapter
        .send(In::RemoteGroupResult(mp::GroupResult {
            query_id: q.query_id.clone(),
            result: Some(mp::group_result::Result::Info(mp::GroupInfo {
                group: Some(hub_group("hub", "ops")),
                parties: vec![writer("ann/eve"), writer("will"), writer("will/scout")],
                ..Default::default()
            })),
            ..Default::default()
        }))
        .await;
    let r = asked.await.unwrap().unwrap();
    assert_eq!(
        (r.senders.clone(), r.senders_complete),
        (vec!["will".to_string(), "scout".to_string()], true)
    );
}

/// In a group with open thread replies (D137), a thread reply may come from
/// the caller or any of their agents without a grant; a new root, or a reply
/// in a group without the setting, still offers only grant holders.
#[tokio::test]
async fn open_thread_replies_offer_every_sender_for_a_thread_reply_only() {
    let rig = Rig::new().await;
    rig.agent_named("sherlock");
    let mut adapter = rig.connect_groups().await;
    adapter.enroll(&["hub"]).await;
    for (open, thread_reply, want) in [
        (true, true, vec!["will", "scout", "sherlock"]),
        (true, false, vec!["scout"]),
        (false, true, vec!["scout"]),
    ] {
        let srv = server(&rig);
        let asked = tokio::spawn(async move {
            srv.hub_group(will(proto::HubGroupRequest {
                group: Some(ops_ref()),
                senders: true,
                thread_reply,
                ..Default::default()
            }))
            .await
            .map(|r| r.into_inner())
        });
        let q = remote_group_query(&mut adapter).await;
        adapter
            .send(In::RemoteGroupResult(mp::GroupResult {
                query_id: q.query_id.clone(),
                result: Some(mp::group_result::Result::Info(mp::GroupInfo {
                    group: Some(hub_group("hub", "ops")),
                    parties: vec![scout_party(true)],
                    open_thread_replies: open,
                })),
                ..Default::default()
            }))
            .await;
        let r = asked.await.unwrap().unwrap();
        let case = format!("open {open}, thread reply {thread_reply}");
        assert_eq!(r.senders, want, "{case}");
        assert!(r.senders_complete, "{case}");
        assert_eq!(r.open_thread_replies, open, "{case}");
    }
}

/// A group page, its history, and who the caller may post as.
#[tokio::test]
async fn a_hub_group_page_reads_info_history_and_senders() {
    let rig = Rig::new().await;
    let mut adapter = rig.connect_groups().await;
    adapter.enroll(&["hub"]).await;

    let srv = server(&rig);
    let asked = tokio::spawn(async move {
        srv.hub_group(will(proto::HubGroupRequest {
            group: Some(ops_ref()),
            ..Default::default()
        }))
        .await
        .map(|r| r.into_inner())
    });
    let q = remote_group_query(&mut adapter).await;
    let info = |q: &mp::GroupQuery, first: bool, parties: Vec<mp::GroupParty>, token: &[u8]| {
        mp::GroupResult {
            query_id: q.query_id.clone(),
            result: Some(mp::group_result::Result::Info(mp::GroupInfo {
                group: first.then(|| hub_group("hub", "ops")),
                parties,
                ..Default::default()
            })),
            next_page_token: token.to_vec(),
            ..Default::default()
        }
    };
    let ada = mp::GroupParty {
        entity: Some(mp::EntityRef {
            namespace: "hub".into(),
            entity_id: "ada".into(),
        }),
        member: true,
        write: false,
    };
    adapter
        .send(In::RemoteGroupResult(info(
            &q,
            true,
            vec![scout_party(true)],
            b"p2",
        )))
        .await;
    let r = asked.await.unwrap().unwrap();
    assert_eq!(r.outcome(), proto::FindOutcome::More);
    assert_eq!(r.group.as_ref().unwrap().display_name, "OPS");
    assert_eq!(r.parties[0].sender, "scout");
    assert_eq!(r.next_page_token, "cDI");

    // Senders: every page read, then only those holding a grant.
    let srv = server(&rig);
    let asked = tokio::spawn(async move {
        srv.hub_group(will(proto::HubGroupRequest {
            group: Some(ops_ref()),
            senders: true,
            ..Default::default()
        }))
        .await
        .map(|r| r.into_inner())
    });
    let q = remote_group_query(&mut adapter).await;
    adapter
        .send(In::RemoteGroupResult(info(
            &q,
            true,
            vec![scout_party(true)],
            b"p2",
        )))
        .await;
    let q2 = remote_group_query(&mut adapter).await;
    assert_eq!(
        q2.deadline_unix_micros, q.deadline_unix_micros,
        "one budget"
    );
    adapter
        .send(In::RemoteGroupResult(info(&q2, false, vec![ada], b"")))
        .await;
    let r = asked.await.unwrap().unwrap();
    assert_eq!(
        (r.senders.clone(), r.senders_complete),
        (vec!["scout".to_string()], true)
    );

    // A home that pages past 3: every sender, marked incomplete.
    let srv = server(&rig);
    let asked = tokio::spawn(async move {
        srv.hub_group(will(proto::HubGroupRequest {
            group: Some(ops_ref()),
            senders: true,
            ..Default::default()
        }))
        .await
        .map(|r| r.into_inner())
    });
    let mut first = true;
    for i in 0..3 {
        let q = remote_group_query(&mut adapter).await;
        let p = mp::GroupParty {
            entity: Some(mp::EntityRef {
                namespace: "hub".into(),
                entity_id: format!("p{i}"),
            }),
            member: true,
            write: false,
        };
        adapter
            .send(In::RemoteGroupResult(info(&q, first, vec![p], b"more")))
            .await;
        first = false;
    }
    let r = asked.await.unwrap().unwrap();
    assert_eq!(r.senders, ["will", "scout"]);
    assert!(!r.senders_complete);

    // History: a sender from another home than the group's is reported.
    let srv = server(&rig);
    let asked = tokio::spawn(async move {
        srv.hub_group_history(will(proto::HubGroupHistoryRequest {
            group: Some(ops_ref()),
            ..Default::default()
        }))
        .await
        .map(|r| r.into_inner())
    });
    let q = remote_group_query(&mut adapter).await;
    let record = |id: &str, ns: &str, entity: &str| mp::GroupHistoryRecord {
        id: Some(mp::MessageRef {
            namespace: "hub".into(),
            message_id: id.into(),
        }),
        authored_at_unix_micros: 1,
        original_sender: Some(mp::AddressRef {
            entity: Some(mp::EntityRef {
                namespace: ns.into(),
                entity_id: entity.into(),
            }),
            address_id: "native".into(),
            run_id: None,
        }),
        content_type: "text/plain; charset=utf-8".into(),
        body: b"hello".to_vec(),
        in_reply_to: None,
        ..Default::default()
    };
    adapter
        .send(In::RemoteGroupResult(mp::GroupResult {
            query_id: q.query_id.clone(),
            result: Some(mp::group_result::Result::History(mp::GroupHistory {
                records: vec![
                    // D133: a follow-up of m1, and a record whose thread is unknown.
                    mp::GroupHistoryRecord {
                        thread: Some(mp::ThreadRef {
                            group: Some(mp::EntityRef {
                                namespace: "hub".into(),
                                entity_id: "ops".into(),
                            }),
                            root: Some(mp::MessageRef {
                                namespace: "hub".into(),
                                message_id: "m1".into(),
                            }),
                        }),
                        ..record("m3", "hub", "ada")
                    },
                    mp::GroupHistoryRecord {
                        thread_unknown: true,
                        ..record("m2", "thmtz", "joey")
                    },
                    record("m1", "hub", "ada"),
                ],
            })),
            ..Default::default()
        }))
        .await;
    let r = asked.await.unwrap().unwrap();
    assert_eq!(r.outcome(), proto::FindOutcome::Complete);
    let reported: Vec<_> = r
        .records
        .iter()
        .map(|r| (r.body.as_str(), r.reported))
        .collect();
    assert_eq!(
        reported,
        [("hello", false), ("hello", true), ("hello", false)]
    );
    let threads: Vec<_> = r
        .records
        .iter()
        .map(|r| {
            (
                r.message_id.as_str(),
                r.thread_root_namespace.as_str(),
                r.thread_root_id.as_str(),
                r.thread_unknown,
            )
        })
        .collect();
    assert_eq!(
        threads,
        [
            ("m3", "hub", "m1", false),
            ("m2", "", "", true),
            ("m1", "", "", false)
        ]
    );

    // A group in this namespace is no Hub group.
    let err = server(&rig)
        .hub_group(will(proto::HubGroupRequest {
            group: Some(proto::HubEntity {
                namespace: "bbs".into(),
                entity_id: "ops".into(),
            }),
            ..Default::default()
        }))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::InvalidArgument);
    assert_eq!(waiting(&rig), 0, "no waiter is left behind");
}

/// D133: a thread reply first asks the group's home directory, as the
/// caller. Only a group whose default address supports thread replies gets
/// one, and the message carries the thread and the record answered.
#[tokio::test]
async fn hub_group_thread_replies_check_the_directory_first() {
    let rig = Rig::new().await;
    rig.publish(true);
    let (mut adapter, _) = rig.connect().await;
    let reply = |root: &str, parent: &str| {
        will(proto::HubGroupPostRequest {
            group: Some(ops_ref()),
            body: "agreed".into(),
            thread_root: root.into(),
            in_reply_to: parent.into(),
            ..Default::default()
        })
    };
    // A parent without a root is refused before any lookup.
    let err = server(&rig)
        .hub_group_post(reply("", "hub:f1"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::InvalidArgument, "{err:?}");
    // So is a malformed root: the thread is checked before the directory.
    let err = server(&rig)
        .hub_group_post(reply("r1", ""))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::InvalidArgument, "{err:?}");

    let group_with = |ops: &[mp::Operation]| mp::EntityDescriptor {
        addresses: vec![mp::AddressDescriptor {
            address: address("hub", "ops"),
            lifecycle: mp::Lifecycle::Active as i32,
            availability: mp::Availability::Online as i32,
            supported_operations: ops.iter().map(|&o| o as i32).collect(),
            is_default: true,
            ..Default::default()
        }],
        ..descriptor("hub", "ops", "group")
    };
    let answer = |q: mp::DirectoryQuery, d: mp::EntityDescriptor| {
        In::RemoteDirectoryResult(mp::DirectoryResult {
            query_id: q.query_id,
            entities: vec![d],
            ..Default::default()
        })
    };
    let next_query = async |adapter: &mut Adapter| loop {
        match adapter.next().await.unwrap() {
            Out::RemoteDirectoryQuery(q) => return q,
            Out::Published(_) => {}
            other => panic!("expected a remote directory query, got {other:?}"),
        }
    };

    // A home that doesn't advertise thread replies: refused, nothing stored.
    let srv = server(&rig);
    let asked = tokio::spawn(async move { srv.hub_group_post(reply("hub:r1", "")).await });
    let q = next_query(&mut adapter).await;
    assert_eq!((q.namespace.as_str(), q.entity_id.as_str()), ("hub", "ops"));
    let who = q.requester.clone().unwrap().entity.unwrap();
    assert_eq!(who.entity_id, "will", "asked as the caller");
    adapter
        .send(answer(q, group_with(&[mp::Operation::Send])))
        .await;
    let err = asked.await.unwrap().unwrap_err();
    assert_eq!(err.code(), tonic::Code::FailedPrecondition, "{err:?}");

    // One that does: the reply carries the thread and its parent.
    let srv = server(&rig);
    let asked = tokio::spawn(async move { srv.hub_group_post(reply("hub:r1", "hub:f1")).await });
    let q = next_query(&mut adapter).await;
    adapter
        .send(answer(
            q,
            group_with(&[mp::Operation::Send, mp::Operation::ThreadReply]),
        ))
        .await;
    asked.await.unwrap().unwrap();
    let (_, m) = adapter.outgoing().await;
    assert_eq!(m.body, b"agreed", "the refused reply was never stored");
    assert_eq!(
        m.thread,
        Some(mp::ThreadRef {
            group: Some(mp::EntityRef {
                namespace: "hub".into(),
                entity_id: "ops".into(),
            }),
            root: Some(mp::MessageRef {
                namespace: "hub".into(),
                message_id: "r1".into(),
            }),
        })
    );
    assert_eq!(
        m.in_reply_to,
        Some(mp::MessageRef {
            namespace: "hub".into(),
            message_id: "f1".into(),
        })
    );
}

/// D138: a thread reply may name cc, which D136's mention notes became.
/// One reply goes to the group, naming its cc; a local cc gets that same
/// message as a direct message that claims the thread. A bad cc refuses
/// the whole post, so nothing is sent.
#[tokio::test]
async fn a_hub_group_thread_reply_carries_its_cc() {
    let rig = Rig::new().await;
    rig.publish(true);
    let mut adapter = rig.connect_cc().await;
    let reply = |cc: &[&str], root: &str| {
        will(proto::HubGroupPostRequest {
            group: Some(ops_ref()),
            body: "can you look at this?".into(),
            thread_root: root.into(),
            cc: cc.iter().map(|m| m.to_string()).collect(),
            ..Default::default()
        })
    };
    let next_query = async |adapter: &mut Adapter| loop {
        match adapter.next().await.unwrap() {
            Out::RemoteDirectoryQuery(q) => return q,
            Out::Published(_) => {}
            other => panic!("expected a remote directory query, got {other:?}"),
        }
    };
    let threads = || {
        let mut d = descriptor("hub", "ops", "group");
        d.addresses = vec![mp::AddressDescriptor {
            address: address("hub", "ops"),
            lifecycle: mp::Lifecycle::Active as i32,
            availability: mp::Availability::Online as i32,
            supported_operations: vec![
                mp::Operation::Send as i32,
                mp::Operation::ThreadReply as i32,
            ],
            is_default: true,
            ..Default::default()
        }];
        d
    };
    let answer = |q: mp::DirectoryQuery| {
        In::RemoteDirectoryResult(mp::DirectoryResult {
            query_id: q.query_id,
            entities: vec![threads()],
            ..Default::default()
        })
    };

    // An unknown name, or a group, refuses the post: nothing is queued or
    // delivered.
    for bad in ["nobody", "@crew"] {
        let srv = server(&rig);
        let asked =
            tokio::spawn(async move { srv.hub_group_post(reply(&["scout", bad], "hub:r1")).await });
        let q = next_query(&mut adapter).await;
        adapter.send(answer(q)).await;
        let err = asked.await.unwrap().unwrap_err();
        assert!(
            matches!(
                err.code(),
                tonic::Code::InvalidArgument | tonic::Code::FailedPrecondition
            ),
            "{err:?}"
        );
        assert_eq!(rig.count("SELECT count(*) FROM integration_outbox"), 0);
        assert!(rig.read().is_empty());
    }

    // One reply, to the group, naming a local and a remote cc.
    let srv = server(&rig);
    let asked = tokio::spawn(async move {
        srv.hub_group_post(reply(&["scout", "id:ada@hub"], "hub:r1"))
            .await
    });
    let q = next_query(&mut adapter).await;
    adapter.send(answer(q)).await;
    let r = asked.await.unwrap().unwrap().into_inner();
    let (offer, m) = adapter.outgoing().await;
    assert_eq!(
        offer.destination, "",
        "the group's namespace holds the cc too"
    );
    assert_eq!(m.body, b"can you look at this?");
    assert_eq!(m.recipient, address("hub", "ops"));
    assert_eq!(
        m.cc,
        [
            address("bbs", "will/scout").unwrap(),
            address("hub", "ada").unwrap()
        ]
    );
    assert!(m.thread.is_some());
    // The local cc has the same message: a direct message claiming the
    // thread, to the group, with its cc.
    let mail = rig.read();
    assert_eq!(mail.len(), 1, "{mail:?}");
    assert_eq!(mail[0].id, r.message_id);
    assert_eq!(mail[0].from_name, "will");
    assert_eq!(mail[0].body, "can you look at this?");
    assert_eq!(mail[0].to_name.as_deref(), Some("id:ops@hub"));
    assert_eq!(mail[0].cc, ["scout", "id:ada@hub"]);
    assert_eq!(mail[0].thread_group.as_deref(), Some("id:ops@hub"));
    assert_eq!(mail[0].thread_root.as_deref(), Some("hub:r1"));
}

/// A post goes over the ordinary send path as the person or one of their
/// own agents, and its send state can be read back by them alone.
#[tokio::test]
async fn hub_group_posts_go_as_the_person_or_their_agent() {
    let rig = Rig::new().await;
    rig.publish(true);
    let post = |sender: &str| {
        will(proto::HubGroupPostRequest {
            group: Some(ops_ref()),
            sender: sender.into(),
            body: "hello, ops".into(),
            ..Default::default()
        })
    };
    let r = server(&rig)
        .hub_group_post(post("scout"))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(r.state, "pending");
    let from_will = server(&rig)
        .hub_group_post(post(""))
        .await
        .unwrap()
        .into_inner();
    let err = server(&rig)
        .hub_group_post(post("nobody"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::InvalidArgument, "{err:?}");

    // An agent posts only as itself, and reads only its own posts' states.
    let as_scout = |sender: &str| {
        as_who(
            proto::HubGroupPostRequest {
                group: Some(ops_ref()),
                sender: sender.into(),
                body: "from scout".into(),
                ..Default::default()
            },
            "",
            Some(&rig.agent),
        )
    };
    let by_scout = server(&rig)
        .hub_group_post(as_scout(""))
        .await
        .unwrap()
        .into_inner();
    let err = server(&rig)
        .hub_group_post(as_scout("will"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::InvalidArgument, "{err:?}");
    let scout_states = server(&rig)
        .hub_post_states(as_who(
            proto::HubPostStatesRequest {
                message_ids: vec![by_scout.message_id, from_will.message_id],
            },
            "",
            Some(&rig.agent),
        ))
        .await
        .unwrap()
        .into_inner();
    let got: Vec<_> = scout_states.states.iter().map(|s| s.message_id).collect();
    assert_eq!(got, [by_scout.message_id]);

    let states = server(&rig)
        .hub_post_states(will(proto::HubPostStatesRequest {
            message_ids: vec![r.message_id, from_will.message_id, 999_999],
        }))
        .await
        .unwrap()
        .into_inner();
    let got: Vec<_> = states
        .states
        .iter()
        .map(|s| (s.message_id, s.state.as_str()))
        .collect();
    assert_eq!(
        got,
        [(r.message_id, "pending"), (from_will.message_id, "pending")]
    );
}

// ---- D138: cc -------------------------------------------------------------

fn cc_hello(id: &str) -> pb::AdapterHello {
    pb::AdapterHello {
        capabilities: vec!["cc.v1".into()],
        ..hello(id)
    }
}

fn cc_request(to: &str, cc: &[&str], body: &str) -> proto::SendRequest {
    proto::SendRequest {
        cc: cc.iter().map(|c| c.to_string()).collect(),
        to: to.into(),
        body: body.into(),
        control: None,
        reply_to: None,
        not_to_owner: false,
        mailbox: None,
        new_mailbox: false,
        request_key: None,
    }
}

impl Rig {
    /// Send as agent `scout`, with cc, no adapter's support known.
    fn send_cc(&self, to: &str, cc: &[&str], body: &str) -> anyhow::Result<i64> {
        let out = service::send(&mut self.conn(), &agent(self), cc_request(to, cc, body));
        self.state.changed();
        Ok(out?.id.unwrap())
    }

    /// Connect as `hub`, listing cc.v1.
    async fn connect_cc(&self) -> Adapter {
        let adapter = self
            .connect_with(&self.token, cc_hello("hub"))
            .await
            .unwrap();
        Self::greeted(adapter, "hub").await.0
    }

    fn destinations(&self, message: i64) -> Vec<(String, String)> {
        db::integration::outbox_destinations(&self.conn(), message)
            .unwrap()
            .into_iter()
            .map(|d| (d.namespace, d.state))
            .collect()
    }

    /// Read as human `will`.
    fn read_will(&self) -> Vec<proto::Message> {
        service::read(&mut self.conn(), &human(), proto::ReadRequest::default())
            .unwrap()
            .messages
    }
}

impl Adapter {
    /// Wait until BBS has read every frame sent before this.
    async fn sync(&mut self, nonce: u64) {
        self.send(In::Ping(pb::Ping { nonce })).await;
        let Out::Pong(pong) = self.next().await.unwrap() else {
            panic!("expected pong");
        };
        assert_eq!(pong.nonce, nonce);
    }
}

fn address_run(namespace: &str, entity: &str, run: &str) -> mp::AddressRef {
    mp::AddressRef {
        run_id: Some(run.into()),
        ..address(namespace, entity).unwrap()
    }
}

fn refusal(a: Option<mp::AddressRef>, reason: &str) -> (Option<mp::AddressRef>, String) {
    (a, reason.to_string())
}

fn refusals(result: &pb::HandoffResult) -> Vec<(Option<mp::AddressRef>, String)> {
    result
        .refused
        .iter()
        .map(|r| (r.address.clone(), r.reason.clone()))
        .collect()
}

/// One message with cc leaves once per destination namespace, each
/// handoff with its own state and refusals; the scalar state is the
/// recipient's destination's, and a local cc has it at once.
#[tokio::test]
async fn a_cc_leaves_once_per_destination_with_its_own_state() {
    let rig = Rig::new().await;
    rig.publish(true);
    let id = rig
        .send_cc(
            "id:ada@hub",
            &["will", "id:kim@lab", "id:lee@lab"],
            "hello all",
        )
        .unwrap();
    let mail = rig.read_will();
    assert_eq!(mail.len(), 1, "{mail:?}");
    assert_eq!(mail[0].body, "hello all");
    assert_eq!(mail[0].to_name.as_deref(), Some("id:ada@hub"));
    assert_eq!(mail[0].cc, ["will", "id:kim@lab", "id:lee@lab"]);
    assert_eq!(
        rig.destinations(id),
        [
            ("hub".to_string(), "pending".to_string()),
            ("lab".to_string(), "pending".to_string())
        ]
    );
    assert_eq!(rig.outbox(id), ("pending".into(), None));

    let mut adapter = rig.connect_cc().await;
    let mut offers = HashMap::new();
    for _ in 0..2 {
        let (offer, m) = adapter.outgoing().await;
        assert_eq!(m.cc.len(), 3, "{m:?}");
        assert_eq!(m.recipient, address("hub", "ada"));
        offers.insert(offer.destination.clone(), offer);
    }
    // The recipient's namespace is the empty destination: the frame of a
    // message without cc is unchanged.
    let (to_hub, to_lab) = (&offers[""], &offers["lab"]);
    assert_eq!(to_hub.message, to_lab.message);
    assert_ne!(to_hub.handoff_id, to_lab.handoff_id);
    assert!(
        rig.until(WAIT, || rig
            .destinations(id)
            .iter()
            .all(|(_, state)| state == "sent"))
            .await
    );

    adapter
        .send(In::OutgoingResult(pb::HandoffResult {
            handoff_id: to_hub.handoff_id.clone(),
            disposition: pb::HandoffDisposition::Received as i32,
            ..Default::default()
        }))
        .await;
    adapter
        .send(In::OutgoingResult(pb::HandoffResult {
            handoff_id: to_lab.handoff_id.clone(),
            disposition: pb::HandoffDisposition::Received as i32,
            refused: vec![mp::AddressRefusal {
                address: address("lab", "lee"),
                reason: "recipient_unknown".into(),
                detail: "no such recipient".into(),
            }],
            ..Default::default()
        }))
        .await;
    adapter.sync(1).await;
    assert_eq!(rig.outbox(id), ("received".into(), None));
    let d = db::integration::outbox_destinations(&rig.conn(), id).unwrap();
    assert_eq!(
        d.iter()
            .map(|d| (d.namespace.as_str(), d.state.as_str(), d.refused.len()))
            .collect::<Vec<_>>(),
        [("hub", "received", 0), ("lab", "received", 1)]
    );
    assert_eq!(d[1].refused[0].address, address("lab", "lee"));
    // The sender hears which address was refused.
    let mail = rig.read();
    assert_eq!(mail.len(), 1, "{mail:?}");
    assert!(
        mail[0]
            .body
            .ends_with("did not reach id:lee@lab: the recipient is unknown."),
        "{}",
        mail[0].body
    );

    // Two destination rows in different states, and a recipient refused
    // while its namespace admitted a cc: the scalar is the recipient's.
    let id = rig
        .send_cc("id:ada@hub", &["id:bob@hub", "id:kim@lab"], "again")
        .unwrap();
    let mut offers = HashMap::new();
    for _ in 0..2 {
        let (offer, _) = adapter.outgoing().await;
        offers.insert(offer.destination.clone(), offer);
    }
    assert!(
        rig.until(WAIT, || rig
            .destinations(id)
            .iter()
            .all(|(_, state)| state == "sent"))
            .await
    );
    adapter
        .send(In::OutgoingResult(pb::HandoffResult {
            handoff_id: offers[""].handoff_id.clone(),
            disposition: pb::HandoffDisposition::Received as i32,
            refused: vec![mp::AddressRefusal {
                address: address("hub", "ada"),
                reason: "recipient_closed".into(),
                ..Default::default()
            }],
            ..Default::default()
        }))
        .await;
    adapter.sync(2).await;
    assert_eq!(
        rig.outbox(id),
        ("rejected".into(), Some("recipient_closed".into()))
    );
    assert_eq!(
        rig.destinations(id),
        [
            ("hub".to_string(), "received".to_string()),
            ("lab".to_string(), "sent".to_string())
        ]
    );
}

/// An adapter without cc.v1 is never offered a message with cc: work
/// queued before it connected is refused `cc_unsupported` with a notice,
/// a local recipient's remote cc is refused at once, and a remote
/// recipient's send with cc fails and stores nothing.
#[tokio::test]
async fn an_adapter_without_cc_is_never_offered_cc() {
    let rig = Rig::new().await;
    rig.publish(true);
    let queued = rig.send_cc("will", &["id:kim@lab"], "queued").unwrap();
    let plain = rig.send("id:ada@hub", "plain").unwrap().id.unwrap();
    assert_eq!(
        rig.destinations(queued),
        [("lab".to_string(), "pending".to_string())]
    );
    // The recipient is local: no scalar.
    assert_eq!(
        db::integration::outbox_state(&rig.conn(), queued).unwrap(),
        None
    );
    let (mut adapter, _) = rig.connect().await;
    let (_, m) = adapter.outgoing().await;
    assert_eq!(m.body, b"plain");
    rig.settle(plain, "sent").await;
    assert!(
        rig.until(WAIT, || rig.destinations(queued)
            == [("lab".to_string(), "rejected".to_string())])
            .await
    );
    let notice = notice_body(&rig, queued).expect("a notice");
    assert!(notice.contains("to id:kim@lab"), "{notice}");
    assert!(
        notice.contains("the integration does not support cc yet"),
        "{notice}"
    );

    // Through the RPC, which knows the connected adapter lacks cc.v1.
    let mut b = client(&rig, agent(&rig)).await;
    let before = rig.count("SELECT count(*) FROM messages");
    let err = b
        .send(cc_request("id:ada@hub", &["will"], "refused"))
        .await
        .unwrap_err();
    assert_eq!(code_of(&err), tonic::Code::FailedPrecondition, "{err:#}");
    assert!(err.to_string().contains("cc_unsupported"), "{err:#}");
    assert_eq!(rig.count("SELECT count(*) FROM messages"), before);
    let local = b
        .send(cc_request("will", &["id:kim@lab"], "local"))
        .await
        .unwrap()
        .id
        .unwrap();
    assert_eq!(
        rig.destinations(local),
        [("lab".to_string(), "rejected".to_string())]
    );
    assert!(notice_body(&rig, local).is_some());
    adapter.quiet().await;
}

/// A local send's cc is refused as its recipient would be, and the whole
/// send with it.
#[tokio::test]
async fn a_bad_local_cc_refuses_the_send() {
    let rig = Rig::new().await;
    rig.publish(true);
    service::group_register(
        &mut rig.conn(),
        &human(),
        proto::GroupRegisterRequest {
            group: "team".into(),
            ..Default::default()
        },
    )
    .unwrap();
    let before = rig.count("SELECT count(*) FROM messages");
    for (cc, why) in [
        ("@team", "cc_group"),
        ("team", "cc_group"),
        ("nobody", "no such agent or human"),
        ("will#m1", "mailbox"),
        ("scout", "equals the sender or recipient"),
        ("id:ada@hub", "equals the sender or recipient"),
    ] {
        let err = rig.send_cc("id:ada@hub", &[cc], "hi").unwrap_err();
        assert!(err.to_string().contains(why), "{cc}: {err:#}");
    }
    let err = rig.send_cc("@team", &["will"], "hi").unwrap_err();
    assert!(err.to_string().contains("cc"), "{err:#}");
    let eleven: Vec<String> = (0..11).map(|i| format!("id:a{i}@hub")).collect();
    let eleven: Vec<&str> = eleven.iter().map(String::as_str).collect();
    let err = rig.send_cc("will", &eleven, "hi").unwrap_err();
    assert!(err.to_string().contains("at most 10"), "{err:#}");
    assert_eq!(rig.count("SELECT count(*) FROM messages"), before);
    assert_eq!(rig.count("SELECT count(*) FROM integration_outbox"), 0);
}

/// BBS as a cc's destination home: each address named here is admitted
/// or refused on its own; a message to elsewhere, even a group thread's
/// follow-up, is delivered to its admitted cc.
#[tokio::test]
async fn a_cc_home_admits_each_address_on_its_own() {
    let rig = Rig::new().await;
    rig.publish(true);
    service::group_register(
        &mut rig.conn(),
        &human(),
        proto::GroupRegisterRequest {
            group: "team".into(),
            ..Default::default()
        },
    )
    .unwrap();
    let mut adapter = rig.connect_cc().await;
    let mut m = message("c1", "bob", "x", "to ada, cc us");
    m.recipient = address("hub", "ada");
    m.cc = vec![
        address("bbs", "will/scout").unwrap(),
        address("bbs", "nobody").unwrap(),
        address("bbs", "team").unwrap(),
        address_run("bbs", "will", "r1"),
        address("hub", "cy").unwrap(),
    ];
    // Not for BBS's namespace: as before D138 for the recipient's, and
    // never relayed for another.
    rejected(
        &adapter.offer("c0", m.encode_to_vec()).await,
        "recipient_unknown",
    );
    rejected(
        &adapter.offer_to("c0", "lab", m.encode_to_vec()).await,
        "route_not_authorized",
    );
    let result = adapter.offer_to("c1", "bbs", m.encode_to_vec()).await;
    received(&result);
    assert_eq!(
        refusals(&result),
        [
            refusal(address("bbs", "nobody"), "recipient_unknown"),
            refusal(address("bbs", "team"), "cc_group"),
            refusal(Some(address_run("bbs", "will", "r1")), "recipient_unknown"),
        ]
    );
    let mail = rig.read();
    assert_eq!(mail.len(), 1, "{mail:?}");
    assert_eq!(mail[0].body, "to ada, cc us");
    assert_eq!(mail[0].to_name.as_deref(), Some("id:ada@hub"));
    assert!(
        mail[0].cc.contains(&"id:cy@hub".to_string()),
        "{:?}",
        mail[0].cc
    );
    // Only scout was delivered.
    assert!(rig.read_will().is_empty());
    // The same message again for this destination is already known.
    let again = adapter.offer_to("c2", "bbs", m.encode_to_vec()).await;
    assert_eq!(
        again.disposition,
        pb::HandoffDisposition::AlreadyKnown as i32,
        "{again:?}"
    );

    // Nothing admitted: rejected, with each address's refusal.
    let mut none = message("c3", "bob", "x", "nobody here");
    none.recipient = address("hub", "ada");
    none.cc = vec![
        address("bbs", "team").unwrap(),
        address("bbs", "nobody").unwrap(),
    ];
    let result = adapter.offer_to("c3", "bbs", none.encode_to_vec()).await;
    rejected(&result, "cc_group");
    assert_eq!(
        refusals(&result),
        [
            refusal(address("bbs", "team"), "cc_group"),
            refusal(address("bbs", "nobody"), "recipient_unknown"),
        ]
    );
    // A recipient here that is refused refuses the cc admitted with it,
    // the same way whether it is absent or a group, so a cc's delivery
    // never tells the two apart.
    for (n, to) in ["nobody", "team"].into_iter().enumerate() {
        let mut m = message(&format!("r{n}"), "bob", "x", "to no one here");
        m.recipient = address("bbs", to);
        m.cc = vec![address("bbs", "will/scout").unwrap()];
        let result = adapter
            .offer_to(&format!("r{n}"), "bbs", m.encode_to_vec())
            .await;
        rejected(&result, "recipient_unknown");
        assert_eq!(result.detail, "no such recipient");
        assert_eq!(
            refusals(&result),
            [
                refusal(address("bbs", to), "recipient_unknown"),
                refusal(address("bbs", "will/scout"), "recipient_unknown"),
            ]
        );
    }
    assert!(rig.read().is_empty(), "scout got neither");

    // Naming no one here: not ours.
    let mut elsewhere = message("c4", "bob", "x", "not for us");
    elsewhere.recipient = address("hub", "ada");
    elsewhere.cc = vec![address("hub", "cy").unwrap()];
    rejected(
        &adapter
            .offer_to("c4", "bbs", elsewhere.encode_to_vec())
            .await,
        "route_not_authorized",
    );

    // A follow-up in another home's group thread reaches its cc here: the
    // thread metadata is admitted on a cc delivery (D138 item 4).
    let mut follow_up = message("c5", "bob", "x", "in the thread");
    follow_up.recipient = address("hub", "crew");
    follow_up.thread = Some(mp::ThreadRef {
        group: Some(mp::EntityRef {
            namespace: "hub".into(),
            entity_id: "crew".into(),
        }),
        root: message_ref("hub", "root1"),
    });
    follow_up.cc = vec![address("bbs", "will").unwrap()];
    let result = adapter
        .offer_to("c5", "bbs", follow_up.encode_to_vec())
        .await;
    received(&result);
    assert!(result.refused.is_empty(), "{result:?}");
    let mail = rig.read_will();
    assert_eq!(mail.len(), 1, "{mail:?}");
    assert_eq!(mail[0].body, "in the thread");
    assert_eq!(mail[0].to_name.as_deref(), Some("id:crew@hub"));
}

/// Find (D138): a cc'd original and its group copy, here both, are one
/// record, the original with its cc; a copy that fails the pair rule is a
/// record of its own.
#[tokio::test]
async fn find_shows_a_paired_original_and_copy_once() {
    let rig = Rig::new().await;
    rig.publish(true);
    rig.find_on(true);
    let mut adapter = rig.connect_cc().await;
    let cc = vec![address("bbs", "will/scout").unwrap()];
    for (id, copy_cc) in [("g1", cc.clone()), ("g2", Vec::new())] {
        let mut original = message(id, "bob", "x", &format!("pair {id}"));
        original.recipient = address("hub", "crew");
        original.cc = cc.clone();
        received(&adapter.offer_to(id, "bbs", original.encode_to_vec()).await);
        let copy_id = format!("{id}c");
        let mut copy = group_copy(
            &copy_id,
            "crew",
            "will/scout",
            ("hub", id),
            address("hub", "bob"),
        );
        copy.body = original.body.clone();
        copy.group_copy.as_mut().unwrap().original_cc = copy_cc;
        received(&adapter.offer(&copy_id, copy.encode_to_vec()).await);
    }
    let r = find(&mut adapter, find_query(&["pair"])).await;
    assert_eq!(r.error_code, "", "{r:?}");
    let records: Vec<_> = r.hits.iter().map(|h| h.record.clone().unwrap()).collect();
    let of = |id: &str| {
        records
            .iter()
            .filter(|r| r.excerpt.as_ref().unwrap().text == format!("pair {id}"))
            .count()
    };
    assert_eq!((of("g1"), of("g2")), (1, 2), "{records:?}");
    let g1 = records
        .iter()
        .find(|r| r.excerpt.as_ref().unwrap().text == "pair g1")
        .unwrap();
    assert!(g1.via.is_none(), "the original, not the copy: {g1:?}");
    assert_eq!(g1.cc.len(), 1, "{g1:?}");
    // An original before the window leaves the copy to stand for the pair.
    rig.conn()
        .execute(
            "UPDATE messages SET created_at = '2001-01-01T00:00:00.000000Z'
             WHERE origin_message_id = 'g1'",
            [],
        )
        .unwrap();
    let mut q = find_query(&["pair", "g1"]);
    q.since_unix_micros = Some(Utc::now().timestamp_micros() - 3_600_000_000);
    let r = find(&mut adapter, q).await;
    let records: Vec<_> = r.hits.iter().map(|h| h.record.clone().unwrap()).collect();
    assert_eq!(records.len(), 1, "{records:?}");
    assert!(records[0].via.is_some(), "the copy: {records:?}");
}

/// D138 item 4: a cc'd original and its group copy read with one pair key
/// and digest, so a runner takes one turn for them; a copy that fails the
/// pair rule has another digest.
#[tokio::test]
async fn an_original_and_its_copy_read_with_one_pair_digest() {
    let rig = Rig::new().await;
    rig.publish(true);
    let mut adapter = rig.connect_cc().await;
    let cc = vec![address("bbs", "will/scout").unwrap()];
    for (id, copy_cc) in [("p1", cc.clone()), ("p2", Vec::new())] {
        let mut original = message(id, "bob", "x", &format!("pair {id}"));
        original.recipient = address("hub", "crew");
        original.cc = cc.clone();
        received(&adapter.offer_to(id, "bbs", original.encode_to_vec()).await);
        let copy_id = format!("{id}c");
        let mut copy = group_copy(
            &copy_id,
            "crew",
            "will/scout",
            ("hub", id),
            address("hub", "bob"),
        );
        copy.body = original.body.clone();
        copy.group_copy.as_mut().unwrap().original_cc = copy_cc;
        received(&adapter.offer(&copy_id, copy.encode_to_vec()).await);
    }
    let mail = rig.read();
    assert_eq!(mail.len(), 4, "{mail:?}");
    let pair = |m: &proto::Message| (m.pair_key.clone().unwrap(), m.pair_digest.clone().unwrap());
    assert_eq!(pair(&mail[0]).0, "hub:p1");
    assert_eq!(pair(&mail[0]), pair(&mail[1]), "the copy pairs");
    assert_eq!(pair(&mail[2]).0, pair(&mail[3]).0, "the same original");
    assert_ne!(pair(&mail[2]).1, pair(&mail[3]).1, "but another cc");
    // Mail with no exact bytes carries none.
    rig.send("will", "native").unwrap();
    let native = rig.read_will();
    assert_eq!(native.last().unwrap().pair_key, None);
}

/// Connect as `hub` with cc.v1 and group reads, enrolled with `hub`.
async fn cc_groups_adapter(rig: &Rig) -> Adapter {
    let hello = pb::AdapterHello {
        capabilities: vec![
            "find.v1".into(),
            "namespaces.v1".into(),
            "group-read.v1".into(),
            "cc.v1".into(),
        ],
        ..hello("hub")
    };
    let adapter = rig.connect_with(&rig.token, hello).await.unwrap();
    let mut adapter = Rig::greeted(adapter, "hub").await.0;
    adapter.enroll(&["hub"]).await;
    adapter
}

/// The next directory query the adapter is asked, skipping catalogs.
async fn directory_query(adapter: &mut Adapter) -> mp::DirectoryQuery {
    loop {
        match adapter.next().await.unwrap() {
            Out::RemoteDirectoryQuery(q) => return q,
            Out::Published(_) => {}
            other => panic!("expected a remote directory query, got {other:?}"),
        }
    }
}

/// Group `crew@hub` as its home's directory lists it, taking thread replies.
fn crew_directory(q: mp::DirectoryQuery) -> In {
    let mut d = descriptor("hub", "crew", "group");
    d.addresses = vec![mp::AddressDescriptor {
        address: address("hub", "crew"),
        lifecycle: mp::Lifecycle::Active as i32,
        availability: mp::Availability::Online as i32,
        supported_operations: vec![
            mp::Operation::Send as i32,
            mp::Operation::ThreadReply as i32,
        ],
        is_default: true,
        ..Default::default()
    }];
    In::RemoteDirectoryResult(mp::DirectoryResult {
        query_id: q.query_id,
        entities: vec![d],
        ..Default::default()
    })
}

/// D138 item 6: reply-all from a cc'd original sent to a Hub group is a
/// follow-up under its root, once Directory says it is a group, the group's
/// history has the root and the replier may post. A failed check offers
/// the plain reply, and nothing is sent.
#[tokio::test]
async fn reply_all_from_a_cc_is_a_checked_thread_follow_up() {
    let rig = Rig::new().await;
    rig.publish(true);
    let mut adapter = cc_groups_adapter(&rig).await;
    let mut original = message("o1", "bob", "x", "who can take this?");
    original.recipient = address("hub", "crew");
    original.cc = vec![address("bbs", "will/scout").unwrap()];
    received(
        &adapter
            .offer_to("o1", "bbs", original.encode_to_vec())
            .await,
    );
    let id = rig.read()[0].id;
    let plan = |rig: &Rig| {
        let srv = server(rig);
        let req = as_who(
            proto::PlanReplyRequest {
                message_id: id,
                all: true,
                ..Default::default()
            },
            "",
            Some(&rig.agent),
        );
        tokio::spawn(async move { srv.plan_reply(req).await.map(|r| r.into_inner()) })
    };
    let root = |q: &mp::GroupQuery| {
        let Some(mp::group_query::Query::History(h)) = &q.query else {
            panic!("expected a history lookup, got {q:?}");
        };
        assert_eq!(h.message, message_ref("hub", "o1"), "one bounded lookup");
        In::RemoteGroupResult(mp::GroupResult {
            query_id: q.query_id.clone(),
            result: Some(mp::group_result::Result::History(mp::GroupHistory {
                records: vec![mp::GroupHistoryRecord {
                    id: message_ref("hub", "o1"),
                    original_sender: address("hub", "bob"),
                    authored_at_unix_micros: 1,
                    content_type: "text/plain".into(),
                    body: original.body.clone(),
                    cc: original.cc.clone(),
                    ..Default::default()
                }],
            })),
            ..Default::default()
        })
    };
    let info = |q: &mp::GroupQuery, open: bool| {
        In::RemoteGroupResult(mp::GroupResult {
            query_id: q.query_id.clone(),
            result: Some(mp::group_result::Result::Info(mp::GroupInfo {
                group: Some(hub_group("hub", "crew")),
                parties: vec![scout_party(false)],
                open_thread_replies: open,
            })),
            ..Default::default()
        })
    };

    // Open thread replies: the follow-up, with the original sender as cc.
    let asked = plan(&rig);
    let q = directory_query(&mut adapter).await;
    assert_eq!(q.entity_id, "crew");
    assert_eq!(
        q.requester
            .as_ref()
            .unwrap()
            .entity
            .as_ref()
            .unwrap()
            .entity_id,
        "will/scout",
        "asked as the caller"
    );
    adapter.send(crew_directory(q)).await;
    let q = remote_group_query(&mut adapter).await;
    adapter.send(root(&q)).await;
    let q = remote_group_query(&mut adapter).await;
    adapter.send(info(&q, true)).await;
    let r = asked.await.unwrap().unwrap();
    assert_eq!(r.offer, "");
    assert_eq!(r.to, "crew@hub");
    assert_eq!(r.group.unwrap().entity_id, "crew");
    assert_eq!(r.thread_root, "hub:o1");
    assert_eq!(r.cc, ["id:bob@hub"]);
    assert_eq!(r.quote, "", "a follow-up has no quote");

    // Closed replies and no grant: the plain reply to bob, offered.
    let asked = plan(&rig);
    let q = directory_query(&mut adapter).await;
    adapter.send(crew_directory(q)).await;
    let q = remote_group_query(&mut adapter).await;
    adapter.send(root(&q)).await;
    let q = remote_group_query(&mut adapter).await;
    adapter.send(info(&q, false)).await;
    let r = asked.await.unwrap().unwrap();
    assert!(
        r.offer.contains("scout may not post in crew@hub's threads"),
        "{}",
        r.offer
    );
    assert_eq!((r.to.as_str(), r.group), ("id:bob@hub", None));
    assert!(r.cc.is_empty());

    // Directory fails: no group reads at all, the plain reply offered.
    let asked = plan(&rig);
    let q = directory_query(&mut adapter).await;
    adapter
        .send(In::RemoteDirectoryResult(mp::DirectoryResult {
            query_id: q.query_id,
            error_code: "home_offline".into(),
            ..Default::default()
        }))
        .await;
    let r = asked.await.unwrap().unwrap();
    assert!(
        r.offer
            .contains("could not tell whether crew@hub is a group (home_offline"),
        "{}",
        r.offer
    );
    assert_eq!(
        rig.count("SELECT count(*) FROM integration_outbox"),
        0,
        "nothing was sent"
    );
}

// ---- group copies of messages sent here ------------------------------------

/// The copy a group on `hub` makes of `o` for `to`, as message `id`.
fn copy_of(o: &mp::Message, id: &str, to: &str) -> mp::Message {
    mp::Message {
        sender: o.recipient.clone(),
        content_type: o.content_type.clone(),
        body: o.body.clone(),
        thread: o.thread.clone(),
        group_copy: Some(mp::GroupCopy {
            original: o.id.clone(),
            original_sender: o.sender.clone(),
            original_cc: o.cc.clone(),
        }),
        ..message(id, "x", to, "")
    }
}

/// Answer the directory query a threaded post to `ops@hub` makes.
async fn ops_takes_threads(adapter: &mut Adapter) {
    let q = directory_query(adapter).await;
    let In::RemoteDirectoryResult(mut r) = crew_directory(q) else {
        unreachable!()
    };
    let d = &mut r.entities[0];
    d.entity.as_mut().unwrap().entity_id = "ops".into();
    d.addresses[0].address = address("hub", "ops");
    adapter.send(In::RemoteDirectoryResult(r)).await;
}

/// Another home can't put words in a native entity's mouth: a copy naming a
/// message of this board's is refused, with one detail, unless every part it
/// claims is as sent.
#[tokio::test]
async fn a_copy_of_our_own_message_is_taken_only_as_sent() {
    let rig = Rig::new().await;
    rig.publish(true);
    rig.agent_named("conchita");
    let mut adapter = rig.connect_cc().await;
    let srv = server(&rig);
    let post = tokio::spawn(async move {
        srv.hub_group_post(will(proto::HubGroupPostRequest {
            group: Some(ops_ref()),
            sender: "scout".into(),
            body: "the build is green".into(),
            thread_root: "hub:r1".into(),
            cc: vec!["id:ada@hub".into(), "id:bob@hub".into()],
            ..Default::default()
        }))
        .await
    });
    ops_takes_threads(&mut adapter).await;
    post.await.unwrap().unwrap();
    let (_, sent) = adapter.outgoing().await;
    // Mail scout sent someone else, and mail between natives.
    rig.send("id:ada@hub", "just for ada").unwrap();
    let (_, private) = adapter.outgoing().await;
    let native = rig.send("will", "just for will").unwrap().id.unwrap();
    let native = db::cc::common(&rig.conn(), native).unwrap().unwrap();

    type Forge = fn(&mut mp::Message);
    let forgeries: [(&str, Forge); 12] = [
        ("body", |m| m.body = b"the build is red".to_vec()),
        ("sender", |m| {
            m.group_copy.as_mut().unwrap().original_sender = address("bbs", "will")
        }),
        ("unknown sender", |m| {
            m.group_copy.as_mut().unwrap().original_sender = address("bbs", "nobody")
        }),
        ("run", |m| {
            m.group_copy.as_mut().unwrap().original_sender =
                Some(address_run("bbs", "will/scout", "r1"))
        }),
        ("group", |m| {
            m.sender = address("hub", "team");
            m.thread.as_mut().unwrap().group = address("hub", "team").unwrap().entity;
        }),
        ("message", |m| {
            m.group_copy.as_mut().unwrap().original = message_ref("bbs", "never-sent")
        }),
        ("no cc", |m| {
            m.group_copy.as_mut().unwrap().original_cc.clear()
        }),
        ("cc order", |m| {
            m.group_copy.as_mut().unwrap().original_cc.reverse()
        }),
        ("another cc", |m| {
            m.group_copy.as_mut().unwrap().original_cc[0] = address("hub", "eve").unwrap()
        }),
        ("no thread", |m| m.thread = None),
        ("another thread", |m| {
            m.thread.as_mut().unwrap().root = message_ref("hub", "r2")
        }),
        ("another home's group", |m| {
            m.id.as_mut().unwrap().namespace = "lab".into();
            m.sender = address("lab", "ops");
            m.thread.as_mut().unwrap().group = address("lab", "ops").unwrap().entity;
        }),
    ];
    let mut details = std::collections::HashSet::new();
    for (i, (what, forge)) in forgeries.into_iter().enumerate() {
        let mut m = copy_of(&sent, &format!("f{i}"), "will/conchita");
        forge(&mut m);
        let r = adapter.offer(&format!("f{i}"), m.encode_to_vec()).await;
        assert_eq!(r.reason, "invalid_message", "{what}: {r:?}");
        details.insert(r.detail);
    }
    for (id, o) in [("p1", &private), ("p2", &native)] {
        // Its words, as if to the group.
        let mut m = copy_of(o, id, "will/conchita");
        m.sender = address("hub", "ops");
        let r = adapter.offer(id, m.encode_to_vec()).await;
        rejected(&r, "invalid_message");
        details.insert(r.detail);
    }
    assert_eq!(details.len(), 1, "{details:?}");
    // The poster's own message is not copied back to it.
    let own = copy_of(&sent, "own", "will/scout");
    rejected(
        &adapter.offer("own", own.encode_to_vec()).await,
        "invalid_message",
    );
    assert_eq!(
        rig.count("SELECT count(*) FROM messages WHERE origin_namespace != 'bbs'"),
        0
    );

    // As sent, it is taken, once.
    let copy = copy_of(&sent, "c1", "will/conchita").encode_to_vec();
    received(&adapter.offer("h1", copy.clone()).await);
    let again = adapter.offer("h2", copy).await;
    assert_eq!(
        again.disposition,
        pb::HandoffDisposition::AlreadyKnown as i32
    );
}

/// Members here get each other's posts, an agent's and a human's: shown by
/// native name via the group, and answered natively.
#[tokio::test]
async fn members_here_get_each_others_group_posts() {
    let rig = Rig::new().await;
    rig.publish(true);
    rig.find_on(true);
    let conchita = Caller {
        token: Some(rig.agent_named("conchita")),
        ..Default::default()
    };
    let mut adapter = cc_groups_adapter(&rig).await;
    let post = |sender: &str, body: &str| {
        will(proto::HubGroupPostRequest {
            group: Some(ops_ref()),
            sender: sender.into(),
            body: body.into(),
            ..Default::default()
        })
    };
    server(&rig)
        .hub_group_post(post("scout", "from the agent"))
        .await
        .unwrap();
    let (_, by_scout) = adapter.outgoing().await;
    server(&rig)
        .hub_group_post(post("", "from the human"))
        .await
        .unwrap();
    let (_, by_will) = adapter.outgoing().await;
    for (id, o, to) in [
        ("c1", &by_scout, "will"),
        ("c2", &by_scout, "will/conchita"),
        ("c3", &by_will, "will/conchita"),
        ("c4", &by_will, "will/scout"),
    ] {
        received(&adapter.offer(id, copy_of(o, id, to).encode_to_vec()).await);
    }
    let shown = |mail: &[proto::Message]| -> Vec<(String, String)> {
        mail.iter()
            .map(|m| (m.group_copy_sender().unwrap(), m.body.clone()))
            .collect()
    };
    let line = |by: &str, body: &str| (format!("{by} via id:ops@hub"), body.to_string());
    let hers = service::read(&mut rig.conn(), &conchita, proto::ReadRequest::default())
        .unwrap()
        .messages;
    assert_eq!(
        shown(&hers),
        [
            line("scout", "from the agent"),
            line("will", "from the human")
        ]
    );
    assert_eq!(
        hers[0].from_kind(),
        proto::Kind::Remote,
        "the group sent it"
    );
    let wills = rig.read_will();
    assert_eq!(shown(&wills), [line("scout", "from the agent")]);
    assert_eq!(shown(&rig.read()), [line("will", "from the human")]);

    // A reply goes to the author here, answering the original, and leaves
    // nothing for the Hub.
    let out = rig.count("SELECT count(*) FROM integration_outbox");
    for (m, to) in [(&hers[0], "scout"), (&hers[1], "will")] {
        assert_eq!(reply_as(&rig, &conchita, m.id, "thanks").unwrap().to, to);
    }
    assert_eq!(rig.count("SELECT count(*) FROM integration_outbox"), out);
    let original = by_scout.id.as_ref().unwrap();
    let answer = &rig.read()[0];
    assert_eq!(answer.body, "thanks");
    let answered: i64 = answer.in_reply_to.as_ref().unwrap().parse().unwrap();
    let row = db::integration::by_origin(&rig.conn(), "bbs", &original.message_id).unwrap();
    assert_eq!(row.unwrap().0, answered);

    // Reply-all is a follow-up under the original, with its author as cc.
    let srv = server(&rig);
    let id = hers[0].id;
    let token = conchita.token.clone().unwrap();
    let plan = tokio::spawn(async move {
        srv.plan_reply(as_who(
            proto::PlanReplyRequest {
                message_id: id,
                all: true,
                ..Default::default()
            },
            "",
            Some(&token),
        ))
        .await
    });
    ops_takes_threads(&mut adapter).await;
    let q = remote_group_query(&mut adapter).await;
    let mut party = scout_party(true);
    party.entity = address("bbs", "will/conchita").unwrap().entity;
    adapter
        .send(In::RemoteGroupResult(mp::GroupResult {
            query_id: q.query_id,
            result: Some(mp::group_result::Result::Info(mp::GroupInfo {
                group: Some(hub_group("hub", "ops")),
                parties: vec![party],
                open_thread_replies: true,
            })),
            ..Default::default()
        }))
        .await;
    let r = plan.await.unwrap().unwrap().into_inner();
    assert_eq!(r.offer, "");
    assert_eq!(r.to, "ops@hub");
    assert_eq!(r.thread_root, format!("bbs:{}", original.message_id));
    assert_eq!(r.cc, ["id:will/scout@bbs"]);

    // Find gives the original, once.
    let r = find(&mut adapter, find_query(&["agent"])).await;
    assert_eq!(hit_texts(&r), ["from the agent"]);
    assert!(r.hits[0].record.as_ref().unwrap().via.is_none());
}

/// A member here who was cc'd has the original, so the group's copy arrives
/// read; another member's is unread.
#[tokio::test]
async fn a_member_here_who_was_ccd_gets_the_post_unread_once() {
    let rig = Rig::new().await;
    rig.publish(true);
    let conchita = Caller {
        token: Some(rig.agent_named("conchita")),
        ..Default::default()
    };
    let mut adapter = rig.connect_cc().await;
    let original = rig.send_cc("id:ops@hub", &["will"], "look").unwrap();
    let (_, sent) = adapter.outgoing().await;
    for (id, to) in [("c1", "will"), ("c2", "will/conchita")] {
        received(
            &adapter
                .offer(id, copy_of(&sent, id, to).encode_to_vec())
                .await,
        );
    }
    let mine = rig.read_will();
    assert_eq!(mine.iter().map(|m| m.id).collect::<Vec<_>>(), [original]);
    let hers = service::read(&mut rig.conn(), &conchita, proto::ReadRequest::default())
        .unwrap()
        .messages;
    assert_eq!(hers.len(), 1, "{hers:?}");
    assert_eq!(hers[0].original_from.as_deref(), Some("scout"));
    assert_eq!(hers[0].cc, ["will"]);
}
