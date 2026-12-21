//! The adapter end to end, in process: a real BBS server (`bbs serve` with
//! its integration listener, on a board in a temporary directory) on one
//! side, and a scripted Hub relay on the other, which the test drives frame
//! by frame and signs for as Hub's `hub` namespace would.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use bbs_core::hub_proto::integration as pb;
use bbs_core::hub_proto::msgproto_v1 as mp;
use bbs_core::{backend, db, proto, service};
use bbs_hub_adapter::store::{Binding, Direction, Store};
use bbs_hub_adapter::{Adapter, Options, Settings, now_micros, sign, verify};
use ed25519_dalek::SigningKey;
use mp::federation_frame::Payload as F;
use prost::Message as _;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_stream::wrappers::{ReceiverStream, TcpListenerStream};
use tonic::{Request, Response, Status, Streaming};

const WAIT: Duration = Duration::from_secs(10);
const QUIET: Duration = Duration::from_millis(500);
const TEXT: &str = "text/plain; charset=utf-8";

// Public test keys: Hub's namespace authority and installation, and this
// BBS installation's.
fn key(b: u8) -> SigningKey {
    SigningKey::from_bytes(&[b; 32])
}
const HUB_AUTHORITY: u8 = 1;
const HUB_INSTALLATION: u8 = 2;
const BBS_AUTHORITY: u8 = 3;
const BBS_INSTALLATION: u8 = 4;

fn credential(authority: u8, namespace: &str, installation: &str, subject: u8) -> mp::SignedRecord {
    sign::sign(
        &key(authority),
        mp::RecordKind::InstallationCredential,
        mp::InstallationCredential {
            namespace: namespace.into(),
            installation_id: installation.into(),
            public_key: key(subject).verifying_key().to_bytes().to_vec(),
            permissions: vec![
                mp::InstallationPermission::AssertSenders as i32,
                mp::InstallationPermission::HostNamespace as i32,
            ],
        }
        .encode_to_vec(),
    )
}

// ---- BBS --------------------------------------------------------------------

/// A BBS server in namespace `bbs` with human `will`, his agent `scout`
/// (entity `will/scout`) and integration `hub`, publishing.
struct Bbs {
    dir: tempfile::TempDir,
    main: SocketAddr,
    integration: SocketAddr,
    token: String,
    agent: String,
    task: JoinHandle<anyhow::Result<()>>,
}

impl Bbs {
    async fn start() -> Bbs {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = db::open(&dir.path().join("bbs.db")).unwrap();
        db::migrate_in(&mut conn, Some("bbs")).unwrap();
        service::ensure_human(
            &mut conn,
            proto::EnsureHumanRequest {
                name: "will".into(),
            },
        )
        .unwrap();
        let agent = service::register(
            &mut conn,
            &service::Caller {
                human: Some("will".into()),
                ..Default::default()
            },
            proto::RegisterRequest {
                name: Some("scout".into()),
                ..Default::default()
            },
        )
        .unwrap()
        .token;
        let token = service::integration::admin_add(&mut conn, "hub").unwrap();
        service::integration::admin_publish(&mut conn, "hub", true).unwrap();
        drop(conn);
        // Ports are picked free, then bound by the server: retry if another
        // test took one in between.
        for _ in 0..5 {
            let (main, integration) = {
                let a = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let b = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                (a.local_addr().unwrap(), b.local_addr().unwrap())
            };
            let path = dir.path().to_path_buf();
            let task = tokio::spawn(async move {
                bbs_server::serve::run(
                    main,
                    None,
                    Some(integration),
                    &path,
                    Some("bbs"),
                    false,
                    bbs_core::protocol::Policy::default(),
                    service::TimerLimits::default(),
                )
                .await
            });
            let start = tokio::time::Instant::now();
            loop {
                if tokio::net::TcpStream::connect(integration).await.is_ok() {
                    return Bbs {
                        dir,
                        main,
                        integration,
                        token,
                        agent,
                        task,
                    };
                }
                if task.is_finished() {
                    break;
                }
                assert!(start.elapsed() < WAIT, "BBS did not start");
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
        panic!("BBS could not bind its ports");
    }

    fn db(&self) -> rusqlite::Connection {
        db::open(&self.dir.path().join("bbs.db")).unwrap()
    }

    /// Send as agent `scout`; returns the message's ID.
    async fn send(&self, to: &str, body: &str) -> i64 {
        self.send_cc(to, &[], body).await
    }

    /// Send as agent `scout` with cc; returns the message's ID.
    async fn send_cc(&self, to: &str, cc: &[&str], body: &str) -> i64 {
        let remote = backend::Remote::connect(
            &self.main.to_string(),
            service::Caller {
                token: Some(self.agent.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        backend::Backend::Remote(remote)
            .send(proto::SendRequest {
                cc: cc.iter().map(|c| c.to_string()).collect(),
                to: to.into(),
                body: body.into(),
                control: None,
                reply_to: None,
                not_to_owner: false,
                mailbox: None,
                new_mailbox: false,
                request_key: None,
            })
            .await
            .unwrap()
            .id
            .unwrap()
    }

    fn outbox(&self, message: i64) -> (String, Option<String>) {
        db::integration::outbox_state(&self.db(), message)
            .unwrap()
            .unwrap_or_default()
    }

    /// The stored bytes of the imported message with origin `hub:id`.
    fn imported(&self, id: &str) -> Option<Vec<u8>> {
        db::integration::origin_bytes(&self.db(), "hub", id)
            .unwrap()
            .flatten()
    }
}

impl Drop for Bbs {
    fn drop(&mut self) {
        self.task.abort();
    }
}

// ---- the relay -----------------------------------------------------------------

type Conn = (
    Streaming<mp::FederationFrame>,
    mpsc::Sender<Result<mp::FederationFrame, Status>>,
);

struct FakeRelay(mpsc::Sender<Conn>);

#[tonic::async_trait]
impl mp::federation_server::Federation for FakeRelay {
    type ConnectStream = ReceiverStream<Result<mp::FederationFrame, Status>>;

    async fn connect(
        &self,
        req: Request<Streaming<mp::FederationFrame>>,
    ) -> Result<Response<Self::ConnectStream>, Status> {
        let (tx, rx) = mpsc::channel(64);
        self.0
            .send((req.into_inner(), tx))
            .await
            .map_err(|_| Status::unavailable("the test has finished"))?;
        Ok(Response::new(ReceiverStream::new(rx)))
    }
}

/// A scripted relay for namespace `hub`, trusting `hub` and `bbs`.
struct Relay {
    addr: SocketAddr,
    conns: mpsc::Receiver<Conn>,
    /// Whether its hello lists find.v1.
    find: bool,
    /// Whether its hello lists group-read.v1.
    group: bool,
    /// Whether the adapter's hello is to list cc.v1: streams that differ
    /// are let go (see [`Relay::open`]).
    cc: bool,
}

/// One adapter's stream at the relay.
struct Peer {
    rx: Streaming<mp::FederationFrame>,
    tx: mpsc::Sender<Result<mp::FederationFrame, Status>>,
    hello: mp::PeerHello,
}

fn binding(namespace: &str, authority: u8) -> mp::NamespaceBinding {
    mp::NamespaceBinding {
        namespace: namespace.into(),
        authority_public_key: key(authority).verifying_key().to_bytes().to_vec(),
        revision: 1,
        disabled: false,
    }
}

impl Relay {
    async fn start() -> Relay {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, conns) = mpsc::channel(4);
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(mp::federation_server::FederationServer::new(FakeRelay(tx)))
                .serve_with_incoming(TcpListenerStream::new(listener)),
        );
        Relay {
            addr,
            conns,
            find: false,
            group: false,
            cc: true,
        }
    }

    /// Take the next stream through hello, trust and route registration,
    /// until `adapter` has it ready.
    async fn accept(&mut self, adapter: &Running) -> Peer {
        let mut peer = self.open().await;
        peer.trust().await;
        let claim = peer.route().await;
        peer.route_result(claim, true).await;
        adapter.ready(&peer).await;
        peer
    }

    /// Take the next stream through the hellos, whose hello lists cc.v1
    /// as `self.cc` says. D138: a stream opened before the adapter heard
    /// BBS's hello lacks cc.v1 and registers no route; BBS's hello ends it
    /// when it lists cc.v1, and the next stream lists it too.
    async fn open(&mut self) -> Peer {
        loop {
            let mut peer = self.open_any().await;
            if peer.cc() == self.cc {
                return peer;
            }
            while peer.next_any().await.is_some() {}
        }
    }

    async fn open_any(&mut self) -> Peer {
        let (rx, tx) = timeout(WAIT, self.conns.recv())
            .await
            .expect("the adapter connects")
            .unwrap();
        tx.send(Ok(frame(F::Hello(mp::PeerHello {
            protocol_major: 1,
            installation_id: "hub-1".into(),
            connection_id: "relay-conn".into(),
            build: "fake relay".into(),
            serves_relay: true,
            capabilities: [(self.find, "find.v1"), (self.group, "group-read.v1")]
                .into_iter()
                .filter(|(on, _)| *on)
                .map(|(_, c)| c.to_string())
                .collect(),
        }))))
        .await
        .unwrap();
        let mut peer = Peer {
            rx,
            tx,
            hello: Default::default(),
        };
        let F::Hello(hello) = peer.next().await else {
            panic!("the first frame is a hello");
        };
        assert_eq!(
            (hello.protocol_major, hello.installation_id.as_str()),
            (1, "bbs-1")
        );
        assert!(
            hello.capabilities == ["find.v1", "group-read.v1"]
                || hello.capabilities == ["find.v1", "group-read.v1", "cc.v1"],
            "{:?}",
            hello.capabilities
        );
        peer.hello = hello;
        peer
    }
}

fn frame(p: F) -> mp::FederationFrame {
    mp::FederationFrame { payload: Some(p) }
}

impl Peer {
    /// Whether the adapter's hello listed cc.v1: BBS's did (D138).
    fn cc(&self) -> bool {
        self.hello.capabilities.iter().any(|c| c == "cc.v1")
    }

    /// Answer the trust query that opens every stream.
    async fn trust(&mut self) {
        let F::TrustQuery(q) = self.next().await else {
            panic!("trust is refreshed before the route is claimed");
        };
        self.send(F::TrustPage(mp::TrustPage {
            query_id: q.query_id,
            bindings: vec![binding("hub", HUB_AUTHORITY), binding("bbs", BBS_AUTHORITY)],
            ..Default::default()
        }))
        .await;
    }

    /// Read the route claim, checked.
    async fn route(&mut self) -> mp::RouteClaim {
        let F::RegisterRoute(reg) = self.next().await else {
            panic!("then the route is claimed");
        };
        let claim_rec = reg.claim.unwrap();
        sign::verify(&claim_rec, mp::RecordKind::RouteClaim).unwrap();
        let claim = mp::RouteClaim::decode(claim_rec.payload.as_slice()).unwrap();
        assert_eq!(claim.namespace, "bbs");
        assert_eq!(claim.connection_id, self.hello.connection_id);
        assert_eq!(
            reg.credential.unwrap(),
            credential(BBS_AUTHORITY, "bbs", "bbs-1", BBS_INSTALLATION)
        );
        claim
    }

    async fn route_result(&self, claim: mp::RouteClaim, accepted: bool) {
        self.send(F::RouteResult(mp::RouteResult {
            claim_id: claim.claim_id,
            namespace: "bbs".into(),
            accepted,
            error_code: if accepted { "" } else { "route_conflict" }.into(),
            ..Default::default()
        }))
        .await;
    }

    /// The next frame, heartbeats included; None when the stream ends.
    async fn next_any(&mut self) -> Option<F> {
        timeout(WAIT, self.rx.message())
            .await
            .expect("a frame in time")
            .ok()
            .flatten()
            .map(|f| f.payload.expect("a payload"))
    }

    /// The next frame that is not a heartbeat.
    async fn next(&mut self) -> F {
        loop {
            let f = timeout(WAIT, self.rx.message())
                .await
                .expect("a frame in time")
                .expect("the stream is up")
                .expect("the stream is open");
            match f.payload.expect("a payload") {
                F::Heartbeat(_) => continue,
                p => return p,
            }
        }
    }

    /// Any frame but heartbeats within a short while.
    async fn quiet(&mut self) -> Option<F> {
        timeout(QUIET, self.next()).await.ok()
    }

    /// Wait until the adapter has read every frame sent before this: it
    /// refuses a transfer with an invalid handoff ID as it reads it. No other
    /// frame may come first.
    async fn barrier(&mut self) {
        self.send(F::Transfer(mp::Transfer {
            destination: String::new(),
            handoff_id: "barrier!".into(),
            envelope: None,
        }))
        .await;
        let r = self.result().await;
        assert_eq!(
            (r.handoff_id.as_str(), r.error_code.as_str()),
            ("barrier!", "invalid_message")
        );
    }

    async fn send(&self, p: F) {
        self.tx.send(Ok(frame(p))).await.unwrap();
    }

    async fn transfer(&self, handoff: &str, envelope: mp::SignedEnvelope) {
        self.transfer_to(handoff, "", envelope).await;
    }

    /// A transfer for `destination` (D138; empty is the recipient's
    /// namespace).
    async fn transfer_to(&self, handoff: &str, destination: &str, envelope: mp::SignedEnvelope) {
        self.send(F::Transfer(mp::Transfer {
            destination: destination.into(),
            handoff_id: handoff.into(),
            envelope: Some(envelope),
        }))
        .await;
    }

    async fn result(&mut self) -> mp::TransferResult {
        match self.next().await {
            F::TransferResult(r) => r,
            other => panic!("expected a transfer result, got {other:?}"),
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

/// A message from `will@hub` to `to@bbs`.
fn hub_message(id: &str, to: &str, body: &str) -> mp::Message {
    mp::Message {
        id: Some(mp::MessageRef {
            namespace: "hub".into(),
            message_id: id.into(),
        }),
        sender: address("hub", "will"),
        recipient: address("bbs", to),
        authored_at_unix_micros: now_micros(),
        expires_at_unix_micros: Some(now_micros() + 3_600_000_000),
        content_type: TEXT.into(),
        body: body.as_bytes().to_vec(),
        kind: mp::MessageKind::Application as i32,
        ..Default::default()
    }
}

/// Hub's envelope for `message`'s exact bytes.
fn hub_envelope(message: &[u8]) -> mp::SignedEnvelope {
    mp::SignedEnvelope {
        message: Some(sign::sign(
            &key(HUB_INSTALLATION),
            mp::RecordKind::Message,
            message.to_vec(),
        )),
        credential: Some(credential(HUB_AUTHORITY, "hub", "hub-1", HUB_INSTALLATION)),
    }
}

// ---- the adapter -------------------------------------------------------------------

fn options() -> Options {
    Options {
        heartbeat: Duration::from_millis(500),
        peer_timeout: Duration::from_secs(10),
        reply_timeout: Duration::from_secs(5),
        backoff_min: Duration::from_millis(50),
        backoff_max: Duration::from_millis(400),
        sweep: Duration::from_millis(200),
        poll: Duration::from_millis(100),
        retention: None,
        drain: Duration::from_secs(2),
    }
}

fn settings(bbs: SocketAddr, relay: SocketAddr, token: &str, namespace: &str) -> Settings {
    Settings {
        namespace: namespace.into(),
        installation_id: "bbs-1".into(),
        integration_id: "hub".into(),
        bbs_endpoint: format!("http://{bbs}"),
        relay_endpoint: format!("http://{relay}"),
        token: token.into(),
        token_file: None,
        key: key(BBS_INSTALLATION),
        credential: credential(BBS_AUTHORITY, "bbs", "bbs-1", BBS_INSTALLATION),
    }
}

type Ask = std::sync::Arc<
    dyn Fn(
            mp::DirectoryQuery,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = mp::DirectoryResult> + Send>>
        + Send
        + Sync,
>;

type AskFind = std::sync::Arc<
    dyn Fn(
            mp::FindQuery,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = mp::FindResult> + Send>>
        + Send
        + Sync,
>;

type AskContext = std::sync::Arc<
    dyn Fn(
            mp::FindContextQuery,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = mp::FindContextResult> + Send>>
        + Send
        + Sync,
>;

type AskGroup = std::sync::Arc<
    dyn Fn(
            mp::GroupQuery,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = mp::GroupResult> + Send>>
        + Send
        + Sync,
>;

type Ready = std::sync::Arc<
    dyn Fn(String) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>>
        + Send
        + Sync,
>;

type BbsReady = std::sync::Arc<
    dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>> + Send + Sync,
>;

struct Running {
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<anyhow::Result<()>>,
    /// Ask the relay a directory query as BBS's stream would.
    ask: Ask,
    /// Ask the relay a find or context query as BBS's stream would.
    find: AskFind,
    context: AskContext,
    /// Ask the relay a group query as BBS's stream would.
    group: AskGroup,
    /// How many queries wait on the relay.
    waiting: std::sync::Arc<dyn Fn() -> usize + Send + Sync>,
    ready: Ready,
    bbs_ready: BbsReady,
    /// Ping BBS behind what is queued for it, and wait for the pong.
    bbs_sync: BbsReady,
    bbs_gone: BbsReady,
    bbs_cc: watch::Receiver<Option<bool>>,
    /// Changes whenever the adapter's store may have.
    changes: watch::Receiver<()>,
    /// The enrolled list, and the last one queued for BBS.
    enrolled: watch::Receiver<Option<pb::EnrolledNamespaces>>,
    enrolled_sent: watch::Receiver<Option<pb::EnrolledNamespaces>>,
}

impl Running {
    fn start(settings: Settings, store: &std::path::Path) -> Running {
        Running::start_with(settings, store, options())
    }

    fn start_with(settings: Settings, store: &std::path::Path, opts: Options) -> Running {
        let adapter = Adapter::open(settings, store, opts).unwrap();
        let ask: Ask = std::sync::Arc::new(adapter.remote_directory_asker());
        let find: AskFind = std::sync::Arc::new(adapter.remote_find_asker());
        let context: AskContext = std::sync::Arc::new(adapter.remote_find_context_asker());
        let group: AskGroup = std::sync::Arc::new(adapter.remote_group_asker());
        let waiting = std::sync::Arc::new(adapter.remote_waiting());
        let ready: Ready = std::sync::Arc::new(adapter.relay_ready());
        let bbs_ready: BbsReady = std::sync::Arc::new(adapter.bbs_ready());
        let bbs_sync: BbsReady = std::sync::Arc::new(adapter.bbs_sync());
        let bbs_gone: BbsReady = std::sync::Arc::new(adapter.bbs_gone());
        let bbs_cc = adapter.bbs_cc();
        let changes = adapter.store_changes();
        let enrolled = adapter.enrolled();
        let enrolled_sent = adapter.enrolled_sent();
        let (stop, stopped) = oneshot::channel::<()>();
        let task = tokio::spawn(adapter.run(async {
            let _ = stopped.await;
        }));
        Running {
            stop: Some(stop),
            task,
            ask,
            find,
            context,
            group,
            waiting,
            ready,
            bbs_ready,
            bbs_sync,
            bbs_gone,
            bbs_cc,
            changes,
            enrolled,
            enrolled_sent,
        }
    }

    /// Start an adapter whose BBS says hello once, listing cc.v1, and is
    /// then gone: the adapter registers its route only once it has heard
    /// BBS's hello this run (D138).
    async fn heard_once(relay: SocketAddr, store: &std::path::Path, opts: Options) -> Running {
        let (bbs, mut conns) = FakeBbs::start().await;
        let adapter = Running::start_with(settings(bbs, relay, "unused", "bbs"), store, opts);
        let conn = FakeBbs::accept(&mut conns, &["cc.v1"]).await;
        let mut cc = adapter.bbs_cc.clone();
        timeout(WAIT, cc.wait_for(|c| *c == Some(true)))
            .await
            .expect("the adapter reads BBS's hello in time")
            .expect("the adapter is open");
        drop(conns);
        drop(conn);
        assert!(
            timeout(WAIT, (adapter.bbs_gone)())
                .await
                .expect("the adapter sees BBS go in time"),
            "the adapter is open"
        );
        adapter
    }

    /// Wait until the adapter has `peer`'s stream ready for federation, as
    /// it is once it has read the route result.
    async fn ready(&self, peer: &Peer) {
        assert!(
            timeout(WAIT, (self.ready)(peer.hello.connection_id.clone()))
                .await
                .expect("the relay stream becomes ready in time"),
            "the adapter stopped before the relay stream was ready"
        );
    }

    /// Wait until `ok`, checked again whenever the adapter's store changes.
    async fn until(&self, what: &str, mut ok: impl FnMut() -> bool) {
        let mut changes = self.changes.clone();
        let wait = async {
            loop {
                changes.borrow_and_update();
                if ok() {
                    return;
                }
                changes.changed().await.expect("the adapter is open");
            }
        };
        timeout(WAIT, wait)
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
    }

    /// Wait until BBS has read every control frame queued for it so far.
    async fn bbs_sync(&self) {
        assert!(
            timeout(WAIT, (self.bbs_sync)())
                .await
                .expect("BBS answers a ping in time"),
            "the adapter has a stream to BBS"
        );
    }

    /// Wait until the adapter has queued BBS an enrolled list `ok` accepts,
    /// then until BBS has read it.
    async fn bbs_heard(&self, mut ok: impl FnMut(&pb::EnrolledNamespaces) -> bool) {
        let mut sent = self.enrolled_sent.clone();
        timeout(WAIT, sent.wait_for(|l| l.as_ref().is_some_and(&mut ok)))
            .await
            .expect("the enrolled list is queued for BBS in time")
            .expect("the adapter is open");
        self.bbs_sync().await;
    }

    async fn stop(mut self) -> anyhow::Result<()> {
        let _ = self.stop.take().unwrap().send(());
        timeout(WAIT, &mut self.task)
            .await
            .expect("the adapter stops")
            .unwrap()
    }
}

struct World {
    _dir: tempfile::TempDir,
    store: PathBuf,
    bbs: Bbs,
    relay: Relay,
}

impl World {
    async fn new() -> World {
        let dir = tempfile::tempdir().unwrap();
        World {
            store: dir.path().join("adapter.db"),
            _dir: dir,
            bbs: Bbs::start().await,
            relay: Relay::start().await,
        }
    }

    fn adapter(&self) -> Running {
        Running::start(
            settings(
                self.bbs.integration,
                self.relay.addr,
                &self.bbs.token,
                "bbs",
            ),
            &self.store,
        )
    }

    fn store(&self) -> Store {
        Store::open_read_only(&self.store).unwrap()
    }
}

/// A store trusting `bbs`, to verify what the adapter signed.
fn verifier() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("check.db"), 0).unwrap();
    store
        .put_binding(
            &Binding {
                namespace: "bbs".into(),
                authority_key: key(BBS_AUTHORITY).verifying_key().to_bytes().to_vec(),
                revision: 1,
                disabled: false,
            },
            0,
        )
        .unwrap();
    (dir, store)
}

// ---- tests -------------------------------------------------------------------------

/// BBS's remote sends reach the relay signed over BBS's exact frozen bytes,
/// and the relay's receipt, duplicate and rejection come back to BBS.
#[tokio::test(flavor = "multi_thread")]
async fn outbound_sends_are_signed_and_their_results_reach_bbs() {
    let mut w = World::new().await;
    let adapter = w.adapter();
    let mut peer = w.relay.accept(&adapter).await;
    let (_vdir, check) = verifier();

    let mut handoffs = Vec::new();
    for (n, body) in ["first", "second", "third"].iter().enumerate() {
        let message = w.bbs.send("id:will@hub", body).await;
        let F::Transfer(t) = peer.next().await else {
            panic!("a transfer");
        };
        let envelope = t.envelope.unwrap().encode_to_vec();
        let v = verify::envelope(&check, &envelope).expect("the envelope verifies");
        assert_eq!(v.message.body, body.as_bytes());
        assert_eq!(
            v.message.sender.unwrap().entity.unwrap().entity_id,
            "will/scout"
        );
        // Exactly the bytes BBS froze.
        let stored: Vec<u8> = w
            .bbs
            .db()
            .query_row(
                "SELECT encoded_message FROM messages WHERE id = ?1",
                [message],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(v.bytes, stored, "message {n}");
        handoffs.push((message, t.handoff_id));
    }
    let answer = |handoff: &str, disposition: mp::TransferDisposition, code: &str| {
        F::TransferResult(mp::TransferResult {
            refused: Vec::new(),
            handoff_id: handoff.into(),
            disposition: disposition as i32,
            error_code: code.into(),
            detail: "detail from the relay".into(),
        })
    };
    peer.send(answer(
        &handoffs[0].1,
        mp::TransferDisposition::Received,
        "",
    ))
    .await;
    peer.send(answer(
        &handoffs[1].1,
        mp::TransferDisposition::AlreadyKnown,
        "",
    ))
    .await;
    peer.send(answer(
        &handoffs[2].1,
        mp::TransferDisposition::Rejected,
        "recipient_unknown",
    ))
    .await;
    // A result for a handoff never attempted on this stream is ignored.
    peer.send(answer(
        "no-such-handoff",
        mp::TransferDisposition::Rejected,
        "x",
    ))
    .await;
    let store = w.store();
    let settled = || {
        store.counts(Direction::Outbound).unwrap()
            == vec![("received".to_string(), 2), ("rejected".to_string(), 1)]
            && store.owed_reports().unwrap() == 0
    };
    adapter.until("the results reported to BBS", settled).await;
    adapter.bbs_sync().await;
    let bbs = &w.bbs;
    assert_eq!(bbs.outbox(handoffs[0].0).0, "received");
    assert_eq!(
        bbs.outbox(handoffs[1].0),
        ("received".to_string(), Some("already_known".to_string()))
    );
    assert_eq!(bbs.outbox(handoffs[2].0).0, "rejected");
    let rejected = bbs.outbox(handoffs[2].0).1.unwrap();
    assert!(rejected.starts_with("recipient_unknown"), "{rejected}");
    // A late, contradicting result changes nothing.
    peer.send(answer(
        &handoffs[0].1,
        mp::TransferDisposition::Rejected,
        "expired",
    ))
    .await;
    peer.barrier().await;
    assert!(settled(), "nothing more is owed to BBS");
    assert_eq!(bbs.outbox(handoffs[0].0).0, "received");
    adapter.stop().await.unwrap();
    let counts = w.store().counts(Direction::Outbound).unwrap();
    assert_eq!(
        counts,
        vec![("received".to_string(), 2), ("rejected".to_string(), 1)]
    );
}

/// Hub's messages are verified, offered to BBS, and BBS's receipt,
/// duplicate, conflict and refusal go back to the relay; what the adapter
/// can refuse itself never reaches BBS.
#[tokio::test(flavor = "multi_thread")]
async fn inbound_transfers_are_verified_imported_and_answered() {
    let mut w = World::new().await;
    let adapter = w.adapter();
    let mut peer = w.relay.accept(&adapter).await;
    let received = mp::TransferDisposition::Received as i32;
    let rejected = mp::TransferDisposition::Rejected as i32;
    let known = mp::TransferDisposition::AlreadyKnown as i32;

    let bytes = hub_message("msg-1", "will/scout", "hello from hub").encode_to_vec();
    peer.transfer("t1", hub_envelope(&bytes)).await;
    let r = peer.result().await;
    assert_eq!(
        (r.handoff_id.as_str(), r.disposition),
        ("t1", received),
        "{r:?}"
    );
    assert_eq!(w.bbs.imported("msg-1").as_deref(), Some(bytes.as_slice()));

    // The same message again: the adapter knows it; BBS is not offered it.
    peer.transfer("t2", hub_envelope(&bytes)).await;
    let r = peer.result().await;
    assert_eq!((r.handoff_id.as_str(), r.disposition), ("t2", known));
    // The same ID with other content.
    let changed = hub_message("msg-1", "will/scout", "changed").encode_to_vec();
    peer.transfer("t3", hub_envelope(&changed)).await;
    let r = peer.result().await;
    assert_eq!(
        (r.disposition, r.error_code.as_str()),
        (rejected, "message_conflict")
    );

    // BBS's own refusal: no such recipient.
    let nobody = hub_message("msg-2", "nobody", "hello?").encode_to_vec();
    peer.transfer("t4", hub_envelope(&nobody)).await;
    let r = peer.result().await;
    assert_eq!(
        (r.handoff_id.as_str(), r.disposition, r.error_code.as_str()),
        ("t4", rejected, "recipient_unknown")
    );

    // A tampered signature, a sender the credential cannot assert, and a
    // message for another namespace are refused here.
    let mut bad = hub_envelope(&hub_message("msg-3", "will/scout", "x").encode_to_vec());
    bad.message.as_mut().unwrap().signature[0] ^= 1;
    peer.transfer("t5", bad).await;
    assert_eq!(peer.result().await.error_code, "invalid_signature");
    let mut forged = hub_message("msg-4", "will/scout", "x");
    forged.sender = address("bbs", "will");
    forged.id.as_mut().unwrap().namespace = "bbs".into();
    peer.transfer("t6", hub_envelope(&forged.encode_to_vec()))
        .await;
    assert_eq!(peer.result().await.error_code, "route_not_authorized");
    let mut elsewhere = hub_message("msg-5", "will/scout", "x");
    elsewhere.recipient = address("lab", "ann");
    peer.transfer("t7", hub_envelope(&elsewhere.encode_to_vec()))
        .await;
    assert_eq!(peer.result().await.error_code, "route_not_authorized");

    // A group's copy: sent by the group, naming the original and its
    // sender; never refused for coming from a group.
    let mut copy = hub_message("msg-6", "will/scout", "to the group");
    copy.sender = address("hub", "release");
    copy.group_copy = Some(mp::GroupCopy {
        original_cc: Vec::new(),
        original: Some(mp::MessageRef {
            namespace: "hub".into(),
            message_id: "msg-orig".into(),
        }),
        original_sender: address("hub", "ann"),
    });
    let copy = copy.encode_to_vec();
    peer.transfer("t8", hub_envelope(&copy)).await;
    let r = peer.result().await;
    assert_eq!(
        (r.handoff_id.as_str(), r.disposition),
        ("t8", received),
        "{r:?}"
    );
    assert_eq!(w.bbs.imported("msg-6").as_deref(), Some(copy.as_slice()));

    // A reply to BBS's message, to a run BBS does not have: BBS refuses it.
    let mut reply = hub_message("msg-7", "will/scout", "a reply");
    reply.in_reply_to = Some(mp::MessageRef {
        namespace: "bbs".into(),
        message_id: "earlier".into(),
    });
    reply.recipient.as_mut().unwrap().run_id = Some("run-1".into());
    peer.transfer("t9", hub_envelope(&reply.encode_to_vec()))
        .await;
    assert_eq!(peer.result().await.error_code, "recipient_unknown");

    adapter.stop().await.unwrap();
    let counts = w.store().counts(Direction::Inbound).unwrap();
    assert_eq!(
        counts,
        vec![("received".to_string(), 2), ("rejected".to_string(), 2)]
    );
}

/// Work that arrives while the other side is down waits, pending, and goes
/// once it is back.
#[tokio::test(flavor = "multi_thread")]
async fn work_waits_for_the_side_that_is_down() {
    let mut w = World::new().await;
    // No relay connection yet: BBS's send waits in the adapter.
    let adapter = w.adapter();
    let peer_conn = timeout(WAIT, w.relay.conns.recv()).await.unwrap().unwrap();
    drop(peer_conn); // refuse the first stream
    let message = w.bbs.send("id:ann@hub", "while the relay is away").await;
    let store = w.store();
    adapter
        .until("the adapter takes the send", || {
            store.counts(Direction::Outbound).unwrap() == vec![("pending".to_string(), 1)]
        })
        .await;
    assert_eq!(w.bbs.outbox(message).0, "sent");
    let mut peer = w.relay.accept(&adapter).await;
    let F::Transfer(t) = peer.next().await else {
        panic!("the pending send goes once the relay is back");
    };
    peer.send(F::TransferResult(mp::TransferResult {
        handoff_id: t.handoff_id,
        disposition: mp::TransferDisposition::Received as i32,
        ..Default::default()
    }))
    .await;
    adapter
        .until("the receipt reported to BBS", || {
            store.counts(Direction::Outbound).unwrap() == vec![("received".to_string(), 1)]
                && store.owed_reports().unwrap() == 0
        })
        .await;
    adapter.bbs_sync().await;
    assert_eq!(w.bbs.outbox(message).0, "received");
    adapter.stop().await.unwrap();
}

/// D072 across a restart: a transfer left attempted by a stop is unknown,
/// never sent again; one known unsent goes; one sent is never resent.
#[tokio::test(flavor = "multi_thread")]
async fn an_attempted_send_is_not_replayed_after_a_restart() {
    let mut w = World::new().await;
    let relay = w.relay.addr;
    {
        // A previous run: two sends taken from BBS, one claimed for a stream
        // when the process stopped.
        let mut store = Store::open(&w.store, 1).unwrap();
        for n in 1..=2 {
            let message = mp::Message {
                id: Some(mp::MessageRef {
                    namespace: "bbs".into(),
                    message_id: format!("m{n}"),
                }),
                ..hub_message("x", "ann", "x")
            };
            store
                .intake_outbound(
                    &format!("bbs-h{n}"),
                    &format!("h{n}"),
                    message.id.as_ref().unwrap(),
                    "hub",
                    "hub",
                    &message.encode_to_vec(),
                    now_micros() + 3_600_000_000,
                    1,
                )
                .unwrap();
        }
        let c = store
            .claim_outbound("old-conn", 2, |m| m.to_vec())
            .unwrap()
            .unwrap();
        assert_eq!(c.handoff_id, "h1");
    }
    let adapter = Running::heard_once(relay, &w.store, options()).await;
    let mut peer = w.relay.accept(&adapter).await;
    let F::Transfer(t) = peer.next().await else {
        panic!("the send known unsent goes");
    };
    assert_eq!(t.handoff_id, "h2");
    assert!(
        peer.quiet().await.is_none(),
        "the attempted send is not replayed"
    );
    let store = w.store();
    assert_eq!(
        store.state(Direction::Outbound, 1).unwrap().unwrap(),
        ("unknown".to_string(), "restart_after_attempt".to_string())
    );
    adapter
        .until("the transfer is recorded sent", || {
            store.state(Direction::Outbound, 2).unwrap().unwrap().0 == "sent"
        })
        .await;
    adapter.stop().await.unwrap();

    // Restart again: nothing is offered, neither the sent nor the unknown.
    let adapter = Running::heard_once(relay, &w.store, options()).await;
    let mut peer = w.relay.accept(&adapter).await;
    assert!(peer.quiet().await.is_none(), "sent work is never resent");
    // The unknown one may still learn its result, on its own stream only.
    peer.send(F::TransferResult(mp::TransferResult {
        handoff_id: "h1".into(),
        disposition: mp::TransferDisposition::Received as i32,
        ..Default::default()
    }))
    .await;
    peer.barrier().await;
    assert_eq!(
        w.store().state(Direction::Outbound, 1).unwrap().unwrap().0,
        "unknown"
    );
    adapter.stop().await.unwrap();
}

/// Imports whose results were lost with a stream are offered again when BBS
/// connects, and BBS imports each once: one a stop left attempted (unknown
/// after the restart) and one sent to an earlier stream that ended before
/// BBS answered. Pending work goes as usual; once all are settled, a new BBS
/// stream offers nothing. (An import still queued when its stream ends is
/// returned to pending by the link; see link.rs's tests.)
#[tokio::test(flavor = "multi_thread")]
async fn imports_lost_with_a_stream_are_offered_again() {
    let mut w = World::new().await;
    {
        let mut store = Store::open(&w.store, 1).unwrap();
        for n in 1..=3 {
            let bytes = hub_message(&format!("msg-{n}"), "will/scout", "hi").encode_to_vec();
            let origin = mp::MessageRef {
                namespace: "hub".into(),
                message_id: format!("msg-{n}"),
            };
            store
                .intake_inbound(
                    &format!("in-{n}"),
                    &format!("t{n}"),
                    "old-conn",
                    &origin,
                    "",
                    &bytes,
                    b"env",
                    now_micros() + 3_600_000_000,
                    1,
                )
                .unwrap();
        }
        // in-1: attempted when the last run stopped.
        store.claim_inbound(2).unwrap().unwrap();
        // in-2: pending. in-3: sent to a stream that then ended.
        let c = store.claim_inbound(3).unwrap().unwrap();
        assert_eq!(c.handoff_id, "in-2");
        store.requeue(Direction::Inbound, c.id, 3).unwrap();
        store.claim_inbound(4).unwrap().unwrap();
        store.claim_inbound(4).unwrap().unwrap();
        store.mark_sent(Direction::Inbound, 3, 5).unwrap();
    }
    let adapter = w.adapter();
    let _peer = w.relay.accept(&adapter).await;
    let store = w.store();
    adapter
        .until("BBS answers all three", || {
            store.counts(Direction::Inbound).unwrap() == vec![("received".to_string(), 3)]
        })
        .await;
    let copies = |n: u32| -> i64 {
        w.bbs
            .db()
            .query_row(
                "SELECT count(*) FROM deliveries d JOIN messages m ON m.id = d.message_id \
                 WHERE m.origin_namespace = 'hub' AND m.origin_message_id = ?1",
                [format!("msg-{n}")],
                |r| r.get(0),
            )
            .unwrap()
    };
    for n in 1..=3 {
        assert_eq!(copies(n), 1, "msg-{n} is delivered once");
    }
    adapter.stop().await.unwrap();

    // A new run and BBS stream: everything is settled, nothing is offered.
    // BBS is offered the oldest pending import first, so once a new one is
    // answered, none of the three was offered.
    let adapter = w.adapter();
    let mut peer = w.relay.accept(&adapter).await;
    let bytes = hub_message("msg-4", "will/scout", "hi").encode_to_vec();
    peer.transfer("t4", hub_envelope(&bytes)).await;
    let r = peer.result().await;
    assert_eq!(
        (r.handoff_id.as_str(), r.disposition),
        ("t4", mp::TransferDisposition::Received as i32)
    );
    for n in 1..=3 {
        assert_eq!(copies(n), 1, "msg-{n} still once");
    }
    adapter.stop().await.unwrap();
}

/// Hub's directory queries for this namespace are answered with BBS's
/// answer, signed by this installation and bound to the query; with BBS
/// away the signed answer says the home is offline.
#[tokio::test(flavor = "multi_thread")]
async fn directory_queries_are_answered_and_signed() {
    let mut w = World::new().await;
    let adapter = w.adapter();
    let mut peer = w.relay.accept(&adapter).await;
    let query = |id: &str, entity: &str| {
        let q = mp::DirectoryQuery {
            query_id: id.into(),
            requester: Some(mp::Requester {
                entity: Some(mp::EntityRef {
                    namespace: "hub".into(),
                    entity_id: "will".into(),
                }),
                run_id: None,
            }),
            namespace: "bbs".into(),
            entity_id: entity.into(),
            deadline_unix_micros: now_micros() + 5_000_000,
            ..Default::default()
        };
        sign::sign(
            &key(HUB_INSTALLATION),
            mp::RecordKind::DirectoryQuery,
            q.encode_to_vec(),
        )
    };
    let ask = |rec: &mp::SignedRecord| {
        F::DirectoryQuery(mp::FederatedDirectoryQuery {
            query: Some(rec.clone()),
            credential: Some(credential(HUB_AUTHORITY, "hub", "hub-1", HUB_INSTALLATION)),
        })
    };
    let answer = |f: F, rec: &mp::SignedRecord| {
        let F::DirectoryAnswer(a) = f else {
            panic!("a signed answer, got {f:?}");
        };
        let signed = a.answer.unwrap();
        sign::verify(&signed, mp::RecordKind::DirectoryAnswer).unwrap();
        assert_eq!(
            signed.signer_public_key,
            key(BBS_INSTALLATION).verifying_key().to_bytes()
        );
        assert_eq!(
            a.credential.unwrap(),
            credential(BBS_AUTHORITY, "bbs", "bbs-1", BBS_INSTALLATION)
        );
        let answer = mp::DirectoryAnswer::decode(signed.payload.as_slice()).unwrap();
        assert_eq!(answer.namespace, "bbs");
        assert_eq!(answer.query_record_hash, sign::hash(rec).unwrap());
        answer.result.unwrap()
    };

    // The adapter must know BBS is connected: wait for its catalog.
    let store = w.store();
    adapter
        .until("BBS's catalog", || {
            store.catalog_revision().unwrap().is_some()
        })
        .await;
    let rec = query("q1", "will/scout");
    peer.send(ask(&rec)).await;
    let result = answer(peer.next().await, &rec);
    assert_eq!(result.query_id, "q1");
    assert!(result.error_code.is_empty(), "{result:?}");
    let entity = result.entities[0].entity.clone().unwrap();
    assert_eq!(
        (entity.namespace.as_str(), entity.entity_id.as_str()),
        ("bbs", "will/scout")
    );

    // A top-level ID answers as its own alias, so `hub send will@bbs`
    // resolves; an agent's name does not.
    for (id, alias, want) in [("q3", "will", vec!["will"]), ("q4", "scout", vec![])] {
        let mut q = mp::DirectoryQuery::decode(query(id, "").payload.as_slice()).unwrap();
        q.alias = alias.into();
        let rec = sign::sign(
            &key(HUB_INSTALLATION),
            mp::RecordKind::DirectoryQuery,
            q.encode_to_vec(),
        );
        peer.send(ask(&rec)).await;
        let result = answer(peer.next().await, &rec);
        assert!(result.error_code.is_empty(), "{result:?}");
        let ids: Vec<_> = result
            .entities
            .iter()
            .map(|e| e.entity.as_ref().unwrap().entity_id.as_str())
            .collect();
        assert_eq!(ids, want, "alias {alias}");
    }

    // A query whose requester the credential cannot assert is refused.
    let mut forged = mp::DirectoryQuery::decode(query("q2", "will").payload.as_slice()).unwrap();
    forged
        .requester
        .as_mut()
        .unwrap()
        .entity
        .as_mut()
        .unwrap()
        .namespace = "lab".into();
    let rec = sign::sign(
        &key(HUB_INSTALLATION),
        mp::RecordKind::DirectoryQuery,
        forged.encode_to_vec(),
    );
    peer.send(ask(&rec)).await;
    let F::DirectoryUnavailable(u) = peer.next().await else {
        panic!("refused");
    };
    assert_eq!(
        (u.query_id.as_str(), u.error_code.as_str()),
        ("q2", "route_not_authorized")
    );

    adapter.stop().await.unwrap();
}

/// With BBS away, a directory query gets a signed answer that says the home
/// is offline, never an empty directory.
#[tokio::test(flavor = "multi_thread")]
async fn a_directory_query_without_bbs_says_the_home_is_offline() {
    let mut w = World::new().await;
    let adapter = Running::heard_once(w.relay.addr, &w.store, options()).await;
    let mut peer = w.relay.accept(&adapter).await;
    let q = mp::DirectoryQuery {
        query_id: "q1".into(),
        requester: Some(mp::Requester {
            entity: Some(mp::EntityRef {
                namespace: "hub".into(),
                entity_id: "will".into(),
            }),
            run_id: None,
        }),
        namespace: "bbs".into(),
        deadline_unix_micros: now_micros() + 5_000_000,
        ..Default::default()
    };
    let rec = sign::sign(
        &key(HUB_INSTALLATION),
        mp::RecordKind::DirectoryQuery,
        q.encode_to_vec(),
    );
    peer.send(F::DirectoryQuery(mp::FederatedDirectoryQuery {
        query: Some(rec.clone()),
        credential: Some(credential(HUB_AUTHORITY, "hub", "hub-1", HUB_INSTALLATION)),
    }))
    .await;
    let F::DirectoryAnswer(a) = peer.next().await else {
        panic!("a signed answer");
    };
    let signed = a.answer.unwrap();
    sign::verify(&signed, mp::RecordKind::DirectoryAnswer).unwrap();
    let answer = mp::DirectoryAnswer::decode(signed.payload.as_slice()).unwrap();
    assert_eq!(answer.query_record_hash, sign::hash(&rec).unwrap());
    let result = answer.result.unwrap();
    assert_eq!(
        (result.query_id.as_str(), result.error_code.as_str()),
        ("q1", "home_offline")
    );
    assert!(result.entities.is_empty());
    adapter.stop().await.unwrap();
}

// ---- remote directories --------------------------------------------------------

/// BBS's `RemoteDirectory` as human `will`, in the background, once BBS has
/// `adapter`'s stream (until then BBS says the integration is not
/// connected).
fn remote_directory(
    bbs: &Bbs,
    adapter: &Running,
    req: proto::RemoteDirectoryRequest,
) -> JoinHandle<anyhow::Result<proto::RemoteDirectoryResponse>> {
    let addr = bbs.main.to_string();
    let ready = adapter.bbs_ready.clone();
    tokio::spawn(async move {
        assert!(
            timeout(WAIT, ready())
                .await
                .expect("the adapter connects to BBS in time"),
            "the adapter stopped before connecting to BBS"
        );
        let remote = backend::Remote::connect(
            &addr,
            service::Caller {
                human: Some("will".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        backend::Backend::Remote(remote).remote_directory(req).await
    })
}

fn hub_listing() -> proto::RemoteDirectoryRequest {
    proto::RemoteDirectoryRequest {
        namespace: "hub".into(),
        ..Default::default()
    }
}

/// The relay's side of a query: checked as BBS's installation signed it.
async fn asked(peer: &mut Peer) -> (mp::SignedRecord, mp::DirectoryQuery) {
    let F::DirectoryQuery(fq) = peer.next().await else {
        panic!("expected a directory query");
    };
    let rec = fq.query.unwrap();
    sign::verify(&rec, mp::RecordKind::DirectoryQuery).unwrap();
    assert_eq!(
        rec.signer_public_key,
        key(BBS_INSTALLATION).verifying_key().to_bytes()
    );
    assert_eq!(
        fq.credential.unwrap(),
        credential(BBS_AUTHORITY, "bbs", "bbs-1", BBS_INSTALLATION)
    );
    let q = mp::DirectoryQuery::decode(rec.payload.as_slice()).unwrap();
    assert!(verify::valid_id(&q.query_id));
    (rec, q)
}

/// Hub's answer to `rec`, signed by `signer` with `cred`, bound to `hash`.
fn hub_answer(
    hash: Vec<u8>,
    namespace: &str,
    result: mp::DirectoryResult,
    signer: u8,
    cred: mp::SignedRecord,
) -> F {
    let answer = mp::DirectoryAnswer {
        query_record_hash: hash,
        namespace: namespace.into(),
        result: Some(result),
    };
    F::DirectoryAnswer(mp::FederatedDirectoryAnswer {
        answer: Some(sign::sign(
            &key(signer),
            mp::RecordKind::DirectoryAnswer,
            answer.encode_to_vec(),
        )),
        credential: Some(cred),
    })
}

fn hub_credential() -> mp::SignedRecord {
    credential(HUB_AUTHORITY, "hub", "hub-1", HUB_INSTALLATION)
}

fn hub_entity(id: &str, kind: &str) -> mp::EntityDescriptor {
    mp::EntityDescriptor {
        entity: Some(mp::EntityRef {
            namespace: "hub".into(),
            entity_id: id.into(),
        }),
        kind: kind.into(),
        display_name: id.into(),
        aliases: vec![id.into()],
        lifecycle: mp::Lifecycle::Active as i32,
        ..Default::default()
    }
}

fn status_of(err: &anyhow::Error) -> &Status {
    err.downcast_ref::<Status>()
        .unwrap_or_else(|| panic!("not a status: {err:#}"))
}

/// The store is closed once the adapter has stopped, even with a query from
/// BBS still waiting on the relay: another adapter may open it at once.
#[tokio::test(flavor = "multi_thread")]
async fn the_store_is_closed_when_the_adapter_stops() {
    let mut w = World::new().await;
    let adapter = w.adapter();
    let mut peer = w.relay.accept(&adapter).await;
    let _listing = remote_directory(&w.bbs, &adapter, hub_listing());
    asked(&mut peer).await;
    adapter.stop().await.unwrap();
    Store::open(&w.store, now_micros()).unwrap();
}

/// BBS's query reaches the relay signed by this installation as the
/// caller, and Hub's verified answer comes back to BBS.
#[tokio::test(flavor = "multi_thread")]
async fn remote_directory_queries_are_signed_and_answered() {
    let mut w = World::new().await;
    let adapter = w.adapter();
    let mut peer = w.relay.accept(&adapter).await;
    let listing = remote_directory(&w.bbs, &adapter, hub_listing());
    let (rec, q) = asked(&mut peer).await;
    let who = q.requester.unwrap().entity.unwrap();
    assert_eq!(
        (who.namespace.as_str(), who.entity_id.as_str()),
        ("bbs", "will")
    );
    assert_eq!(q.namespace, "hub");
    let left = q.deadline_unix_micros - now_micros();
    assert!((3_000_000..=5_000_000).contains(&left), "{left}");
    peer.send(hub_answer(
        sign::hash(&rec).unwrap().to_vec(),
        "hub",
        mp::DirectoryResult {
            query_id: q.query_id.clone(),
            entities: vec![hub_entity("will", "human"), hub_entity("echo", "agent")],
            ..Default::default()
        },
        HUB_INSTALLATION,
        hub_credential(),
    ))
    .await;
    let page = listing.await.unwrap().unwrap();
    let ids: Vec<_> = page
        .entities
        .iter()
        .map(|e| format!("{}@{} {}", e.entity_id, e.namespace, e.kind))
        .collect();
    assert_eq!(ids, ["will@hub human", "echo@hub agent"]);

    // A lookup by alias carries it.
    let lookup = remote_directory(
        &w.bbs,
        &adapter,
        proto::RemoteDirectoryRequest {
            alias: "will".into(),
            ..hub_listing()
        },
    );
    let (rec, q) = asked(&mut peer).await;
    assert_eq!((q.alias.as_str(), q.entity_id.as_str()), ("will", ""));
    peer.send(hub_answer(
        sign::hash(&rec).unwrap().to_vec(),
        "hub",
        mp::DirectoryResult {
            query_id: q.query_id,
            entities: vec![hub_entity("will", "human")],
            ..Default::default()
        },
        HUB_INSTALLATION,
        hub_credential(),
    ))
    .await;
    assert_eq!(lookup.await.unwrap().unwrap().entities.len(), 1);
    adapter.stop().await.unwrap();
}

/// The relay's refusals, and Hub's own signed errors, reach BBS's caller as
/// errors with their reason.
#[tokio::test(flavor = "multi_thread")]
async fn remote_directory_refusals_reach_bbs_as_errors() {
    let mut w = World::new().await;
    let adapter = w.adapter();
    let mut peer = w.relay.accept(&adapter).await;
    for (code, want, grpc) in [
        (
            "namespace_unknown",
            "namespace_unknown",
            tonic::Code::NotFound,
        ),
        ("", "home_offline", tonic::Code::Unavailable),
    ] {
        let listing = remote_directory(&w.bbs, &adapter, hub_listing());
        let (_, q) = asked(&mut peer).await;
        peer.send(F::DirectoryUnavailable(mp::DirectoryUnavailable {
            query_id: q.query_id,
            error_code: code.into(),
            detail: "no such home".into(),
        }))
        .await;
        let err = listing.await.unwrap().unwrap_err();
        assert_eq!(status_of(&err).code(), grpc, "{err:#}");
        assert!(err.to_string().starts_with(&format!("{want}: ")), "{err:#}");
    }
    let listing = remote_directory(&w.bbs, &adapter, hub_listing());
    let (rec, q) = asked(&mut peer).await;
    peer.send(hub_answer(
        sign::hash(&rec).unwrap().to_vec(),
        "hub",
        mp::DirectoryResult {
            query_id: q.query_id,
            error_code: "invalid_cursor".into(),
            detail: "bad page token".into(),
            ..Default::default()
        },
        HUB_INSTALLATION,
        hub_credential(),
    ))
    .await;
    let err = listing.await.unwrap().unwrap_err();
    assert_eq!(status_of(&err).code(), tonic::Code::InvalidArgument);
    assert_eq!(err.to_string(), "invalid_cursor: bad page token");
    adapter.stop().await.unwrap();
}

fn credential_with(
    authority: u8,
    namespace: &str,
    subject: u8,
    permissions: &[mp::InstallationPermission],
) -> mp::SignedRecord {
    sign::sign(
        &key(authority),
        mp::RecordKind::InstallationCredential,
        mp::InstallationCredential {
            namespace: namespace.into(),
            installation_id: format!("{namespace}-1"),
            public_key: key(subject).verifying_key().to_bytes().to_vec(),
            permissions: permissions.iter().map(|p| *p as i32).collect(),
        }
        .encode_to_vec(),
    )
}

/// An answer that fails this adapter's verification is refused under the
/// adapter's own code (`invalid_signature`, or `route_not_authorized` for a
/// signer that does not host the namespace), never the underlying reason,
/// which could pass for the destination's; it is `PERMISSION_DENIED` at BBS.
/// An answer that is out of contract is `invalid_message`.
#[tokio::test(flavor = "multi_thread")]
async fn forged_or_malformed_directory_answers_are_refused() {
    let mut w = World::new().await;
    let adapter = w.adapter();
    let mut peer = w.relay.accept(&adapter).await;
    let result = |id: &str| mp::DirectoryResult {
        query_id: id.into(),
        entities: vec![hub_entity("will", "human")],
        ..Default::default()
    };
    let bound = |rec: &mp::SignedRecord| sign::hash(rec).unwrap().to_vec();
    use tonic::Code::{PermissionDenied, Unavailable};
    type Forge<'a> = &'a dyn Fn(&mp::SignedRecord, &str) -> F;
    let cases: [(&str, tonic::Code, &str, Forge); 10] = [
        (
            "invalid_signature",
            PermissionDenied,
            "not the credential subject",
            &|rec, id| {
                hub_answer(
                    bound(rec),
                    "hub",
                    result(id),
                    BBS_INSTALLATION,
                    hub_credential(),
                )
            },
        ),
        (
            "invalid_signature",
            PermissionDenied,
            "not bound to this query and namespace",
            &|rec, id| {
                hub_answer(
                    bound(rec),
                    "lab",
                    result(id),
                    HUB_INSTALLATION,
                    hub_credential(),
                )
            },
        ),
        // Bound to the query, but with no result.
        (
            "invalid_signature",
            PermissionDenied,
            "not bound to this query and namespace",
            &|rec, _| {
                let answer = mp::DirectoryAnswer {
                    query_record_hash: bound(rec),
                    namespace: "hub".into(),
                    result: None,
                };
                F::DirectoryAnswer(mp::FederatedDirectoryAnswer {
                    answer: Some(sign::sign(
                        &key(HUB_INSTALLATION),
                        mp::RecordKind::DirectoryAnswer,
                        answer.encode_to_vec(),
                    )),
                    credential: Some(hub_credential()),
                })
            },
        ),
        // No credential at all.
        (
            "invalid_signature",
            PermissionDenied,
            "invalid_message: answer and credential required",
            &|rec, id| {
                let F::DirectoryAnswer(mut fa) = hub_answer(
                    bound(rec),
                    "hub",
                    result(id),
                    HUB_INSTALLATION,
                    hub_credential(),
                ) else {
                    unreachable!()
                };
                fa.credential = None;
                F::DirectoryAnswer(fa)
            },
        ),
        // A namespace this adapter has no trust for: its own gap, not the
        // destination's namespace_unknown.
        (
            "invalid_signature",
            PermissionDenied,
            "namespace_unknown: no trusted binding for namespace lab",
            &|rec, id| {
                hub_answer(
                    bound(rec),
                    "hub",
                    result(id),
                    HUB_INSTALLATION,
                    credential_with(
                        5,
                        "lab",
                        HUB_INSTALLATION,
                        &[mp::InstallationPermission::HostNamespace],
                    ),
                )
            },
        ),
        // Signed by a host of another namespace.
        (
            "route_not_authorized",
            PermissionDenied,
            "does not host hub",
            &|rec, id| {
                hub_answer(
                    bound(rec),
                    "hub",
                    result(id),
                    BBS_INSTALLATION,
                    credential(BBS_AUTHORITY, "bbs", "bbs-1", BBS_INSTALLATION),
                )
            },
        ),
        // Hub's own key, but a credential without HOST_NAMESPACE.
        (
            "route_not_authorized",
            PermissionDenied,
            "does not host hub",
            &|rec, id| {
                hub_answer(
                    bound(rec),
                    "hub",
                    result(id),
                    HUB_INSTALLATION,
                    credential_with(
                        HUB_AUTHORITY,
                        "hub",
                        HUB_INSTALLATION,
                        &[mp::InstallationPermission::AssertSenders],
                    ),
                )
            },
        ),
        // Verified, but over a page of entries.
        (
            "invalid_message",
            Unavailable,
            "over 100 entries",
            &|rec, id| {
                let mut r = result(id);
                r.entities = (0..101)
                    .map(|i| hub_entity(&format!("e{i}"), "human"))
                    .collect();
                hub_answer(bound(rec), "hub", r, HUB_INSTALLATION, hub_credential())
            },
        ),
        // Verified, but with a page token longer than BBS takes back.
        (
            "invalid_message",
            Unavailable,
            "page token is over 4096 bytes",
            &|rec, id| {
                let mut r = result(id);
                r.next_page_token = vec![b'x'; 4097];
                hub_answer(bound(rec), "hub", r, HUB_INSTALLATION, hub_credential())
            },
        ),
        // The destination's own signed refusal passes through as its code.
        (
            "permission_denied",
            tonic::Code::PermissionDenied,
            "not for you",
            &|rec, id| {
                let r = mp::DirectoryResult {
                    query_id: id.into(),
                    error_code: "permission_denied".into(),
                    detail: "not for you".into(),
                    ..Default::default()
                };
                hub_answer(bound(rec), "hub", r, HUB_INSTALLATION, hub_credential())
            },
        ),
    ];
    for (i, (want, grpc, detail, forge)) in cases.iter().enumerate() {
        let listing = remote_directory(&w.bbs, &adapter, hub_listing());
        let (rec, q) = asked(&mut peer).await;
        peer.send(forge(&rec, &q.query_id)).await;
        let err = listing.await.unwrap().unwrap_err();
        assert_eq!(status_of(&err).code(), *grpc, "case {i}: {err:#}");
        let text = err.to_string();
        assert!(
            text.starts_with(&format!("{want}: ")) && text.contains(detail),
            "case {i}: {err:#}"
        );
    }

    // An answer bound to another query's hash matches no waiting query on
    // the stream (answers are found by the hash they bind, as in Hub), so
    // it is ignored: the query is still waiting, and here ends with the
    // relay's refusal.
    let listing = remote_directory(&w.bbs, &adapter, hub_listing());
    let (_, q) = asked(&mut peer).await;
    let other = sign::sign(
        &key(BBS_INSTALLATION),
        mp::RecordKind::DirectoryQuery,
        mp::DirectoryQuery {
            query_id: "another-query".into(),
            ..q.clone()
        }
        .encode_to_vec(),
    );
    peer.send(hub_answer(
        bound(&other),
        "hub",
        result(&q.query_id),
        HUB_INSTALLATION,
        hub_credential(),
    ))
    .await;
    assert!(peer.quiet().await.is_none());
    assert!(!listing.is_finished(), "the stray answer completed nothing");
    peer.send(F::DirectoryUnavailable(mp::DirectoryUnavailable {
        query_id: q.query_id.clone(),
        error_code: "home_offline".into(),
        detail: "after the stray answer".into(),
    }))
    .await;
    let err = listing.await.unwrap().unwrap_err();
    assert_eq!(status_of(&err).code(), Unavailable, "{err:#}");
    assert!(err.to_string().starts_with("home_offline: "), "{err:#}");
    adapter.stop().await.unwrap();
}

/// An answer signed with a key its namespace revoked is refused.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_from_a_revoked_key_is_refused() {
    let mut w = World::new().await;
    let adapter = w.adapter();
    let mut peer = w.relay.open().await;
    let F::TrustQuery(tq) = peer.next().await else {
        panic!("a trust query");
    };
    const REVOKED: u8 = 9;
    let revocation = sign::sign(
        &key(HUB_AUTHORITY),
        mp::RecordKind::InstallationRevocation,
        mp::InstallationRevocation {
            namespace: "hub".into(),
            public_key: key(REVOKED).verifying_key().to_bytes().to_vec(),
            ..Default::default()
        }
        .encode_to_vec(),
    );
    peer.send(F::TrustPage(mp::TrustPage {
        query_id: tq.query_id,
        bindings: vec![binding("hub", HUB_AUTHORITY), binding("bbs", BBS_AUTHORITY)],
        revocations: vec![revocation],
        ..Default::default()
    }))
    .await;
    let claim = peer.route().await;
    peer.route_result(claim, true).await;
    adapter.ready(&peer).await;
    let listing = remote_directory(&w.bbs, &adapter, hub_listing());
    let (rec, q) = asked(&mut peer).await;
    peer.send(hub_answer(
        sign::hash(&rec).unwrap().to_vec(),
        "hub",
        mp::DirectoryResult {
            query_id: q.query_id,
            ..Default::default()
        },
        REVOKED,
        credential(HUB_AUTHORITY, "hub", "hub-2", REVOKED),
    ))
    .await;
    let err = listing.await.unwrap().unwrap_err();
    assert_eq!(status_of(&err).code(), tonic::Code::PermissionDenied);
    assert!(
        err.to_string().starts_with("invalid_signature: ")
            && err.to_string().contains("key_revoked"),
        "{err:#}"
    );
    adapter.stop().await.unwrap();
}

/// Two queries waiting at once each get their own answer, whichever comes
/// first.
#[tokio::test(flavor = "multi_thread")]
async fn answers_to_waiting_queries_find_their_own_query() {
    let mut w = World::new().await;
    let adapter = w.adapter();
    let mut peer = w.relay.accept(&adapter).await;
    let lookup = |alias: &str| proto::RemoteDirectoryRequest {
        alias: alias.into(),
        ..hub_listing()
    };
    let ada = remote_directory(&w.bbs, &adapter, lookup("ada"));
    let (rec_ada, q_ada) = asked(&mut peer).await;
    let bob = remote_directory(&w.bbs, &adapter, lookup("bob"));
    let (rec_bob, q_bob) = asked(&mut peer).await;
    assert_eq!((q_ada.alias.as_str(), q_bob.alias.as_str()), ("ada", "bob"));
    // Bob's answer first, then Ada's; each names the other's query ID in
    // its result, which the hash binding, not the ID, decides.
    for (rec, other, entity) in [(&rec_bob, &q_ada, "bob"), (&rec_ada, &q_bob, "ada")] {
        peer.send(hub_answer(
            sign::hash(rec).unwrap().to_vec(),
            "hub",
            mp::DirectoryResult {
                query_id: other.query_id.clone(),
                entities: vec![hub_entity(entity, "human")],
                ..Default::default()
            },
            HUB_INSTALLATION,
            hub_credential(),
        ))
        .await;
    }
    assert_eq!(ada.await.unwrap().unwrap().entities[0].entity_id, "ada");
    assert_eq!(bob.await.unwrap().unwrap().entities[0].entity_id, "bob");
    adapter.stop().await.unwrap();
}

/// Ask the relay `q` through the adapter, its relay stream ready, and take
/// the query as the relay sees it.
async fn ask_relay(
    ask: &Ask,
    peer: &mut Peer,
    q: mp::DirectoryQuery,
) -> (JoinHandle<mp::DirectoryResult>, mp::DirectoryQuery) {
    let pending = tokio::spawn(ask(q));
    let F::DirectoryQuery(fq) = peer.next().await else {
        panic!("expected a directory query");
    };
    let rec = fq.query.unwrap();
    let sent = mp::DirectoryQuery::decode(rec.payload.as_slice()).unwrap();
    (pending, sent)
}

/// The adapter checks BBS's query itself before signing it: a requester in
/// its own namespace with valid IDs, another namespace, at most one valid
/// selector, a bounded page token. BBS's deadline is kept between one and
/// 30 seconds from now, so clock skew cannot time a query out at once.
#[tokio::test(flavor = "multi_thread")]
async fn the_adapter_checks_bbs_queries_and_bounds_their_deadline() {
    let mut w = World::new().await;
    let adapter = w.adapter();
    let mut peer = w.relay.accept(&adapter).await;
    let ask = adapter.ask.clone();
    let good = || mp::DirectoryQuery {
        query_id: "bbs-query".into(),
        requester: Some(mp::Requester {
            entity: Some(mp::EntityRef {
                namespace: "bbs".into(),
                entity_id: "will/scout".into(),
            }),
            run_id: None,
        }),
        namespace: "hub".into(),
        deadline_unix_micros: now_micros() + 5_000_000,
        ..Default::default()
    };
    let requester = |ns: &str, id: &str, run: Option<&str>| {
        Some(mp::Requester {
            entity: Some(mp::EntityRef {
                namespace: ns.into(),
                entity_id: id.into(),
            }),
            run_id: run.map(Into::into),
        })
    };
    let refused: Vec<(&str, mp::DirectoryQuery)> = vec![
        (
            "route_not_authorized",
            mp::DirectoryQuery {
                requester: None,
                ..good()
            },
        ),
        (
            "route_not_authorized",
            mp::DirectoryQuery {
                requester: requester("hub", "will", None),
                ..good()
            },
        ),
        (
            "route_not_authorized",
            mp::DirectoryQuery {
                requester: requester("bbs", "Not Valid", None),
                ..good()
            },
        ),
        (
            "invalid_argument",
            mp::DirectoryQuery {
                requester: requester("bbs", "will", Some("no spaces")),
                ..good()
            },
        ),
        (
            "invalid_argument",
            mp::DirectoryQuery {
                namespace: "bbs".into(),
                ..good()
            },
        ),
        (
            "invalid_argument",
            mp::DirectoryQuery {
                namespace: "Hub".into(),
                ..good()
            },
        ),
        (
            "invalid_argument",
            mp::DirectoryQuery {
                alias: "ada".into(),
                entity_id: "ada".into(),
                ..good()
            },
        ),
        (
            "invalid_argument",
            mp::DirectoryQuery {
                entity_id: "a//b".into(),
                ..good()
            },
        ),
        (
            "invalid_argument",
            mp::DirectoryQuery {
                alias: "a\nb".into(),
                ..good()
            },
        ),
        (
            "invalid_argument",
            mp::DirectoryQuery {
                page_token: vec![0; 4097],
                ..good()
            },
        ),
    ];
    for (i, (want, q)) in refused.into_iter().enumerate() {
        let r = ask(q).await;
        assert_eq!(r.error_code, want, "case {i}: {}", r.detail);
        assert_eq!(r.query_id, "bbs-query");
    }
    assert!(peer.quiet().await.is_none(), "nothing reached the relay");

    // A valid run ID passes; deadlines are kept in bounds on this clock.
    for (deadline, lo, hi) in [
        (now_micros() - 3_000_000, 500_000, 1_000_000),
        (0, 4_500_000, 5_000_000),
        (now_micros() + 3_600_000_000, 29_500_000, 30_000_000),
    ] {
        let q = mp::DirectoryQuery {
            requester: requester("bbs", "will", Some("run-1")),
            deadline_unix_micros: deadline,
            ..good()
        };
        let (pending, sent) = ask_relay(&ask, &mut peer, q).await;
        assert_eq!(sent.requester.unwrap().run_id.as_deref(), Some("run-1"));
        let left = sent.deadline_unix_micros - now_micros();
        assert!((lo..=hi).contains(&left), "{deadline}: {left}");
        peer.send(F::DirectoryUnavailable(mp::DirectoryUnavailable {
            query_id: sent.query_id,
            error_code: "home_offline".into(),
            detail: String::new(),
        }))
        .await;
        assert_eq!(pending.await.unwrap().error_code, "home_offline");
    }
    adapter.stop().await.unwrap();
}

/// With as many queries waiting on the relay as Hub allows a peer, the
/// next is `queue_full`, which BBS reports as `RESOURCE_EXHAUSTED`.
#[tokio::test(flavor = "multi_thread")]
async fn too_many_queries_waiting_on_the_relay_is_queue_full() {
    let mut w = World::new().await;
    let adapter = w.adapter();
    let mut peer = w.relay.accept(&adapter).await;
    let mut waiting = Vec::new();
    for i in 0..128 {
        waiting.push(
            ask_relay(
                &adapter.ask,
                &mut peer,
                mp::DirectoryQuery {
                    query_id: format!("q{i}"),
                    requester: Some(mp::Requester {
                        entity: Some(mp::EntityRef {
                            namespace: "bbs".into(),
                            entity_id: "will".into(),
                        }),
                        run_id: None,
                    }),
                    namespace: "hub".into(),
                    deadline_unix_micros: now_micros() + 20_000_000,
                    ..Default::default()
                },
            )
            .await
            .0,
        );
    }
    let err = remote_directory(&w.bbs, &adapter, hub_listing())
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(
        status_of(&err).code(),
        tonic::Code::ResourceExhausted,
        "{err:#}"
    );
    assert!(err.to_string().starts_with("queue_full: "), "{err:#}");
    for task in waiting {
        task.abort();
    }
    adapter.stop().await.unwrap();
}

/// No answer by the deadline is a timeout, and the late answer is ignored;
/// with no relay, BBS hears so at once.
#[tokio::test(flavor = "multi_thread")]
async fn unanswered_remote_directories_time_out_and_need_the_relay() {
    let mut w = World::new().await;
    let adapter = w.adapter();
    let mut peer = w.relay.accept(&adapter).await;
    let listing = remote_directory(&w.bbs, &adapter, hub_listing());
    let (rec, q) = asked(&mut peer).await;
    let err = listing.await.unwrap().unwrap_err();
    assert_eq!(
        status_of(&err).code(),
        tonic::Code::DeadlineExceeded,
        "{err:#}"
    );
    assert!(
        err.to_string().starts_with("directory_timeout: "),
        "{err:#}"
    );
    peer.send(hub_answer(
        sign::hash(&rec).unwrap().to_vec(),
        "hub",
        mp::DirectoryResult {
            query_id: q.query_id,
            ..Default::default()
        },
        HUB_INSTALLATION,
        hub_credential(),
    ))
    .await;
    assert!(peer.quiet().await.is_none());
    // The relay's stream ends: a query waiting on it fails at once, and
    // until another stream is up, BBS hears so at once.
    let listing = remote_directory(&w.bbs, &adapter, hub_listing());
    asked(&mut peer).await;
    drop(peer);
    let err = timeout(Duration::from_secs(3), listing)
        .await
        .expect("before the deadline")
        .unwrap()
        .unwrap_err();
    assert!(
        err.to_string().starts_with("relay_unavailable: ")
            && err.to_string().ends_with("the relay stream closed"),
        "{err:#}"
    );
    let start = tokio::time::Instant::now();
    loop {
        let err = remote_directory(&w.bbs, &adapter, hub_listing())
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(status_of(&err).code(), tonic::Code::Unavailable, "{err:#}");
        if err.to_string().starts_with("relay_unavailable: ") {
            break;
        }
        assert!(start.elapsed() < WAIT, "{err:#}");
    }
    adapter.stop().await.unwrap();
}

/// An adapter configured for another namespace than BBS's stops at once:
/// it would sign BBS's messages for the wrong namespace.
#[tokio::test(flavor = "multi_thread")]
async fn a_bbs_in_another_namespace_stops_the_adapter() {
    let w = World::new().await;
    let mut s = settings(w.bbs.integration, w.relay.addr, &w.bbs.token, "bbs");
    s.namespace = "work".into();
    s.credential = credential(BBS_AUTHORITY, "work", "bbs-1", BBS_INSTALLATION);
    let adapter = Adapter::open(s, &w.store, options()).unwrap();
    // A bound far past any slow machine's connect and hello, so a
    // regression fails rather than hangs.
    let err = timeout(Duration::from_secs(60), adapter.run(std::future::pending()))
        .await
        .expect("the adapter stops by itself")
        .unwrap_err();
    assert!(err.to_string().contains("namespace"), "{err}");
}

// ---- relay stream liveness, queues and shutdown ---------------------------------

/// `n` remote sends as BBS would have handed them off, stored before the
/// adapter starts (BBS itself stays offline in these tests).
fn stored_sends(store: &std::path::Path, n: u32) {
    stored_sends_of(store, n, 1);
}

/// As [`stored_sends`], with `body` bytes of body each.
fn stored_sends_of(store: &std::path::Path, n: u32, body: usize) {
    let store = Store::open(store, 1).unwrap();
    for i in 1..=n {
        let message = mp::Message {
            id: Some(mp::MessageRef {
                namespace: "bbs".into(),
                message_id: format!("m{i}"),
            }),
            sender: address("bbs", "will/scout"),
            recipient: address("hub", "ann"),
            body: vec![b'x'; body],
            ..hub_message("x", "ann", "x")
        };
        store
            .intake_outbound(
                &format!("bbs-h{i}"),
                &format!("h{i}"),
                message.id.as_ref().unwrap(),
                "hub",
                "hub",
                &message.encode_to_vec(),
                now_micros() + 3_600_000_000,
                1,
            )
            .unwrap();
    }
}

fn quick(peer_timeout: Duration) -> Options {
    Options {
        heartbeat: Duration::from_millis(100),
        peer_timeout,
        reply_timeout: Duration::from_millis(500),
        ..options()
    }
}

/// Heartbeats go out on schedule, and a relay that sends nothing for the
/// peer timeout is cut; the adapter reconnects.
#[tokio::test(flavor = "multi_thread")]
async fn heartbeats_flow_and_a_silent_relay_is_cut() {
    let mut w = World::new().await;
    let adapter =
        Running::heard_once(w.relay.addr, &w.store, quick(Duration::from_millis(800))).await;
    let mut peer = w.relay.accept(&adapter).await;
    let mut beats = 0;
    let start = tokio::time::Instant::now();
    while let Some(f) = peer.next_any().await {
        if matches!(f, F::Heartbeat(_)) {
            beats += 1;
        }
    }
    // The stream ended: the adapter cut the silent relay.
    assert!(beats >= 3, "{beats} heartbeats");
    assert!(start.elapsed() < Duration::from_secs(5), "cut in time");
    let _again = w.relay.accept(&adapter).await;
    adapter.stop().await.unwrap();
}

/// A relay that keeps sending heartbeats but stops reading is cut once
/// frames have waited the peer timeout (Hub's watch does the same). The
/// transfers its transport never took go on the next stream; none taken on
/// the first is sent again.
#[tokio::test(flavor = "multi_thread")]
async fn a_relay_that_stops_reading_is_cut_and_untaken_transfers_go_next_time() {
    const SENDS: u32 = 100;
    let mut w = World::new().await;
    stored_sends(&w.store, SENDS);
    let adapter =
        Running::heard_once(w.relay.addr, &w.store, quick(Duration::from_millis(1500))).await;
    let mut first = w.relay.open().await;
    let conn1 = first.hello.connection_id.clone();
    first.trust().await;
    let claim = first.route().await;
    // Before the route is accepted (so before any transfer is queued),
    // provoke results bigger than the flow-control window, then stop
    // reading for good while still heartbeating.
    for i in 0..1200 {
        first
            .send(F::Transfer(mp::Transfer {
                destination: String::new(),
                handoff_id: format!("{i}{}", "!".repeat(3000)),
                envelope: None,
            }))
            .await;
    }
    first.route_result(claim, true).await;
    let beating = tokio::spawn({
        let tx = first.tx.clone();
        async move {
            let mut nonce = 0;
            loop {
                nonce += 1;
                if tx
                    .send(Ok(frame(F::Heartbeat(mp::Heartbeat { nonce }))))
                    .await
                    .is_err()
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    });
    let mut second = timeout(Duration::from_secs(15), w.relay.accept(&adapter))
        .await
        .expect("the adapter cut the stream and reconnected");
    beating.abort();
    drop(first);
    let mut again = Vec::new();
    while let Some(f) = second.quiet().await {
        if let F::Transfer(t) = f {
            again.push(t.handoff_id);
        }
    }
    adapter.stop().await.unwrap();
    let store = w.store();
    let mut sent_first = 0;
    let mut sent_second = 0;
    for id in 1..=SENDS as i64 {
        let state = store.state(Direction::Outbound, id).unwrap().unwrap().0;
        assert_eq!(state, "sent", "send {id}");
    }
    let conn_of: Vec<String> = (1..=SENDS)
        .map(|i| {
            rusqlite::Connection::open(&w.store)
                .unwrap()
                .query_row(
                    "SELECT connection_id FROM outbound WHERE handoff_id = ?1",
                    [format!("h{i}")],
                    |r| r.get(0),
                )
                .unwrap()
        })
        .collect();
    for (i, conn) in conn_of.iter().enumerate() {
        let handoff = format!("h{}", i + 1);
        if *conn == conn1 {
            sent_first += 1;
            assert!(!again.contains(&handoff), "{handoff} was sent twice");
        } else {
            sent_second += 1;
            assert!(
                again.contains(&handoff),
                "{handoff} went on the second stream"
            );
        }
    }
    assert_eq!(again.len(), sent_second, "each once");
    assert!(sent_second > 0, "some transfers waited for the next stream");
    assert_eq!(sent_first + sent_second, SENDS as usize);
}

/// Heartbeats go ahead of a full transfer queue: while the relay reads
/// slowly through many large transfers (so flow control paces the
/// transport and the queue stays full), heartbeats keep arriving among
/// them.
#[tokio::test(flavor = "multi_thread")]
async fn heartbeats_go_ahead_of_a_full_transfer_queue() {
    const SENDS: u32 = 150;
    let mut w = World::new().await;
    stored_sends_of(&w.store, SENDS, 50_000);
    let adapter = Running::heard_once(w.relay.addr, &w.store, quick(Duration::from_secs(10))).await;
    let mut peer = w.relay.accept(&adapter).await;
    let mut transfers = 0;
    // Heartbeats seen while the queue is still full of transfers: after the
    // first tenth has gone and before the last tenth.
    let mut beats_amid = 0;
    while transfers < SENDS {
        match peer.next_any().await.expect("the stream stays up") {
            F::Transfer(_) => {
                transfers += 1;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            F::Heartbeat(_) if transfers > SENDS / 10 && transfers < SENDS - SENDS / 10 => {
                beats_amid += 1
            }
            F::Heartbeat(_) => {}
            other => panic!("unexpected {other:?}"),
        }
    }
    // 150 transfers at 10 ms take at least 1.5 s, about 15 heartbeat
    // intervals; a loaded runner may skip ticks, so the test asks only that
    // heartbeats keep coming amid the transfers rather than wait for them:
    // starved, none would arrive until the queue drained.
    assert!(
        beats_amid >= 2,
        "{beats_amid} heartbeats amid the transfers"
    );
    adapter.stop().await.unwrap();
}

/// A trust change is refreshed until it applies: a refresh the relay does
/// not answer is retried.
#[tokio::test(flavor = "multi_thread")]
async fn trust_changes_are_retried_until_applied() {
    let mut w = World::new().await;
    let adapter = Running::heard_once(w.relay.addr, &w.store, quick(Duration::from_secs(10))).await;
    let mut peer = w.relay.accept(&adapter).await;
    peer.send(F::TrustChanged(mp::TrustChanged {
        namespace: "lab".into(),
    }))
    .await;
    let F::TrustQuery(q1) = peer.next().await else {
        panic!("a trust query");
    };
    assert_eq!(q1.namespace, "lab");
    // Unanswered: it times out and is asked again.
    let F::TrustQuery(q2) = peer.next().await else {
        panic!("the trust query again");
    };
    assert_ne!(q1.query_id, q2.query_id);
    peer.send(F::TrustPage(mp::TrustPage {
        query_id: q2.query_id,
        bindings: vec![binding("lab", 9)],
        ..Default::default()
    }))
    .await;
    let store = w.store();
    adapter
        .until("the lab binding", || {
            store.binding("lab").unwrap().is_some()
        })
        .await;
    assert!(peer.quiet().await.is_none(), "no more queries once applied");
    adapter.stop().await.unwrap();
}

/// Trust changes for one namespace share one refresh: changes during it make
/// it run once more, not once each. A page refused for good is not asked
/// again; one refused for want of storage is.
#[tokio::test(flavor = "multi_thread")]
async fn trust_changes_coalesce_and_permanent_refusals_stop() {
    let mut w = World::new().await;
    let adapter = Running::heard_once(w.relay.addr, &w.store, quick(Duration::from_secs(10))).await;
    let mut peer = w.relay.accept(&adapter).await;
    let changed = |namespace: &str| {
        F::TrustChanged(mp::TrustChanged {
            namespace: namespace.into(),
        })
    };
    let page = |q: mp::TrustQuery, error_code: &str| {
        F::TrustPage(mp::TrustPage {
            query_id: q.query_id,
            bindings: if error_code.is_empty() {
                vec![binding(&q.namespace, 9)]
            } else {
                vec![]
            },
            error_code: error_code.into(),
            ..Default::default()
        })
    };
    for _ in 0..3 {
        peer.send(changed("lab")).await;
    }
    let F::TrustQuery(q) = peer.next().await else {
        panic!("a trust query");
    };
    assert_eq!(q.namespace, "lab");
    peer.send(page(q, "")).await;
    // Changed again during the first: one more, for the latest state.
    let F::TrustQuery(q) = peer.next().await else {
        panic!("one more trust query");
    };
    assert_eq!(q.namespace, "lab");
    peer.send(page(q, "")).await;
    assert!(peer.quiet().await.is_none(), "not one per change");

    peer.send(changed("gone")).await;
    let F::TrustQuery(q) = peer.next().await else {
        panic!("a trust query");
    };
    peer.send(page(q, "storage_unavailable")).await;
    let F::TrustQuery(q) = peer.next().await else {
        panic!("asked again after a passing failure");
    };
    peer.send(page(q, "namespace_unknown")).await;
    assert!(peer.quiet().await.is_none(), "not asked again");
    adapter.stop().await.unwrap();
}

/// A refused route claim ends the stream; the adapter reconnects and claims
/// again, and work flows once a claim is accepted.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_route_claim_is_retried_on_a_new_stream() {
    let mut w = World::new().await;
    stored_sends(&w.store, 1);
    let adapter = Running::heard_once(w.relay.addr, &w.store, options()).await;
    let mut first = w.relay.open().await;
    first.trust().await;
    let claim = first.route().await;
    first.route_result(claim, false).await;
    // Nothing is handed to a stream whose route was refused.
    while let Some(f) = first.next_any().await {
        assert!(matches!(f, F::Heartbeat(_)), "{f:?}");
    }
    let mut second = w.relay.accept(&adapter).await;
    let F::Transfer(t) = second.next().await else {
        panic!("the send goes once the route is accepted");
    };
    assert_eq!(t.handoff_id, "h1");
    adapter.stop().await.unwrap();
}

/// Stopping ends the relay session: status no longer shows a registered
/// route, and the stream ends.
#[tokio::test(flavor = "multi_thread")]
async fn stopping_ends_the_relay_session() {
    let mut w = World::new().await;
    let adapter = Running::heard_once(w.relay.addr, &w.store, options()).await;
    let mut peer = w.relay.accept(&adapter).await;
    let store = w.store();
    adapter
        .until("the route is registered", || {
            store
                .session()
                .unwrap()
                .is_some_and(|(_, _, ready, ended)| ready && !ended)
        })
        .await;
    adapter.stop().await.unwrap();
    let (_, _, _, ended) = w.store().session().unwrap().unwrap();
    assert!(ended, "the session is recorded as ended");
    while let Some(f) = peer.next_any().await {
        assert!(matches!(f, F::Heartbeat(_)), "{f:?}");
    }
}

/// A trust page's bad bindings (malformed, or an authority key of small
/// order) are skipped, not the page: its good bindings and revocations
/// still apply.
#[tokio::test(flavor = "multi_thread")]
async fn a_bad_binding_does_not_spoil_its_trust_page() {
    let mut w = World::new().await;
    let adapter = Running::heard_once(w.relay.addr, &w.store, options()).await;
    let mut peer = w.relay.open().await;
    let F::TrustQuery(q) = peer.next().await else {
        panic!("a trust query");
    };
    let mut identity = vec![0; 32];
    identity[0] = 1;
    let revoked = key(9).verifying_key().to_bytes().to_vec();
    let revocation = sign::sign(
        &key(HUB_AUTHORITY),
        mp::RecordKind::InstallationRevocation,
        mp::InstallationRevocation {
            namespace: "hub".into(),
            public_key: revoked.clone(),
            ..Default::default()
        }
        .encode_to_vec(),
    );
    peer.send(F::TrustPage(mp::TrustPage {
        query_id: q.query_id,
        bindings: vec![
            mp::NamespaceBinding {
                namespace: "weak".into(),
                authority_public_key: identity,
                revision: 1,
                disabled: false,
            },
            mp::NamespaceBinding {
                namespace: "short".into(),
                authority_public_key: vec![1; 31],
                revision: 1,
                disabled: false,
            },
            binding("hub", HUB_AUTHORITY),
            binding("bbs", BBS_AUTHORITY),
        ],
        revocations: vec![revocation],
        ..Default::default()
    }))
    .await;
    let claim = peer.route().await;
    peer.route_result(claim, true).await;
    adapter.stop().await.unwrap();
    let store = w.store();
    assert!(store.binding("hub").unwrap().is_some());
    assert!(store.binding("weak").unwrap().is_none());
    assert!(store.binding("short").unwrap().is_none());
    assert!(store.revoked("hub", &revoked).unwrap());
}

// ---- find (D130) -----------------------------------------------------------------

fn hub_requester() -> Option<mp::Requester> {
    Some(mp::Requester {
        entity: Some(mp::EntityRef {
            namespace: "hub".into(),
            entity_id: "will".into(),
        }),
        run_id: None,
    })
}

/// Hub's find query for `terms` in `bbs`, as Hub's installation asks it.
fn hub_find(id: &str, terms: &[&str]) -> mp::FindQuery {
    mp::FindQuery {
        query_id: id.into(),
        requester: hub_requester(),
        namespace: "bbs".into(),
        terms: terms.iter().map(|t| t.to_string()).collect(),
        deadline_unix_micros: now_micros() + 5_000_000,
        ..Default::default()
    }
}

/// `q` signed by `signer` and sent with Hub's credential.
fn find_frame(q: &mp::FindQuery, signer: u8) -> (mp::SignedRecord, F) {
    let rec = sign::sign(&key(signer), mp::RecordKind::FindQuery, q.encode_to_vec());
    let f = F::FindQuery(mp::FederatedFindQuery {
        query: Some(rec.clone()),
        credential: Some(hub_credential()),
    });
    (rec, f)
}

/// The adapter's signed answer to `rec`, checked as Hub checks it.
fn find_answer(f: F, rec: &mp::SignedRecord) -> mp::FindResult {
    let F::FindAnswer(a) = f else {
        panic!("a signed find answer, got {f:?}");
    };
    let signed = a.answer.unwrap();
    sign::verify(&signed, mp::RecordKind::FindAnswer).unwrap();
    assert_eq!(
        signed.signer_public_key,
        key(BBS_INSTALLATION).verifying_key().to_bytes()
    );
    assert_eq!(
        a.credential.unwrap(),
        credential(BBS_AUTHORITY, "bbs", "bbs-1", BBS_INSTALLATION)
    );
    let answer = mp::FindAnswer::decode(signed.payload.as_slice()).unwrap();
    assert_eq!(answer.namespace, "bbs");
    assert_eq!(answer.query_record_hash, sign::hash(rec).unwrap());
    answer.result.unwrap()
}

fn refused(f: F) -> (String, String) {
    let F::FindUnavailable(u) = f else {
        panic!("a find refusal, got {f:?}");
    };
    (u.query_id, u.error_code)
}

/// Hub's find queries reach BBS once verified, and BBS's result goes back
/// signed and bound to the query; queries that fail verification are
/// refused, and late ones dropped.
#[tokio::test(flavor = "multi_thread")]
async fn find_queries_are_verified_answered_and_signed() {
    let mut w = World::new().await;
    service::integration::admin_find(&mut w.bbs.db(), "hub", true).unwrap();
    w.relay.find = true;
    let adapter = w.adapter();
    let mut peer = w.relay.accept(&adapter).await;
    assert!(
        timeout(WAIT, (adapter.bbs_ready)()).await.unwrap(),
        "BBS connects"
    );
    w.bbs.send("will", "the alpha plan is ready").await;

    let q = hub_find("f1", &["ALPHA"]);
    let (rec, f) = find_frame(&q, HUB_INSTALLATION);
    peer.send(f).await;
    let result = find_answer(peer.next().await, &rec);
    assert_eq!(result.query_id, "f1");
    assert!(result.error_code.is_empty(), "{result:?}");
    assert_eq!(result.hits.len(), 1, "{result:?}");
    let hit = &result.hits[0];
    assert_eq!(hit.matched_terms, [0]);
    let record = hit.record.as_ref().unwrap();
    assert_eq!(record.r#type, "bbs.message");
    assert!(
        record.excerpt.as_ref().unwrap().text.contains("alpha plan"),
        "{record:?}"
    );

    // A context read around the hit.
    let cq = mp::FindContextQuery {
        query_id: "c1".into(),
        requester: hub_requester(),
        namespace: "bbs".into(),
        cursor: record.cursor.clone(),
        deadline_unix_micros: now_micros() + 5_000_000,
        ..Default::default()
    };
    let crec = sign::sign(
        &key(HUB_INSTALLATION),
        mp::RecordKind::FindContextQuery,
        cq.encode_to_vec(),
    );
    peer.send(F::FindContextQuery(mp::FederatedFindContextQuery {
        query: Some(crec.clone()),
        credential: Some(hub_credential()),
    }))
    .await;
    let F::FindContextAnswer(a) = peer.next().await else {
        panic!("a signed context answer");
    };
    let signed = a.answer.unwrap();
    sign::verify(&signed, mp::RecordKind::FindContextAnswer).unwrap();
    let answer = mp::FindContextAnswer::decode(signed.payload.as_slice()).unwrap();
    assert_eq!(answer.query_record_hash, sign::hash(&crec).unwrap());
    let context = answer.result.unwrap();
    assert_eq!(context.query_id, "c1");
    assert!(context.error_code.is_empty(), "{context:?}");
    assert!(!context.records.is_empty());

    // A requester the credential cannot assert.
    let mut forged = hub_find("f2", &["alpha"]);
    forged
        .requester
        .as_mut()
        .unwrap()
        .entity
        .as_mut()
        .unwrap()
        .namespace = "lab".into();
    peer.send(find_frame(&forged, HUB_INSTALLATION).1).await;
    assert_eq!(
        refused(peer.next().await),
        ("f2".into(), "route_not_authorized".into())
    );

    // Signed by a key that is not the credential's subject.
    peer.send(find_frame(&hub_find("f3", &["alpha"]), 9).1)
        .await;
    assert_eq!(
        refused(peer.next().await),
        ("f3".into(), "invalid_signature".into())
    );

    // Out of bounds.
    peer.send(find_frame(&hub_find("f4", &[]), HUB_INSTALLATION).1)
        .await;
    assert_eq!(
        refused(peer.next().await),
        ("f4".into(), "invalid_message".into())
    );

    // For another namespace.
    let mut elsewhere = hub_find("f5", &["alpha"]);
    elsewhere.namespace = "lab".into();
    peer.send(find_frame(&elsewhere, HUB_INSTALLATION).1).await;
    assert_eq!(
        refused(peer.next().await),
        ("f5".into(), "namespace_unknown".into())
    );

    // Past its deadline: its asker has given up, so nothing is sent.
    let mut late = hub_find("f6", &["alpha"]);
    late.deadline_unix_micros = now_micros() - 1;
    peer.send(find_frame(&late, HUB_INSTALLATION).1).await;
    assert!(peer.quiet().await.is_none());

    // With find off at BBS, BBS's own refusal comes back signed.
    service::integration::admin_find(&mut w.bbs.db(), "hub", false).unwrap();
    let (rec, f) = find_frame(&hub_find("f7", &["alpha"]), HUB_INSTALLATION);
    peer.send(f).await;
    let result = find_answer(peer.next().await, &rec);
    assert_eq!(result.error_code, "find_not_exposed");
    adapter.stop().await.unwrap();
}

/// Find frames from a relay whose hello lacks find.v1 are ignored, and none
/// go to it: not even a refusal.
#[tokio::test(flavor = "multi_thread")]
async fn find_needs_find_v1_at_the_relay() {
    let mut w = World::new().await;
    let adapter = w.adapter();
    let mut peer = w.relay.accept(&adapter).await;
    peer.send(find_frame(&hub_find("f1", &["alpha"]), HUB_INSTALLATION).1)
        .await;
    let mut forged = hub_find("f2", &["alpha"]);
    forged.namespace = "lab".into();
    peer.send(find_frame(&forged, HUB_INSTALLATION).1).await;
    assert!(peer.quiet().await.is_none());

    let mut q = hub_find("b1", &["alpha"]);
    q.requester = Some(mp::Requester {
        entity: Some(mp::EntityRef {
            namespace: "bbs".into(),
            entity_id: "will".into(),
        }),
        run_id: None,
    });
    q.namespace = "hub".into();
    let result = (adapter.find)(q).await;
    assert_eq!(
        (result.query_id.as_str(), result.error_code.as_str()),
        ("b1", "find_unsupported")
    );
    assert!(peer.quiet().await.is_none(), "nothing went to the relay");
    adapter.stop().await.unwrap();
}

/// With BBS away, a find query is refused as home_offline.
#[tokio::test(flavor = "multi_thread")]
async fn a_find_query_without_bbs_says_the_home_is_offline() {
    let mut w = World::new().await;
    w.relay.find = true;
    let adapter = Running::heard_once(w.relay.addr, &w.store, options()).await;
    let mut peer = w.relay.accept(&adapter).await;
    peer.send(find_frame(&hub_find("f1", &["alpha"]), HUB_INSTALLATION).1)
        .await;
    assert_eq!(
        refused(peer.next().await),
        ("f1".into(), "home_offline".into())
    );
    adapter.stop().await.unwrap();
}

/// BBS's find query as the adapter's stream from BBS would pass it.
fn bbs_find(id: &str) -> mp::FindQuery {
    mp::FindQuery {
        query_id: id.into(),
        requester: Some(mp::Requester {
            entity: Some(mp::EntityRef {
                namespace: "bbs".into(),
                entity_id: "will".into(),
            }),
            run_id: None,
        }),
        namespace: "hub".into(),
        terms: vec!["alpha".into()],
        ..Default::default()
    }
}

/// The relay's side of a find query: checked as BBS's installation signed
/// it.
async fn find_asked(peer: &mut Peer) -> (mp::SignedRecord, mp::FindQuery) {
    let F::FindQuery(fq) = peer.next().await else {
        panic!("expected a find query");
    };
    let rec = fq.query.unwrap();
    sign::verify(&rec, mp::RecordKind::FindQuery).unwrap();
    assert_eq!(
        rec.signer_public_key,
        key(BBS_INSTALLATION).verifying_key().to_bytes()
    );
    assert_eq!(
        fq.credential.unwrap(),
        credential(BBS_AUTHORITY, "bbs", "bbs-1", BBS_INSTALLATION)
    );
    let q = mp::FindQuery::decode(rec.payload.as_slice()).unwrap();
    assert!(verify::valid_id(&q.query_id));
    (rec, q)
}

/// Hub's find answer, signed by `signer` with `cred`.
fn hub_find_answer(
    hash: Vec<u8>,
    namespace: &str,
    result: mp::FindResult,
    signer: u8,
    cred: mp::SignedRecord,
) -> F {
    let answer = mp::FindAnswer {
        query_record_hash: hash,
        namespace: namespace.into(),
        result: Some(result),
    };
    F::FindAnswer(mp::FederatedFindAnswer {
        answer: Some(sign::sign(
            &key(signer),
            mp::RecordKind::FindAnswer,
            answer.encode_to_vec(),
        )),
        credential: Some(cred),
    })
}

fn hub_hit(text: &str) -> mp::FindHit {
    mp::FindHit {
        matched_terms: vec![0],
        record: Some(mp::FindRecord {
            r#type: "hub.message".into(),
            author: Some(mp::FindParticipant {
                entity: Some(mp::EntityRef {
                    namespace: "hub".into(),
                    entity_id: "will".into(),
                }),
                ..Default::default()
            }),
            recorded_at_unix_micros: now_micros(),
            excerpt: Some(mp::FindExcerpt {
                text: text.into(),
                offset_bytes: 0,
                original_bytes: text.len() as u32,
            }),
            ..Default::default()
        }),
    }
}

/// BBS's find query reaches the relay signed by this installation, with a
/// fresh ID and a bounded deadline, and Hub's answer comes back verified:
/// signed by a host of the namespace asked, bound to the query, within its
/// bounds as received. Every failure is a result with an error code.
#[tokio::test(flavor = "multi_thread")]
async fn remote_finds_are_signed_and_their_answers_verified() {
    let mut w = World::new().await;
    w.relay.find = true;
    let adapter = w.adapter();
    let mut peer = w.relay.accept(&adapter).await;

    let pending = tokio::spawn((adapter.find)(bbs_find("b1")));
    let (rec, q) = find_asked(&mut peer).await;
    assert_ne!(q.query_id, "b1");
    assert_eq!(q.namespace, "hub");
    let left = q.deadline_unix_micros - now_micros();
    assert!((8_000_000..=10_000_000).contains(&left), "{left}");
    let hash = sign::hash(&rec).unwrap().to_vec();
    peer.send(hub_find_answer(
        hash.clone(),
        "hub",
        mp::FindResult {
            query_id: q.query_id.clone(),
            hits: vec![hub_hit("alpha at hub")],
            ..Default::default()
        },
        HUB_INSTALLATION,
        hub_credential(),
    ))
    .await;
    let result = pending.await.unwrap();
    assert_eq!(result.query_id, "b1");
    assert!(result.error_code.is_empty(), "{result:?}");
    assert_eq!(result.hits.len(), 1);

    // Each bad answer, and what BBS hears of it.
    type Answer = Box<dyn Fn(Vec<u8>, String) -> F>;
    let cases: Vec<(&str, Answer)> = vec![
        // More hits than the page holds.
        (
            "invalid_message",
            Box::new(|hash, id| {
                hub_find_answer(
                    hash,
                    "hub",
                    mp::FindResult {
                        query_id: id,
                        hits: vec![hub_hit("alpha"); 11],
                        ..Default::default()
                    },
                    HUB_INSTALLATION,
                    hub_credential(),
                )
            }),
        ),
        // Signed by a key that is not its credential's subject.
        (
            "invalid_signature",
            Box::new(|hash, id| {
                hub_find_answer(
                    hash,
                    "hub",
                    mp::FindResult {
                        query_id: id,
                        ..Default::default()
                    },
                    9,
                    hub_credential(),
                )
            }),
        ),
        // A host of bbs answering for hub.
        (
            "route_not_authorized",
            Box::new(|hash, id| {
                hub_find_answer(
                    hash,
                    "hub",
                    mp::FindResult {
                        query_id: id,
                        ..Default::default()
                    },
                    BBS_INSTALLATION,
                    credential(BBS_AUTHORITY, "bbs", "bbs-1", BBS_INSTALLATION),
                )
            }),
        ),
        // Bound to the query, but carrying no result.
        (
            "invalid_signature",
            Box::new(|hash, _| {
                let answer = mp::FindAnswer {
                    query_record_hash: hash,
                    namespace: "hub".into(),
                    result: None,
                };
                F::FindAnswer(mp::FederatedFindAnswer {
                    answer: Some(sign::sign(
                        &key(HUB_INSTALLATION),
                        mp::RecordKind::FindAnswer,
                        answer.encode_to_vec(),
                    )),
                    credential: Some(hub_credential()),
                })
            }),
        ),
        // A signer whose credential lacks HOST_NAMESPACE.
        (
            "route_not_authorized",
            Box::new(|hash, id| {
                hub_find_answer(
                    hash,
                    "hub",
                    mp::FindResult {
                        query_id: id,
                        ..Default::default()
                    },
                    HUB_INSTALLATION,
                    credential_with(
                        HUB_AUTHORITY,
                        "hub",
                        HUB_INSTALLATION,
                        &[mp::InstallationPermission::AssertSenders],
                    ),
                )
            }),
        ),
        // Correctly signed by a host of bbs, for bbs: not the namespace asked.
        (
            "invalid_signature",
            Box::new(|hash, id| {
                hub_find_answer(
                    hash,
                    "bbs",
                    mp::FindResult {
                        query_id: id,
                        ..Default::default()
                    },
                    BBS_INSTALLATION,
                    credential(BBS_AUTHORITY, "bbs", "bbs-1", BBS_INSTALLATION),
                )
            }),
        ),
        // A result that is not minimally encoded as it arrives.
        (
            "invalid_message",
            Box::new(|hash, id| {
                let mut result = mp::FindResult {
                    query_id: id,
                    ..Default::default()
                }
                .encode_to_vec();
                // Field 5 (searched_since) as a 10-byte varint zero.
                result.extend_from_slice(&[
                    0x28, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0,
                ]);
                let mut payload = Vec::new();
                bbs_hub_adapter::wire::put_bytes(&mut payload, 1, &hash);
                bbs_hub_adapter::wire::put_bytes(&mut payload, 2, b"hub");
                bbs_hub_adapter::wire::put_bytes(&mut payload, 3, &result);
                F::FindAnswer(mp::FederatedFindAnswer {
                    answer: Some(sign::sign(
                        &key(HUB_INSTALLATION),
                        mp::RecordKind::FindAnswer,
                        payload,
                    )),
                    credential: Some(hub_credential()),
                })
            }),
        ),
        // The destination's error code, when not a reason code, reaches BBS
        // as `rejected`.
        (
            "rejected",
            Box::new(|hash, id| {
                hub_find_answer(
                    hash,
                    "hub",
                    mp::FindResult {
                        query_id: id,
                        error_code: "Not A Code!".into(),
                        ..Default::default()
                    },
                    HUB_INSTALLATION,
                    hub_credential(),
                )
            }),
        ),
    ];
    for (n, (want, answer)) in cases.into_iter().enumerate() {
        let id = format!("b{}", n + 2);
        let mut q = bbs_find(&id);
        q.deadline_unix_micros = now_micros() + 2_000_000;
        let pending = tokio::spawn((adapter.find)(q));
        let (rec, q) = find_asked(&mut peer).await;
        peer.send(answer(sign::hash(&rec).unwrap().to_vec(), q.query_id))
            .await;
        let result = pending.await.unwrap();
        assert_eq!(
            (result.query_id.as_str(), result.error_code.as_str()),
            (id.as_str(), want),
            "{result:?}"
        );
        assert!(result.hits.is_empty());
        assert_eq!((adapter.waiting)(), 0, "nothing left waiting");
    }

    // The relay's refusal.
    let pending = tokio::spawn((adapter.find)(bbs_find("b9")));
    let (_, q) = find_asked(&mut peer).await;
    peer.send(F::FindUnavailable(mp::FindUnavailable {
        query_id: q.query_id,
        error_code: "home_offline".into(),
        detail: "hub is offline".into(),
    }))
    .await;
    assert_eq!(pending.await.unwrap().error_code, "home_offline");

    // A context read.
    let cq = mp::FindContextQuery {
        query_id: "c1".into(),
        requester: bbs_find("x").requester,
        namespace: "hub".into(),
        cursor: vec![1, 2, 3],
        ..Default::default()
    };
    let pending = tokio::spawn((adapter.context)(cq));
    let F::FindContextQuery(fq) = peer.next().await else {
        panic!("a context query");
    };
    let rec = fq.query.unwrap();
    let sent = mp::FindContextQuery::decode(rec.payload.as_slice()).unwrap();
    assert_eq!(sent.cursor, [1, 2, 3]);
    let answer = mp::FindContextAnswer {
        query_record_hash: sign::hash(&rec).unwrap().to_vec(),
        namespace: "hub".into(),
        result: Some(mp::FindContextResult {
            query_id: sent.query_id,
            records: vec![hub_hit("before").record.unwrap()],
            ..Default::default()
        }),
    };
    peer.send(F::FindContextAnswer(mp::FederatedFindContextAnswer {
        answer: Some(sign::sign(
            &key(HUB_INSTALLATION),
            mp::RecordKind::FindContextAnswer,
            answer.encode_to_vec(),
        )),
        credential: Some(hub_credential()),
    }))
    .await;
    let context = pending.await.unwrap();
    assert_eq!(context.query_id, "c1");
    assert_eq!(context.records.len(), 1, "{context:?}");
    adapter.stop().await.unwrap();
}

/// A find with no answer times out at its deadline; one BBS asks badly is
/// refused before it is signed.
#[tokio::test(flavor = "multi_thread")]
async fn remote_finds_time_out_and_are_checked_first() {
    let mut w = World::new().await;
    w.relay.find = true;
    let adapter = w.adapter();
    let mut peer = w.relay.accept(&adapter).await;
    let mut q = bbs_find("b1");
    q.deadline_unix_micros = now_micros() + 1_500_000;
    let pending = tokio::spawn((adapter.find)(q));
    find_asked(&mut peer).await;
    let result = timeout(Duration::from_secs(5), pending)
        .await
        .expect("by the deadline")
        .unwrap();
    assert_eq!(result.error_code, "find_timeout", "{result:?}");
    assert_eq!((adapter.waiting)(), 0, "nothing left waiting");

    let mut other = bbs_find("b2");
    other
        .requester
        .as_mut()
        .unwrap()
        .entity
        .as_mut()
        .unwrap()
        .namespace = "hub".into();
    assert_eq!(
        (adapter.find)(other).await.error_code,
        "route_not_authorized"
    );
    let mut ours = bbs_find("b3");
    ours.namespace = "bbs".into();
    assert_eq!((adapter.find)(ours).await.error_code, "invalid_argument");
    let mut empty = bbs_find("b4");
    empty.terms.clear();
    assert_eq!((adapter.find)(empty).await.error_code, "invalid_argument");
    assert!(peer.quiet().await.is_none());

    // The relay stream closes while a find waits on it.
    let mut q = bbs_find("b5");
    q.deadline_unix_micros = now_micros() + 20_000_000;
    let pending = tokio::spawn((adapter.find)(q));
    find_asked(&mut peer).await;
    drop(peer);
    let result = timeout(Duration::from_secs(5), pending)
        .await
        .expect("at once, not at the deadline")
        .unwrap();
    assert_eq!(result.error_code, "relay_unavailable", "{result:?}");
    assert_eq!((adapter.waiting)(), 0, "nothing left waiting");
    adapter.stop().await.unwrap();
}

impl Bbs {
    /// The namespaces agent scout's default find asks, in order.
    async fn find_names(&self) -> Vec<String> {
        self.find_default()
            .await
            .namespaces
            .into_iter()
            .map(|n| n.namespace)
            .collect()
    }

    /// Agent scout's default find.
    async fn find_default(&self) -> proto::FindResponse {
        let remote = backend::Remote::connect(
            &self.main.to_string(),
            service::Caller {
                token: Some(self.agent.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        backend::Backend::Remote(remote)
            .find(proto::FindRequest {
                terms: vec!["x".into()],
                ..Default::default()
            })
            .await
            .unwrap()
    }

    /// Wait until BBS has heard the enrolled list that makes its default
    /// find ask `want` (its own namespace first), then check that it does.
    async fn finds_in(&self, adapter: &Running, want: &[&str]) {
        adapter
            .bbs_heard(|e| !e.over_limit && e.namespaces == want[1..])
            .await;
        assert_eq!(self.find_names().await, want);
    }
}

/// D130: BBS hears the namespaces enrolled with the relay (namespaces.v1),
/// trusted and enabled, without its own, after the hello and again whenever
/// trust changes them; its find asks them by default.
#[tokio::test(flavor = "multi_thread")]
async fn bbs_hears_the_enrolled_namespaces_and_their_changes() {
    let mut w = World::new().await;
    let adapter = w.adapter();
    let mut peer = w.relay.accept(&adapter).await;
    // The relay's first trust page: hub and BBS's own bbs.
    w.bbs.finds_in(&adapter, &["bbs", "hub"]).await;
    // A new namespace is enrolled.
    peer.send(F::TrustChanged(mp::TrustChanged {
        namespace: "lab".into(),
    }))
    .await;
    let F::TrustQuery(q) = peer.next().await else {
        panic!("a trust query");
    };
    peer.send(F::TrustPage(mp::TrustPage {
        query_id: q.query_id,
        bindings: vec![binding("lab", 9)],
        ..Default::default()
    }))
    .await;
    w.bbs.finds_in(&adapter, &["bbs", "hub", "lab"]).await;
    // A disabled binding is not enrolled.
    peer.send(F::TrustChanged(mp::TrustChanged {
        namespace: "lab".into(),
    }))
    .await;
    let F::TrustQuery(q) = peer.next().await else {
        panic!("a trust query");
    };
    peer.send(F::TrustPage(mp::TrustPage {
        query_id: q.query_id,
        bindings: vec![mp::NamespaceBinding {
            revision: 2,
            disabled: true,
            ..binding("lab", 9)
        }],
        ..Default::default()
    }))
    .await;
    w.bbs.finds_in(&adapter, &["bbs", "hub"]).await;
    // A restarted adapter sends nothing from its store: only after this
    // run's first complete trust read.
    adapter.stop().await.unwrap();
    drop(peer);
    let adapter = w.adapter();
    assert!(timeout(WAIT, (adapter.bbs_ready)()).await.unwrap());
    // The relay is not answered yet, so trust has not been read.
    adapter.bbs_sync().await;
    assert_eq!(*adapter.enrolled.borrow(), None, "no list yet");
    assert_eq!(*adapter.enrolled_sent.borrow(), None, "none sent");
    assert_eq!(w.bbs.find_default().await.enrolled_unknown, ["hub"]);
    let peer = w.relay.accept(&adapter).await;
    w.bbs.finds_in(&adapter, &["bbs", "hub"]).await;
    drop(peer);
    adapter.stop().await.unwrap();
}

type BbsConn = (
    Streaming<pb::AdapterFrame>,
    mpsc::Sender<Result<pb::BbsFrame, Status>>,
);

/// A scripted BBS integration endpoint: each adapter stream it accepts is
/// handed to the test.
struct FakeBbs(mpsc::Sender<BbsConn>);

#[tonic::async_trait]
impl pb::integration_server::Integration for FakeBbs {
    type ConnectStream = ReceiverStream<Result<pb::BbsFrame, Status>>;

    async fn connect(
        &self,
        req: Request<Streaming<pb::AdapterFrame>>,
    ) -> Result<Response<Self::ConnectStream>, Status> {
        let (tx, rx) = mpsc::channel(64);
        self.0
            .send((req.into_inner(), tx))
            .await
            .map_err(|_| Status::unavailable("the test has finished"))?;
        Ok(Response::new(ReceiverStream::new(rx)))
    }
}

impl FakeBbs {
    /// Listen; returns the address and the adapter streams to come.
    async fn start() -> (SocketAddr, mpsc::Receiver<BbsConn>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, conns) = mpsc::channel(4);
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(pb::integration_server::IntegrationServer::new(FakeBbs(tx)))
                .serve_with_incoming(TcpListenerStream::new(listener)),
        );
        (addr, conns)
    }

    /// Take the next adapter stream: check its hello, and send BBS's
    /// listing `capabilities`.
    async fn accept(conns: &mut mpsc::Receiver<BbsConn>, capabilities: &[&str]) -> BbsConn {
        let (mut rx, tx) = timeout(WAIT, conns.recv())
            .await
            .expect("the adapter connects to BBS")
            .unwrap();
        let first = timeout(WAIT, rx.message()).await.unwrap().unwrap().unwrap();
        let Some(pb::adapter_frame::Payload::Hello(hello)) = first.payload else {
            panic!("the adapter's first frame is its hello: {first:?}");
        };
        assert_eq!(
            hello.capabilities,
            ["find.v1", "namespaces.v1", "group-read.v1", "cc.v1"]
        );
        tx.send(Ok(pb::BbsFrame {
            payload: Some(pb::bbs_frame::Payload::Hello(pb::BbsHello {
                integration_id: "hub".into(),
                protocol_major: 1,
                namespace: "bbs".into(),
                build: "fake bbs".into(),
                capabilities: capabilities.iter().map(|c| c.to_string()).collect(),
            })),
        }))
        .await
        .unwrap();
        (rx, tx)
    }
}

/// D130: the adapter lists namespaces.v1, and sends a BBS that lists it the
/// enrolled list once trust is read in full, even when it is empty.
#[tokio::test(flavor = "multi_thread")]
async fn the_adapter_sends_an_empty_enrolled_list_after_a_complete_read() {
    let (bbs_addr, mut conns) = FakeBbs::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut relay = Relay::start().await;
    let adapter = Running::start(
        settings(bbs_addr, relay.addr, "t", "bbs"),
        &dir.path().join("adapter.db"),
    );
    let (mut rx, _tx) = FakeBbs::accept(&mut conns, &["find.v1", "namespaces.v1", "cc.v1"]).await;
    // Only BBS's own namespace is trusted: none are enrolled.
    let mut peer = relay.open().await;
    let F::TrustQuery(q) = peer.next().await else {
        panic!("a trust query");
    };
    peer.send(F::TrustPage(mp::TrustPage {
        query_id: q.query_id,
        bindings: vec![binding("bbs", BBS_AUTHORITY)],
        ..Default::default()
    }))
    .await;
    loop {
        let f = timeout(WAIT, rx.message()).await.unwrap().unwrap().unwrap();
        match f.payload.expect("a payload") {
            pb::adapter_frame::Payload::Enrolled(e) => {
                assert!(e.namespaces.is_empty(), "{e:?}");
                break;
            }
            pb::adapter_frame::Payload::Ping(_) | pb::adapter_frame::Payload::Observed(_) => {}
            other => panic!("expected the enrolled list, got {other:?}"),
        }
    }
    drop(peer);
    adapter.stop().await.unwrap();
}

/// D130: a BBS whose hello lacks namespaces.v1 is never sent an
/// EnrolledNamespaces frame: not after its hello, nor when trust changes.
#[tokio::test(flavor = "multi_thread")]
async fn a_bbs_without_namespaces_v1_hears_no_enrolled_list() {
    use pb::adapter_frame::Payload as Out;
    use pb::bbs_frame::Payload as In;
    let (bbs_addr, mut conns) = FakeBbs::start().await;
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("adapter.db");
    let mut relay = Relay::start().await;
    let adapter = Running::start(settings(bbs_addr, relay.addr, "t", "bbs"), &store);
    let (mut rx, tx) = FakeBbs::accept(&mut conns, &["find.v1", "cc.v1"]).await;
    let send = |p: In| {
        let tx = tx.clone();
        async move {
            tx.send(Ok(pb::BbsFrame { payload: Some(p) }))
                .await
                .unwrap()
        }
    };
    // Every frame up to the pong for `nonce`; none may be an enrolled list.
    let mut until_pong = async |nonce: u64| {
        send(In::Ping(pb::Ping { nonce })).await;
        loop {
            let f = timeout(WAIT, rx.message())
                .await
                .expect("a frame in time")
                .unwrap()
                .expect("the stream is open");
            match f.payload.expect("a payload") {
                Out::Pong(p) if p.nonce == nonce => return,
                Out::Enrolled(e) => panic!("BBS did not ask for the enrolled list: {e:?}"),
                _ => {}
            }
        }
    };
    until_pong(1).await;

    // Trust arrives (hub and bbs), then a new namespace is enrolled.
    let mut peer = relay.accept(&adapter).await;
    until_pong(2).await;
    peer.send(F::TrustChanged(mp::TrustChanged {
        namespace: "lab".into(),
    }))
    .await;
    let F::TrustQuery(q) = peer.next().await else {
        panic!("a trust query");
    };
    peer.send(F::TrustPage(mp::TrustPage {
        query_id: q.query_id,
        bindings: vec![binding("lab", 9)],
        ..Default::default()
    }))
    .await;
    let read = Store::open_read_only(&store).unwrap();
    adapter
        .until("lab is trusted", || read.enrolled("lab").unwrap())
        .await;
    until_pong(3).await;
    drop(peer);
    adapter.stop().await.unwrap();
}

/// D130: a list is never partial. Nothing is sent until a trust read from
/// the relay has applied every page: page 1 applying and page 2 failing
/// sends nothing (BBS reports the enrolled namespaces unknown), and on a
/// later read the same failure leaves the last complete list standing.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_complete_trust_read_sends_the_enrolled_list() {
    let mut w = World::new().await;
    let adapter = w.adapter();
    assert!(timeout(WAIT, (adapter.bbs_ready)()).await.unwrap());
    // Page 1 of 2 applies, page 2 fails.
    let half = async |peer: &mut Peer, first: &str| {
        let F::TrustQuery(q) = peer.next().await else {
            panic!("a trust query");
        };
        peer.send(F::TrustPage(mp::TrustPage {
            query_id: q.query_id,
            bindings: vec![binding(first, 9)],
            next_page_token: b"2".to_vec(),
            ..Default::default()
        }))
        .await;
        let F::TrustQuery(q) = peer.next().await else {
            panic!("a query for page 2");
        };
        assert_eq!(q.page_token, b"2");
        peer.send(F::TrustPage(mp::TrustPage {
            query_id: q.query_id,
            error_code: "storage_unavailable".into(),
            ..Default::default()
        }))
        .await;
        // The failed read ends the stream: the adapter has decided.
        while peer.next_any().await.is_some() {}
    };
    let enrolled = |want: Option<&[&str]>| {
        let list = adapter.enrolled.borrow().clone();
        let want = want.map(|w| w.iter().map(|n| n.to_string()).collect());
        assert_eq!(list.map(|e| e.namespaces), want);
    };
    let mut peer = w.relay.open().await;
    half(&mut peer, "lab").await;
    // Page 1 applied before page 2 was asked.
    assert!(w.store().enrolled("lab").unwrap());
    enrolled(None);
    adapter.bbs_sync().await;
    let r = w.bbs.find_default().await;
    assert_eq!(r.enrolled_unknown, ["hub"], "{r:?}");
    assert_eq!(r.namespaces.len(), 1, "{r:?}");
    drop(peer);
    // The next stream reads trust in full: the list comes.
    let peer = w.relay.accept(&adapter).await;
    w.bbs.finds_in(&adapter, &["bbs", "hub", "lab"]).await;
    drop(peer);
    // A later read that fails part way keeps the last complete list.
    let mut peer = w.relay.open().await;
    half(&mut peer, "zed").await;
    assert!(w.store().enrolled("zed").unwrap());
    enrolled(Some(&["hub", "lab"]));
    adapter.bbs_sync().await;
    assert_eq!(w.bbs.find_names().await, ["bbs", "hub", "lab"]);
    drop(peer);
    adapter.stop().await.unwrap();
}

/// A store trusting `n0` .. `n{count-1}`, enabled.
fn store_with(path: &std::path::Path, count: usize) {
    let store = Store::open(path, 0).unwrap();
    for i in 0..count {
        store
            .put_binding(
                &Binding {
                    namespace: format!("n{i}"),
                    authority_key: key(9).verifying_key().to_bytes().to_vec(),
                    revision: 1,
                    disabled: false,
                },
                0,
            )
            .unwrap();
    }
}

/// D130: a list holds at most 4,096 names; an adapter with more enrolled
/// sends `over_limit` with no names.
#[tokio::test(flavor = "multi_thread")]
async fn over_4096_enrolled_namespaces_send_over_limit() {
    use pb::adapter_frame::Payload as Out;
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("adapter.db");
    store_with(&store, 4096);
    let (bbs_addr, mut conns) = FakeBbs::start().await;
    let mut relay = Relay::start().await;
    let adapter = Running::start(settings(bbs_addr, relay.addr, "t", "bbs"), &store);
    let (mut rx, _tx) = FakeBbs::accept(&mut conns, &["find.v1", "namespaces.v1", "cc.v1"]).await;
    // With hub, 4,097 are enrolled after the relay's complete read.
    let peer = relay.accept(&adapter).await;
    loop {
        let f = timeout(WAIT, rx.message()).await.unwrap().unwrap().unwrap();
        if let Out::Enrolled(e) = f.payload.expect("a payload") {
            assert!(e.over_limit, "a list of {}", e.namespaces.len());
            assert!(e.namespaces.is_empty(), "{} names", e.namespaces.len());
            break;
        }
    }
    drop(peer);
    adapter.stop().await.unwrap();
}

/// D130: a set that grows past 4,096 after a list was sent is sent as
/// `over_limit`, and BBS reports the enrolled namespaces unknown; shrinking
/// back sends a list again.
#[tokio::test(flavor = "multi_thread")]
async fn growing_past_4096_and_back_sends_over_limit_then_a_list() {
    let mut w = World::new().await;
    // With hub, 4,095 are enrolled.
    store_with(&w.store, 4094);
    let adapter = w.adapter();
    let mut peer = w.relay.accept(&adapter).await;
    // Wait until BBS has heard a list (`want`) or over_limit.
    let known = async |bbs: &Bbs, want: bool| {
        adapter.bbs_heard(|e| e.over_limit != want).await;
        let r = bbs.find_default().await;
        assert_eq!(r.enrolled_unknown.is_empty(), want, "{r:?}");
        r
    };
    let r = known(&w.bbs, true).await;
    assert_eq!(r.namespaces[1].namespace, "hub", "{r:?}");
    // Two more: 4,097.
    for (ns, b) in [("x1", binding("x1", 9)), ("x2", binding("x2", 9))] {
        peer.send(F::TrustChanged(mp::TrustChanged {
            namespace: ns.into(),
        }))
        .await;
        let F::TrustQuery(q) = peer.next().await else {
            panic!("a trust query");
        };
        peer.send(F::TrustPage(mp::TrustPage {
            query_id: q.query_id,
            bindings: vec![b],
            ..Default::default()
        }))
        .await;
    }
    known(&w.bbs, false).await;
    // x2 is disabled: 4,096, a list again.
    peer.send(F::TrustChanged(mp::TrustChanged {
        namespace: "x2".into(),
    }))
    .await;
    let F::TrustQuery(q) = peer.next().await else {
        panic!("a trust query");
    };
    peer.send(F::TrustPage(mp::TrustPage {
        query_id: q.query_id,
        bindings: vec![mp::NamespaceBinding {
            revision: 2,
            disabled: true,
            ..binding("x2", 9)
        }],
        ..Default::default()
    }))
    .await;
    known(&w.bbs, true).await;
    drop(peer);
    adapter.stop().await.unwrap();
}

// ---- group reads (D134) -----------------------------------------------------

fn ops() -> mp::EntityRef {
    mp::EntityRef {
        namespace: "hub".into(),
        entity_id: "ops".into(),
    }
}

/// A group query from home `from` to namespace `to`.
fn home_group_query(id: &str, from: &str, to: &str) -> mp::GroupQuery {
    mp::GroupQuery {
        query_id: id.into(),
        requester: Some(mp::HomeRequester {
            namespace: from.into(),
        }),
        namespace: to.into(),
        deadline_unix_micros: now_micros() + 5_000_000,
        query: Some(mp::group_query::Query::Groups(mp::GroupsQuery::default())),
    }
}

/// `q` signed by `signer` and sent with Hub's credential.
fn group_frame(q: &mp::GroupQuery, signer: u8) -> (mp::SignedRecord, F) {
    let rec = sign::sign(&key(signer), mp::RecordKind::GroupQuery, q.encode_to_vec());
    let f = F::GroupQuery(mp::FederatedGroupQuery {
        query: Some(rec.clone()),
        credential: Some(hub_credential()),
    });
    (rec, f)
}

fn group_refused(f: F) -> (String, String) {
    let F::GroupUnavailable(u) = f else {
        panic!("a group refusal, got {f:?}");
    };
    (u.query_id, u.error_code)
}

/// BBS hosts no Hub groups, so every group query for bbs is answered
/// group_not_exposed, signed and bound to the query, before any other
/// check; one for another namespace is refused unsigned.
#[tokio::test(flavor = "multi_thread")]
async fn group_queries_for_bbs_are_not_exposed() {
    let mut w = World::new().await;
    w.relay.group = true;
    let adapter = w.adapter();
    let mut peer = w.relay.accept(&adapter).await;

    // Well formed, and signed by a key that isn't the credential's subject:
    // the switch comes first, so both are not exposed.
    for (id, signer) in [("g1", HUB_INSTALLATION), ("g2", 9)] {
        let (rec, f) = group_frame(&home_group_query(id, "hub", "bbs"), signer);
        peer.send(f).await;
        let F::GroupAnswer(a) = peer.next().await else {
            panic!("a signed group answer");
        };
        let signed = a.answer.unwrap();
        sign::verify(&signed, mp::RecordKind::GroupAnswer).unwrap();
        assert_eq!(
            signed.signer_public_key,
            key(BBS_INSTALLATION).verifying_key().to_bytes()
        );
        assert_eq!(
            a.credential.unwrap(),
            credential(BBS_AUTHORITY, "bbs", "bbs-1", BBS_INSTALLATION)
        );
        let answer = mp::GroupAnswer::decode(signed.payload.as_slice()).unwrap();
        assert_eq!(answer.namespace, "bbs");
        assert_eq!(answer.query_record_hash, sign::hash(&rec).unwrap());
        let r = answer.result.unwrap();
        assert_eq!(
            (r.query_id.as_str(), r.error_code.as_str()),
            (id, "group_not_exposed")
        );
    }

    // For another namespace: the credential and checks first, then
    // namespace_unknown.
    let elsewhere = home_group_query("g3", "hub", "lab");
    peer.send(group_frame(&elsewhere, HUB_INSTALLATION).1).await;
    assert_eq!(
        group_refused(peer.next().await),
        ("g3".into(), "namespace_unknown".into())
    );
    peer.send(group_frame(&home_group_query("g4", "hub", "lab"), 9).1)
        .await;
    assert_eq!(
        group_refused(peer.next().await),
        ("g4".into(), "invalid_signature".into())
    );
    // A requester the credential doesn't host.
    peer.send(group_frame(&home_group_query("g5", "lab", "lab"), HUB_INSTALLATION).1)
        .await;
    assert_eq!(
        group_refused(peer.next().await),
        ("g5".into(), "route_not_authorized".into())
    );

    // Past its deadline: nothing is sent.
    let mut late = home_group_query("g6", "hub", "bbs");
    late.deadline_unix_micros = now_micros() - 1;
    peer.send(group_frame(&late, HUB_INSTALLATION).1).await;
    assert!(peer.quiet().await.is_none());
    adapter.stop().await.unwrap();
}

/// Group frames from a relay whose hello lacks group-read.v1 are ignored,
/// and none go to it.
#[tokio::test(flavor = "multi_thread")]
async fn group_reads_need_group_read_v1_at_the_relay() {
    let mut w = World::new().await;
    let adapter = w.adapter();
    let mut peer = w.relay.accept(&adapter).await;
    peer.send(group_frame(&home_group_query("g1", "hub", "bbs"), HUB_INSTALLATION).1)
        .await;
    assert!(peer.quiet().await.is_none());
    let result = (adapter.group)(bbs_group_query("b1")).await;
    assert_eq!(
        (result.query_id.as_str(), result.error_code.as_str()),
        ("b1", "group_unsupported")
    );
    assert!(peer.quiet().await.is_none(), "nothing went to the relay");
    adapter.stop().await.unwrap();
}

/// BBS's group query, as the adapter's stream from BBS would pass it: no
/// requester or deadline, which the adapter sets.
fn bbs_group_query(id: &str) -> mp::GroupQuery {
    mp::GroupQuery {
        query_id: id.into(),
        requester: None,
        namespace: "hub".into(),
        deadline_unix_micros: 0,
        query: Some(mp::group_query::Query::Info(mp::GroupInfoQuery {
            group: Some(ops()),
            page_token: vec![],
        })),
    }
}

async fn group_asked(peer: &mut Peer) -> (mp::SignedRecord, mp::GroupQuery) {
    let F::GroupQuery(gq) = peer.next().await else {
        panic!("expected a group query");
    };
    let rec = gq.query.unwrap();
    sign::verify(&rec, mp::RecordKind::GroupQuery).unwrap();
    assert_eq!(
        rec.signer_public_key,
        key(BBS_INSTALLATION).verifying_key().to_bytes()
    );
    assert_eq!(
        gq.credential.unwrap(),
        credential(BBS_AUTHORITY, "bbs", "bbs-1", BBS_INSTALLATION)
    );
    let q = mp::GroupQuery::decode(rec.payload.as_slice()).unwrap();
    assert!(verify::valid_id(&q.query_id));
    (rec, q)
}

/// Hub's group answer, signed by `signer` with `cred`.
fn hub_group_answer(
    hash: Vec<u8>,
    namespace: &str,
    result: mp::GroupResult,
    signer: u8,
    cred: mp::SignedRecord,
) -> F {
    let answer = mp::GroupAnswer {
        query_record_hash: hash,
        namespace: namespace.into(),
        result: Some(result),
    };
    F::GroupAnswer(mp::FederatedGroupAnswer {
        answer: Some(sign::sign(
            &key(signer),
            mp::RecordKind::GroupAnswer,
            answer.encode_to_vec(),
        )),
        credential: Some(cred),
    })
}

fn ops_info(id: String) -> mp::GroupResult {
    mp::GroupResult {
        query_id: id,
        result: Some(mp::group_result::Result::Info(mp::GroupInfo {
            group: Some(mp::EntityDescriptor {
                entity: Some(ops()),
                kind: "group".into(),
                ..Default::default()
            }),
            parties: vec![mp::GroupParty {
                entity: Some(mp::EntityRef {
                    namespace: "bbs".into(),
                    entity_id: "scout".into(),
                }),
                member: true,
                write: true,
            }],
            ..Default::default()
        })),
        ..Default::default()
    }
}

/// BBS's group query goes out as this home's, signed; the answer comes
/// back once verified and within bounds, and every other answer is
/// reported with a relay code, never as a signed refusal.
#[tokio::test(flavor = "multi_thread")]
async fn remote_group_reads_are_signed_and_their_answers_verified() {
    let mut w = World::new().await;
    w.relay.group = true;
    let adapter = w.adapter();
    let mut peer = w.relay.accept(&adapter).await;

    let pending = tokio::spawn((adapter.group)(bbs_group_query("b1")));
    let (rec, q) = group_asked(&mut peer).await;
    assert_ne!(q.query_id, "b1");
    assert_eq!(q.namespace, "hub");
    assert_eq!(q.requester.as_ref().unwrap().namespace, "bbs");
    let left = q.deadline_unix_micros - now_micros();
    assert!((8_000_000..=10_000_000).contains(&left), "{left}");
    let hash = sign::hash(&rec).unwrap().to_vec();
    peer.send(hub_group_answer(
        hash,
        "hub",
        ops_info(q.query_id.clone()),
        HUB_INSTALLATION,
        hub_credential(),
    ))
    .await;
    let result = pending.await.unwrap();
    assert_eq!(result.query_id, "b1");
    assert!(result.error_code.is_empty(), "{result:?}");
    assert!(matches!(
        result.result,
        Some(mp::group_result::Result::Info(_))
    ));

    // Each answer, and what BBS hears of it.
    type Answer = Box<dyn Fn(Vec<u8>, String) -> F>;
    let refusal = |id: String, code: &str| mp::GroupResult {
        query_id: id,
        error_code: code.into(),
        ..Default::default()
    };
    let cases: Vec<(&str, Answer)> = vec![
        // A home's signed refusal passes through.
        (
            "not_found",
            Box::new(move |hash, id| {
                hub_group_answer(
                    hash,
                    "hub",
                    refusal(id, "not_found"),
                    HUB_INSTALLATION,
                    hub_credential(),
                )
            }),
        ),
        // A result of the wrong kind.
        (
            "invalid_message",
            Box::new(|hash, id| {
                let r = mp::GroupResult {
                    query_id: id,
                    result: Some(mp::group_result::Result::Groups(mp::GroupList::default())),
                    ..Default::default()
                };
                hub_group_answer(hash, "hub", r, HUB_INSTALLATION, hub_credential())
            }),
        ),
        // A relay code inside a signed answer is no refusal.
        (
            "invalid_message",
            Box::new(move |hash, id| {
                hub_group_answer(
                    hash,
                    "hub",
                    refusal(id, "home_offline"),
                    HUB_INSTALLATION,
                    hub_credential(),
                )
            }),
        ),
        // Bound to another namespace.
        (
            "invalid_signature",
            Box::new(|hash, id| {
                hub_group_answer(
                    hash,
                    "lab",
                    ops_info(id),
                    HUB_INSTALLATION,
                    hub_credential(),
                )
            }),
        ),
        // A credential from an authority the trust store doesn't hold.
        (
            "invalid_credential",
            Box::new(|hash, id| {
                hub_group_answer(
                    hash,
                    "hub",
                    ops_info(id),
                    HUB_INSTALLATION,
                    credential(9, "hub", "hub-1", HUB_INSTALLATION),
                )
            }),
        ),
        // Signed by a key that isn't its credential's subject.
        (
            "invalid_signature",
            Box::new(|hash, id| hub_group_answer(hash, "hub", ops_info(id), 9, hub_credential())),
        ),
        // A host of bbs answering for hub.
        (
            "route_not_authorized",
            Box::new(|hash, id| {
                hub_group_answer(
                    hash,
                    "hub",
                    ops_info(id),
                    BBS_INSTALLATION,
                    credential(BBS_AUTHORITY, "bbs", "bbs-1", BBS_INSTALLATION),
                )
            }),
        ),
        // The relay's own refusal, and one with a code outside the set.
        (
            "home_offline",
            Box::new(|_, id| {
                F::GroupUnavailable(mp::GroupUnavailable {
                    query_id: id,
                    error_code: "home_offline".into(),
                    detail: "no route".into(),
                })
            }),
        ),
        (
            "invalid_message",
            Box::new(|_, id| {
                F::GroupUnavailable(mp::GroupUnavailable {
                    query_id: id,
                    error_code: "not_found".into(),
                    detail: "a forged refusal".into(),
                })
            }),
        ),
    ];
    for (i, (want, answer)) in cases.into_iter().enumerate() {
        let id = format!("b{}", i + 2);
        let pending = tokio::spawn((adapter.group)(bbs_group_query(&id)));
        let (rec, q) = group_asked(&mut peer).await;
        let hash = sign::hash(&rec).unwrap().to_vec();
        peer.send(answer(hash, q.query_id.clone())).await;
        let result = pending.await.unwrap();
        assert_eq!(
            (result.query_id.as_str(), result.error_code.as_str()),
            (id.as_str(), want),
            "{result:?}"
        );
        if !result.error_code.is_empty() {
            assert!(result.result.is_none() && result.next_page_token.is_empty());
        }
    }
    assert_eq!((adapter.waiting)(), 0, "nothing left waiting");
    adapter.stop().await.unwrap();
}

/// A group query BBS asks is checked before it goes, and times out at its
/// deadline.
#[tokio::test(flavor = "multi_thread")]
async fn remote_group_reads_time_out_and_are_checked_first() {
    let mut w = World::new().await;
    w.relay.group = true;
    let adapter = w.adapter();
    let mut peer = w.relay.accept(&adapter).await;

    let mut ours = bbs_group_query("b1");
    ours.namespace = "bbs".into();
    assert_eq!((adapter.group)(ours).await.error_code, "invalid_message");
    let mut mismatch = bbs_group_query("b2");
    mismatch.namespace = "lab".into();
    assert_eq!(
        (adapter.group)(mismatch).await.error_code,
        "invalid_message"
    );
    assert!(peer.quiet().await.is_none());

    let mut q = bbs_group_query("b3");
    q.deadline_unix_micros = now_micros() + 1_500_000;
    let pending = tokio::spawn((adapter.group)(q));
    group_asked(&mut peer).await;
    let result = timeout(Duration::from_secs(5), pending)
        .await
        .expect("by the deadline")
        .unwrap();
    assert_eq!(result.error_code, "group_timeout", "{result:?}");
    assert_eq!((adapter.waiting)(), 0, "nothing left waiting");

    // The relay stream closes while a query waits on it.
    let mut q = bbs_group_query("b4");
    q.deadline_unix_micros = now_micros() + 20_000_000;
    let pending = tokio::spawn((adapter.group)(q));
    group_asked(&mut peer).await;
    drop(peer);
    let result = timeout(Duration::from_secs(5), pending)
        .await
        .expect("at once, not at the deadline")
        .unwrap();
    assert_eq!(result.error_code, "relay_unavailable", "{result:?}");
    adapter.stop().await.unwrap();
}

// ---- D138: cc -------------------------------------------------------------

/// A message from `will@hub` to `ada@hub`, cc'ing `cc`.
fn hub_cc_message(id: &str, cc: Vec<mp::AddressRef>, body: &str) -> mp::Message {
    mp::Message {
        recipient: address("hub", "ada"),
        cc,
        ..hub_message(id, "x", body)
    }
}

/// The next offer of an import the adapter makes a fake BBS.
async fn next_import(rx: &mut Streaming<pb::AdapterFrame>) -> pb::MessageOffer {
    loop {
        let f = timeout(WAIT, rx.message())
            .await
            .expect("a frame in time")
            .unwrap()
            .expect("the stream is open");
        if let Some(pb::adapter_frame::Payload::Incoming(offer)) = f.payload {
            return offer;
        }
    }
}

/// The next result the adapter gives a fake BBS for its send.
async fn next_send_result(rx: &mut Streaming<pb::AdapterFrame>) -> pb::HandoffResult {
    loop {
        let f = timeout(WAIT, rx.message())
            .await
            .expect("a frame in time")
            .unwrap()
            .expect("the stream is open");
        if let Some(pb::adapter_frame::Payload::OutgoingResult(r)) = f.payload {
            return r;
        }
    }
}

/// Let `peer`'s stream go: it ends for a fresh hello.
async fn ended(mut peer: Peer) {
    while peer.next_any().await.is_some() {}
}

/// One message with cc leaves BBS once per destination namespace, and
/// each handoff's result, with the addresses it refused, reaches BBS.
#[tokio::test(flavor = "multi_thread")]
async fn one_message_reaches_two_namespaces_through_the_relay() {
    let mut w = World::new().await;
    let adapter = w.adapter();
    let mut peer = w.relay.accept(&adapter).await;
    let (_vdir, check) = verifier();
    let message = w
        .bbs
        .send_cc("id:will@hub", &["id:kim@lab", "id:lee@lab"], "to two")
        .await;
    let mut transfers = std::collections::HashMap::new();
    for _ in 0..2 {
        let F::Transfer(t) = peer.next().await else {
            panic!("a transfer");
        };
        let envelope = t.envelope.clone().unwrap().encode_to_vec();
        let v = verify::envelope(&check, &envelope).expect("the envelope verifies");
        assert_eq!(v.message.body, b"to two");
        assert_eq!(v.message.cc.len(), 2);
        transfers.insert(t.destination.clone(), (t.handoff_id, v.bytes));
    }
    // The recipient's namespace is the empty destination; both carry the
    // same signed bytes.
    let (hub, lab) = (&transfers[""], &transfers["lab"]);
    assert_eq!(hub.1, lab.1);
    peer.send(F::TransferResult(mp::TransferResult {
        handoff_id: hub.0.clone(),
        disposition: mp::TransferDisposition::Received as i32,
        ..Default::default()
    }))
    .await;
    peer.send(F::TransferResult(mp::TransferResult {
        handoff_id: lab.0.clone(),
        disposition: mp::TransferDisposition::Received as i32,
        refused: vec![mp::AddressRefusal {
            address: address("lab", "lee"),
            reason: "recipient_unknown".into(),
            detail: "no such recipient".into(),
        }],
        ..Default::default()
    }))
    .await;
    let store = w.store();
    adapter
        .until("both results reported to BBS", || {
            store.counts(Direction::Outbound).unwrap() == vec![("received".to_string(), 2)]
                && store.owed_reports().unwrap() == 0
        })
        .await;
    adapter.bbs_sync().await;
    assert_eq!(w.bbs.outbox(message), ("received".to_string(), None));
    let d = db::integration::outbox_destinations(&w.bbs.db(), message).unwrap();
    assert_eq!(
        d.iter()
            .map(|d| (d.namespace.as_str(), d.state.as_str(), d.refused.len()))
            .collect::<Vec<_>>(),
        [("hub", "received", 0), ("lab", "received", 1)]
    );
    adapter.stop().await.unwrap();
}

/// A transfer for BBS's namespace as a cc's destination is imported, each
/// address admitted or refused on its own; one for another namespace is
/// refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_cc_transfer_reaches_bbs_as_its_destination() {
    let mut w = World::new().await;
    let adapter = w.adapter();
    let mut peer = w.relay.accept(&adapter).await;
    let m = hub_cc_message(
        "cc-1",
        vec![
            address("bbs", "will/scout").unwrap(),
            address("bbs", "nobody").unwrap(),
        ],
        "cc'd",
    );
    let bytes = m.encode_to_vec();
    peer.transfer_to("t1", "bbs", hub_envelope(&bytes)).await;
    let r = peer.result().await;
    assert_eq!(
        r.disposition,
        mp::TransferDisposition::Received as i32,
        "{r:?}"
    );
    assert_eq!(
        r.refused
            .iter()
            .map(|r| (r.address.clone(), r.reason.as_str()))
            .collect::<Vec<_>>(),
        [(address("bbs", "nobody"), "recipient_unknown")]
    );
    assert_eq!(w.bbs.imported("cc-1").as_deref(), Some(bytes.as_slice()));
    // Not this home's destination.
    let other = hub_cc_message("cc-2", vec![address("bbs", "will").unwrap()], "x");
    peer.transfer_to("t2", "lab", hub_envelope(&other.encode_to_vec()))
        .await;
    let r = peer.result().await;
    assert_eq!(
        (r.disposition, r.error_code.as_str()),
        (
            mp::TransferDisposition::Rejected as i32,
            "route_not_authorized"
        )
    );
    adapter.stop().await.unwrap();
}

/// The adapter before BBS: its relay stream comes up first, without cc.v1
/// and without a route, so nothing is sent to its namespace; BBS's hello
/// with cc.v1 brings a fresh stream that claims the route, and a cc
/// transfer then reaches BBS.
#[tokio::test(flavor = "multi_thread")]
async fn the_relay_stream_waits_for_bbs_before_claiming_its_route() {
    let (bbs_addr, mut conns) = FakeBbs::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut relay = Relay::start().await;
    let adapter = Running::start(
        settings(bbs_addr, relay.addr, "t", "bbs"),
        &dir.path().join("adapter.db"),
    );
    relay.cc = false;
    let mut early = relay.open().await;
    early.trust().await;
    assert!(
        early.quiet().await.is_none(),
        "no route is claimed before BBS's hello"
    );
    let (mut rx, tx) = FakeBbs::accept(&mut conns, &["cc.v1"]).await;
    ended(early).await;
    relay.cc = true;
    let peer = relay.accept(&adapter).await;
    let m = hub_cc_message("cc-1", vec![address("bbs", "will/scout").unwrap()], "late");
    peer.transfer_to("t1", "bbs", hub_envelope(&m.encode_to_vec()))
        .await;
    let offer = next_import(&mut rx).await;
    assert_eq!(offer.destination, "bbs");
    tx.send(Ok(pb::BbsFrame {
        payload: Some(pb::bbs_frame::Payload::IncomingResult(pb::HandoffResult {
            handoff_id: offer.handoff_id,
            disposition: pb::HandoffDisposition::Received as i32,
            ..Default::default()
        })),
    }))
    .await
    .unwrap();
    let mut peer = peer;
    let r = peer.result().await;
    assert_eq!(
        (r.handoff_id.as_str(), r.disposition),
        ("t1", mp::TransferDisposition::Received as i32)
    );
    adapter.stop().await.unwrap();
}

/// An adapter with cc.v1 and a BBS without it, then BBS upgraded: until
/// then cc is refused both ways, and the upgrade brings a fresh relay hello
/// listing cc.v1, after which cc passes; a downgrade withdraws it again.
#[tokio::test(flavor = "multi_thread")]
async fn bbs_upgraded_after_its_adapter_brings_cc_with_a_fresh_hello() {
    let (bbs_addr, mut conns) = FakeBbs::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut relay = Relay::start().await;
    let adapter = Running::start(
        settings(bbs_addr, relay.addr, "t", "bbs"),
        &dir.path().join("adapter.db"),
    );
    let (mut rx, tx) = FakeBbs::accept(&mut conns, &[]).await;
    relay.cc = false;
    let mut peer = relay.accept(&adapter).await;
    // Inbound: refused at the adapter, each address named.
    let m = hub_cc_message("cc-1", vec![address("bbs", "will/scout").unwrap()], "early");
    let bytes = m.encode_to_vec();
    peer.transfer_to("t1", "bbs", hub_envelope(&bytes)).await;
    let r = peer.result().await;
    assert_eq!(
        (r.disposition, r.error_code.as_str(), r.refused.len()),
        (
            mp::TransferDisposition::Rejected as i32,
            "cc_unsupported",
            1
        )
    );
    // Outbound: a BBS that did not list cc.v1 may not send cc.
    let out = mp::Message {
        id: Some(mp::MessageRef {
            namespace: "bbs".into(),
            message_id: "out-1".into(),
        }),
        sender: address("bbs", "will/scout"),
        recipient: address("hub", "ada"),
        cc: vec![address("lab", "kim").unwrap()],
        ..hub_message("x", "x", "out")
    };
    tx.send(Ok(pb::BbsFrame {
        payload: Some(pb::bbs_frame::Payload::Outgoing(pb::MessageOffer {
            handoff_id: "o1".into(),
            message: Some(mp::EncodedMessage {
                format_major: 1,
                message_bytes: out.encode_to_vec(),
            }),
            destination: String::new(),
        })),
    }))
    .await
    .unwrap();
    let r = next_send_result(&mut rx).await;
    assert_eq!(
        (r.handoff_id.as_str(), r.reason.as_str()),
        ("o1", "cc_unsupported")
    );

    // BBS upgrades: its new hello lists cc.v1, and the relay stream starts
    // again with a hello that does too.
    drop((rx, tx));
    let (mut rx, tx) = FakeBbs::accept(&mut conns, &["cc.v1"]).await;
    ended(peer).await;
    relay.cc = true;
    let mut peer = relay.accept(&adapter).await;
    let m = hub_cc_message("cc-2", vec![address("bbs", "will/scout").unwrap()], "now");
    peer.transfer_to("t2", "bbs", hub_envelope(&m.encode_to_vec()))
        .await;
    let offer = next_import(&mut rx).await;
    assert_eq!(offer.destination, "bbs");
    tx.send(Ok(pb::BbsFrame {
        payload: Some(pb::bbs_frame::Payload::IncomingResult(pb::HandoffResult {
            handoff_id: offer.handoff_id,
            disposition: pb::HandoffDisposition::Received as i32,
            ..Default::default()
        })),
    }))
    .await
    .unwrap();
    let r = peer.result().await;
    assert_eq!(
        (r.handoff_id.as_str(), r.disposition),
        ("t2", mp::TransferDisposition::Received as i32)
    );

    // And back: a BBS without cc.v1 withdraws it from the relay hello.
    drop((rx, tx));
    let _bbs = FakeBbs::accept(&mut conns, &[]).await;
    ended(peer).await;
    relay.cc = false;
    let peer = relay.accept(&adapter).await;
    assert!(!peer.cc());
    adapter.stop().await.unwrap();
}
