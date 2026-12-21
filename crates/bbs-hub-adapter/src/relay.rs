//! The federation stream to the Hub relay (`msgproto.v1.Federation/Connect`),
//! as a namespace home that reaches the relay upstream: hello, trust pages
//! from the relay (the configured trust source), a signed route claim, then
//! transfers both ways, heartbeats, directory and find queries for this
//! namespace, and BBS's directory and find queries about others
//! ([`remote_directory`], [`remote_find`]). Find frames (D130) go only to,
//! and are handled only from, a relay whose hello lists find.v1; this
//! adapter's hello always lists it.
//!
//! Outgoing frames use the link's three queues as Hub's peer does: a
//! heartbeat ahead of everything, then control frames (results, replies,
//! trust and route requests; 256 slots), then up to [`QUEUE`] transfers. A
//! relay that stops reading (frames waiting longer than the peer timeout
//! with none taken), or that is silent that long, is cut, as Hub's `watch`
//! does.
//!
//! Frames travel as raw bytes through [`RawCodec`], so every received frame
//! is validated strictly before it is decoded, and a transfer's envelope
//! stays the exact bytes it arrived in (Hub's codec does the same). A frame
//! that is not a strict encoding ends the stream.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use bbs_core::hub_proto::msgproto_v1 as mp;
use mp::federation_frame::Payload as F;
use prost::Message as _;
use prost::bytes::{Buf as _, BufMut as _};
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tonic::codec::{Codec, DecodeBuf, Decoder, EncodeBuf, Encoder};
use tonic::transport::Endpoint;
use tonic::{Request, Status, Streaming};

use crate::adapter::{
    MAX_DIRECTORY_QUERIES, RelayLink, RemoteQuery, Shared, bounded, code, transfer_result,
};
use crate::find::{self, Query};
use crate::link::{self, Claim, Item};
use crate::store::{Binding, Direction, Intake};
use crate::verify::{self, reason};
use crate::{new_id, now_micros, sign, wire};
use bbs_core::groupread;

/// Transfers queued for the relay before dispatch waits (Hub's
/// `transferSlots`).
const QUEUE: usize = 64;
/// The most trust pages one refresh reads.
const MAX_TRUST_PAGES: usize = 1000;

/// A trust page the relay answered with an error code.
#[derive(Debug)]
struct TrustRefused(String);

impl std::fmt::Display for TrustRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "trust page: {}", self.0)
    }
}

impl std::error::Error for TrustRefused {}

/// Whether a refresh that failed may succeed if asked again: anything but a
/// trust page refused with a code that says it never will (only the
/// relay's storage or load clears up).
fn retryable(err: &anyhow::Error) -> bool {
    err.downcast_ref::<TrustRefused>().is_none_or(|r| {
        [
            verify::STORAGE_UNAVAILABLE,
            verify::STORAGE_FULL,
            verify::QUEUE_FULL,
            verify::HOME_OFFLINE,
        ]
        .contains(&r.0.as_str())
    })
}

/// Raw frames: encoded by the caller, validated and decoded by
/// [`wire::parse_frame`].
#[derive(Clone, Copy, Default)]
pub struct RawCodec;

pub struct RawEncoder;
pub struct RawDecoder;

impl Encoder for RawEncoder {
    type Item = Vec<u8>;
    type Error = Status;

    fn encode(&mut self, item: Vec<u8>, dst: &mut EncodeBuf<'_>) -> Result<(), Status> {
        dst.put_slice(&item);
        Ok(())
    }
}

impl Decoder for RawDecoder {
    type Item = Vec<u8>;
    type Error = Status;

    fn decode(&mut self, src: &mut DecodeBuf<'_>) -> Result<Option<Vec<u8>>, Status> {
        let mut out = vec![0; src.remaining()];
        src.copy_to_slice(&mut out);
        Ok(Some(out))
    }
}

impl Codec for RawCodec {
    type Encode = Vec<u8>;
    type Decode = Vec<u8>;
    type Encoder = RawEncoder;
    type Decoder = RawDecoder;

    fn encoder(&mut self) -> RawEncoder {
        RawEncoder
    }

    fn decoder(&mut self) -> RawDecoder {
        RawDecoder
    }
}

fn frame(payload: F) -> Vec<u8> {
    mp::FederationFrame {
        payload: Some(payload),
    }
    .encode_to_vec()
}

/// Keep a stream to the relay, reconnecting with jittered exponential
/// backoff (reset after a healthy minute). Returns once the adapter stops,
/// after the session has ended.
pub(crate) async fn run(shared: Arc<Shared>) {
    let mut backoff = shared.opts.backoff_min;
    let mut stopping = shared.stopping.clone();
    while !shared.is_stopping() {
        let start = Instant::now();
        match session(&shared).await {
            Ok(()) => tracing::info!("relay stream ended"),
            // D138: BBS's cc.v1 changed; a fresh hello at once.
            Err(err) if err.downcast_ref::<Rehello>().is_some() => {
                tracing::info!("{err}");
                continue;
            }
            Err(err) => tracing::warn!(relay = shared.s.relay_endpoint, "relay stream: {err:#}"),
        }
        if start.elapsed() > Duration::from_secs(60) {
            backoff = shared.opts.backoff_min;
        }
        let half = backoff / 2;
        let jitter = Duration::from_micros(rand::random_range(0..=half.as_micros() as u64));
        tokio::select! {
            _ = tokio::time::sleep(half + jitter) => {}
            _ = stopping.wait_for(|s| *s) => {}
        }
        backoff = (backoff * 2).min(shared.opts.backoff_max);
    }
}

/// The relay stream ends for a fresh hello: BBS's cc.v1 differs from what
/// this stream's hello advertised (D138).
#[derive(Debug)]
struct Rehello(bool);

impl std::fmt::Display for Rehello {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "BBS's hello {} cc.v1 now: reconnecting to the relay with a fresh hello",
            if self.0 { "lists" } else { "no longer lists" }
        )
    }
}

impl std::error::Error for Rehello {}

/// One relay stream.
struct Session {
    shared: Arc<Shared>,
    tx: link::Sender<Vec<u8>>,
    /// Our hello's connection ID.
    connection: String,
    /// Replies awaited by ID: trust pages by query, route results by claim.
    waiters: Mutex<HashMap<String, oneshot::Sender<mp::FederationFrame>>>,
    last_recv: Mutex<Instant>,
    /// Per-frame work (directory answers, trust refreshes), which runs
    /// beside the reader and stops with the stream.
    tasks: Mutex<JoinSet<()>>,
    /// Namespaces whose trust is being refreshed after a change, each with
    /// whether it changed again since that refresh began.
    refreshing: Mutex<HashMap<String, bool>>,
    /// Whether the relay's hello listed find.v1.
    find: AtomicBool,
    /// Whether the relay's hello listed group-read.v1.
    group: AtomicBool,
    /// Whether this stream's hello listed cc.v1: BBS's latest hello did
    /// when it was sent (D138).
    cc: bool,
}

async fn session(shared: &Arc<Shared>) -> Result<()> {
    let mut stopping = shared.stopping.clone();
    let channel = Endpoint::from_shared(shared.s.relay_endpoint.clone())?
        .connect_timeout(Duration::from_secs(10))
        .http2_keep_alive_interval(Duration::from_secs(20))
        .keep_alive_timeout(Duration::from_secs(10))
        .keep_alive_while_idle(true);
    let channel = tokio::select! {
        c = channel.connect() => c.context("connecting")?,
        _ = stopping.wait_for(|s| *s) => return Ok(()),
    };
    let connection = new_id();
    let (tx, frames) = link::channel::<Vec<u8>>(QUEUE, shared.settle());
    // D138: the relay decides from this hello whether to send cc, so it
    // lists cc.v1 only while BBS's latest hello did.
    let cc = *shared.bbs_cc.borrow() == Some(true);
    let mut capabilities = vec![
        find::CAPABILITY.to_string(),
        groupread::CAPABILITY.to_string(),
    ];
    if cc {
        capabilities.push(bbs_core::cc::CAPABILITY.to_string());
    }
    let _ = tx.try_send_control(frame(F::Hello(mp::PeerHello {
        protocol_major: 1,
        installation_id: shared.s.installation_id.clone(),
        connection_id: connection.clone(),
        build: crate::build(),
        serves_relay: false,
        capabilities,
    })));
    let mut grpc = tonic::client::Grpc::new(channel)
        .max_decoding_message_size(wire::MAX_FRAME)
        .max_encoding_message_size(wire::MAX_FRAME);
    grpc.ready().await.context("connecting")?;
    let opened = grpc.streaming(
        Request::new(frames),
        tonic::codegen::http::uri::PathAndQuery::from_static("/msgproto.v1.Federation/Connect"),
        RawCodec,
    );
    let mut inbound = tokio::select! {
        r = opened => r.context("opening the federation stream")?.into_inner(),
        _ = stopping.wait_for(|s| *s) => return Ok(()),
    };
    let s = Arc::new(Session {
        shared: shared.clone(),
        tx: tx.clone(),
        connection: connection.clone(),
        waiters: Mutex::new(HashMap::new()),
        last_recv: Mutex::new(Instant::now()),
        tasks: Mutex::new(JoinSet::new()),
        refreshing: Mutex::new(HashMap::new()),
        find: AtomicBool::new(false),
        group: AtomicBool::new(false),
        cc,
    });
    let result = s.clone().serve(&mut inbound).await;
    shared.relay.send_if_modified(|relay| {
        let ours = relay.as_ref().is_some_and(|r| r.connection == connection);
        if ours {
            *relay = None;
        }
        ours
    });
    // Queries asked on this stream can have no answer now (Hub's
    // failQueries).
    fail_queries(shared, &connection);
    // Stopping: no new work, but what is queued gets a bounded while to go
    // (CONTRACT.md: shutdown drains in-flight work up to 10 seconds).
    if shared.is_stopping() {
        let start = Instant::now();
        while !tx.is_idle() && !tx.is_closed() && start.elapsed() < shared.opts.drain {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    // Nothing more goes out on this stream: queued claims return to pending.
    tx.close();
    // A query that took this stream before it was cleared, and registered
    // after the sweep above, sent its frame before the close: fail it too.
    // One that registers from here on finds the stream closed.
    fail_queries(shared, &connection);
    drop(inbound);
    let mut tasks = std::mem::take(&mut *s.tasks.lock().unwrap_or_else(PoisonError::into_inner));
    tasks.shutdown().await;
    while let Some(r) = tasks.try_join_next() {
        if let Err(e) = r
            && e.is_panic()
        {
            tracing::error!("a relay stream task panicked: {e}");
        }
    }
    if let Err(err) = shared.store().session_ended(&connection, now_micros()) {
        tracing::error!("recording the relay session's end: {err:#}");
    }
    result
}

/// The query an answer on relay stream `connection` binds by `hash`, taken
/// from those waiting; none for one asked on another stream (Hub's
/// `onDirectoryAnswer`).
fn answered(
    remote: &mut HashMap<String, RemoteQuery>,
    connection: &str,
    hash: &[u8],
) -> Option<RemoteQuery> {
    let id = remote
        .iter()
        .find(|(_, q)| q.connection == connection && q.hash[..] == *hash)
        .map(|(id, _)| id.clone())?;
    remote.remove(&id)
}

/// Fail the remote directory and find queries waiting on relay stream
/// `connection`. Either kind takes this refusal as unavailable.
fn fail_queries(shared: &Shared, connection: &str) {
    let mut remote = shared.remote.lock().unwrap_or_else(PoisonError::into_inner);
    let ended: Vec<String> = remote
        .iter()
        .filter(|(_, q)| q.connection == connection)
        .map(|(id, _)| id.clone())
        .collect();
    for id in ended {
        if let Some(q) = remote.remove(&id) {
            let _ = q
                .done
                .send(F::DirectoryUnavailable(mp::DirectoryUnavailable {
                    query_id: id,
                    error_code: verify::RELAY_UNAVAILABLE.to_string(),
                    detail: "the relay stream closed".to_string(),
                }));
        }
    }
}

impl Session {
    async fn serve(self: Arc<Self>, inbound: &mut Streaming<Vec<u8>>) -> Result<()> {
        let timeout = self.shared.opts.reply_timeout;
        let mut stopping = self.shared.stopping.clone();
        let first = tokio::select! {
            r = tokio::time::timeout(timeout, inbound.message()) => r,
            _ = stopping.wait_for(|s| *s) => return Ok(()),
        };
        let first = first
            .context("no hello from the relay")??
            .context("the relay ended the stream before its hello")?;
        let hello = match wire::parse_frame(&first)?.frame.payload {
            Some(F::Hello(h)) => h,
            _ => bail!("the relay's first frame was not a hello"),
        };
        if hello.protocol_major != 1
            || !verify::valid_id(&hello.installation_id)
            || !verify::valid_id(&hello.connection_id)
        {
            bail!(
                "the relay's hello is invalid or for protocol {}",
                hello.protocol_major
            );
        }
        self.shared.store().session_started(
            &self.connection,
            &hello.installation_id,
            now_micros(),
        )?;
        let finds = hello.capabilities.iter().any(|c| c == find::CAPABILITY);
        self.find.store(finds, Ordering::Release);
        let groups = hello
            .capabilities
            .iter()
            .any(|c| c == groupread::CAPABILITY);
        self.group.store(groups, Ordering::Release);
        tracing::info!(
            relay = hello.installation_id,
            build = hello.build,
            find = finds,
            group_read = groups,
            "relay connected"
        );
        // Heartbeats run as their own task: dispatch does synchronous store
        // and signing work between awaits, and on a busy machine sharing
        // this task with it would leave the ticker unpolled for long spans.
        let mut beats = AbortOnDrop(tokio::spawn(self.clone().heartbeat()));
        let result = tokio::select! {
            _ = stopping.wait_for(|s| *s) => Ok(()),
            r = self.clone().read(inbound) => r,
            r = self.clone().setup_and_dispatch() => r,
            r = &mut beats.0 => return r.context("the heartbeat task")?,
            r = self.clone().report_results() => r,
            r = self.clone().follow_bbs_cc() => r,
        };
        // The heartbeat holds the session, and so the store, until its task
        // is gone: wait for it, so the store is closed when the adapter
        // stops.
        beats.0.abort();
        let _ = (&mut beats.0).await;
        result
    }

    /// Run per-frame work beside the reader, reaping what has finished.
    fn spawn(&self, work: impl std::future::Future<Output = ()> + Send + 'static) {
        let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        while let Some(r) = tasks.try_join_next() {
            if let Err(e) = r
                && e.is_panic()
            {
                tracing::error!("a relay stream task panicked: {e}");
            }
        }
        tasks.spawn(work);
    }

    /// Queue a control frame that nothing waits on (an immediate transfer
    /// result, a directory reply). With the control queue full it is
    /// dropped, logged and counted, as Hub's peer drops it.
    fn send(&self, payload: F) {
        let what = match &payload {
            F::TransferResult(_) => "a transfer result",
            F::DirectoryAnswer(_) => "a directory answer",
            F::DirectoryUnavailable(_) => "a directory refusal",
            F::FindAnswer(_) | F::FindContextAnswer(_) => "a find answer",
            F::FindUnavailable(_) => "a find refusal",
            F::GroupAnswer(_) => "a group answer",
            F::GroupUnavailable(_) => "a group refusal",
            _ => "a frame",
        };
        if let Err(link::Refused::Full) = self.tx.try_send_control(frame(payload)) {
            let n = self
                .shared
                .dropped
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                + 1;
            tracing::warn!(
                dropped = n,
                "the relay stream's control queue is full; {what} was not sent"
            );
        }
    }

    /// Send a request on a control slot, waiting for room, and wait for its
    /// reply.
    async fn request(&self, id: &str, payload: F) -> Result<mp::FederationFrame> {
        let (tx, rx) = oneshot::channel();
        self.waiters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id.to_string(), tx);
        let sent = match self.tx.reserve_control().await {
            Some(permit) => permit
                .send(Item {
                    frame: frame(payload),
                    claim: None,
                })
                .is_ok(),
            None => false,
        };
        let reply = if sent {
            Some(tokio::time::timeout(self.shared.opts.reply_timeout, rx).await)
        } else {
            None
        };
        self.waiters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id);
        Ok(reply
            .context("the relay stream is closed")?
            .context("no reply from the relay in time")??)
    }

    /// Send BBS's import results to the relay, on this stream only (Hub
    /// accepts a result from no other), on control slots. Each is reported
    /// once its frame is taken; one that cannot go before the stream ends is
    /// dropped with it, as informative results are. Results land in any
    /// order, so this stream remembers what it queued rather than keep a
    /// cursor.
    async fn report_results(self: Arc<Self>) -> Result<()> {
        let mut queued = HashSet::new();
        loop {
            let owed = self
                .shared
                .store()
                .relay_unreported(&self.connection, &mut queued, 32);
            let owed = owed?;
            if owed.is_empty() {
                tokio::select! {
                    _ = self.shared.relay_report_kick.notified() => {}
                    _ = tokio::time::sleep(self.shared.opts.poll) => {}
                }
                continue;
            }
            for o in owed {
                let Some(permit) = self.tx.reserve_control().await else {
                    return Ok(());
                };
                let claim = if o.duplicate {
                    Claim::RelayDuplicate(o.id)
                } else {
                    Claim::RelayResult(o.id)
                };
                let item = Item {
                    frame: frame(F::TransferResult(transfer_result(&o))),
                    claim: Some(claim),
                };
                if permit.send(item).is_err() {
                    return Ok(());
                }
                queued.insert((o.duplicate, o.id));
                tracing::info!(
                    handoff = o.handoff_id,
                    state = o.state,
                    reason = o.reason,
                    "reported an import's result to the relay"
                );
            }
        }
    }

    fn deliver(&self, id: &str, f: mp::FederationFrame) {
        if let Some(w) = self
            .waiters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id)
        {
            let _ = w.send(f);
        }
    }

    /// End the stream for a fresh hello once BBS's latest hello differs
    /// from this stream's on cc.v1 (D138).
    async fn follow_bbs_cc(self: Arc<Self>) -> Result<()> {
        let mut bbs = self.shared.bbs_cc.subscribe();
        let changed = bbs
            .wait_for(|c| c.is_some_and(|c| c != self.cc))
            .await
            .map(|c| c.unwrap_or_default());
        match changed {
            Ok(now) => Err(Rehello(now).into()),
            Err(_) => std::future::pending().await,
        }
    }

    /// Refresh trust, then, once BBS has said hello this run, claim the
    /// route (D138: before BBS first connects, its namespace has no route,
    /// so cc transfers to it wait at the relay), then hand off pending work.
    async fn setup_and_dispatch(self: Arc<Self>) -> Result<()> {
        self.refresh_trust("").await.context("trust refresh")?;
        let mut bbs = self.shared.bbs_cc.subscribe();
        if bbs.borrow().is_none() {
            tracing::info!("waiting for BBS's hello before registering the route");
        }
        // A hello that differs from ours ends the stream instead.
        if bbs.wait_for(|c| *c == Some(self.cc)).await.is_err() {
            return std::future::pending().await;
        }
        self.claim_route().await?;
        self.shared.relay.send_replace(Some(RelayLink {
            tx: self.tx.clone(),
            connection: self.connection.clone(),
            find: self.finds(),
            group: self.groups(),
        }));
        self.shared
            .store()
            .session_ready(&self.connection, now_micros())?;
        tracing::info!(
            connection = self.connection,
            "route registered; federation is ready"
        );
        self.dispatch().await
    }

    /// Page trust from the relay and apply it; only once every page has
    /// applied is the enrolled list refreshed, so BBS never hears a partial
    /// one. Cached trust stays usable if this fails.
    async fn refresh_trust(&self, namespace: &str) -> Result<()> {
        self.read_trust(namespace).await?;
        // A whole read can start the list; a change only updates one.
        self.shared.refresh_enrolled(namespace.is_empty());
        Ok(())
    }

    async fn read_trust(&self, namespace: &str) -> Result<()> {
        let mut token = Vec::new();
        for _ in 0..MAX_TRUST_PAGES {
            let id = new_id();
            let reply = self
                .request(
                    &id,
                    F::TrustQuery(mp::TrustQuery {
                        query_id: id.clone(),
                        namespace: namespace.to_string(),
                        page_token: token,
                    }),
                )
                .await?;
            let Some(F::TrustPage(page)) = reply.payload else {
                bail!("the relay answered a trust query with something else");
            };
            if !page.error_code.is_empty() {
                return Err(TrustRefused(page.error_code).into());
            }
            self.apply_trust(&page)?;
            if page.next_page_token.is_empty() || !namespace.is_empty() {
                return Ok(());
            }
            token = page.next_page_token;
        }
        bail!("the relay's trust pages did not end")
    }

    fn apply_trust(&self, page: &mp::TrustPage) -> Result<()> {
        let now = now_micros();
        let store = self.shared.store();
        for b in &page.bindings {
            // A bad binding is skipped, not the page: its revocations still
            // apply.
            if !verify::valid_namespace(&b.namespace)
                || b.authority_public_key.len() != 32
                || b.revision == 0
            {
                tracing::warn!(namespace = b.namespace, "skipping a malformed binding");
                continue;
            }
            if !sign::usable_key(&b.authority_public_key) {
                tracing::warn!(
                    namespace = b.namespace,
                    "skipping a binding whose authority key is not a usable Ed25519 key \
                     (not a point, or of small order)"
                );
                continue;
            }
            let binding = Binding {
                namespace: b.namespace.clone(),
                authority_key: b.authority_public_key.clone(),
                revision: b.revision,
                disabled: b.disabled,
            };
            match store.put_binding(&binding, now) {
                Ok(true) => tracing::info!(
                    namespace = b.namespace,
                    revision = b.revision,
                    disabled = b.disabled,
                    "trusted namespace binding"
                ),
                Ok(false) => {}
                // A conflict keeps the stored binding.
                Err(err) => tracing::warn!("binding {}: {err:#}", b.namespace),
            }
        }
        for rec in &page.revocations {
            match verify::revocation(&store, rec) {
                Ok(r) => {
                    if store.put_revocation(&r.namespace, &r.public_key, rec, now)? {
                        tracing::warn!(namespace = r.namespace, "a key was revoked");
                    }
                }
                Err(r) => tracing::warn!("revocation: {r}"),
            }
        }
        for rec in &page.credentials {
            if let Err(r) = verify::credential(&store, rec) {
                tracing::warn!("credential: {r}");
            }
        }
        Ok(())
    }

    /// Claim this namespace's route on the relay (HOST_NAMESPACE).
    async fn claim_route(&self) -> Result<()> {
        let claim_id = new_id();
        let claim = mp::RouteClaim {
            namespace: self.shared.s.namespace.clone(),
            installation_id: self.shared.s.installation_id.clone(),
            connection_id: self.connection.clone(),
            claim_id: claim_id.clone(),
        };
        let record = sign::sign(
            &self.shared.s.key,
            mp::RecordKind::RouteClaim,
            claim.encode_to_vec(),
        );
        let reply = self
            .request(
                &claim_id,
                F::RegisterRoute(mp::RegisterRoute {
                    claim: Some(record),
                    credential: Some(self.shared.s.credential.clone()),
                }),
            )
            .await
            .context("route claim")?;
        match reply.payload {
            Some(F::RouteResult(r)) if r.accepted => Ok(()),
            Some(F::RouteResult(r)) => bail!(
                "the relay refused the route for {}: {} {}",
                self.shared.s.namespace,
                r.error_code,
                r.detail
            ),
            _ => bail!("the relay answered a route claim with something else"),
        }
    }

    /// Hand off pending outbound work: wait for room (up to [`QUEUE`]
    /// transfers queued), claim the oldest (committed as attempted, its
    /// envelope signed at the first claim), then queue it. It becomes sent
    /// when the transport takes it.
    async fn dispatch(&self) -> Result<()> {
        let shared = &self.shared;
        loop {
            let Some(permit) = self.tx.reserve().await else {
                return Ok(());
            };
            let claimed =
                shared
                    .store()
                    .claim_outbound(&self.connection, now_micros(), |message| {
                        seal(shared, message)
                    });
            let claimed = claimed?;
            let Some(c) = claimed else {
                drop(permit);
                tokio::select! {
                    _ = shared.relay_kick.notified() => {}
                    _ = tokio::time::sleep(shared.opts.poll) => {}
                }
                continue;
            };
            let item = Item {
                frame: wire::transfer_frame(&c.handoff_id, &c.bytes, &c.destination),
                claim: Some(Claim::Handoff(Direction::Outbound, c.id)),
            };
            if permit.send(item).is_err() {
                shared
                    .store()
                    .requeue(Direction::Outbound, c.id, now_micros())?;
                return Ok(());
            }
            tracing::info!(handoff = c.handoff_id, "queued a transfer for the relay");
        }
    }

    async fn heartbeat(self: Arc<Self>) -> Result<()> {
        let mut tick = tokio::time::interval(self.shared.opts.heartbeat);
        tick.tick().await;
        let mut nonce = 0u64;
        loop {
            tick.tick().await;
            let silent = self
                .last_recv
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .elapsed();
            if silent > self.shared.opts.peer_timeout {
                bail!("the relay was silent for {silent:?}");
            }
            // Frames waiting this long with none taken: flow control is full,
            // so the relay is not reading, whatever heartbeats it sends.
            let stalled = self.tx.stalled_for();
            if stalled > self.shared.opts.peer_timeout {
                bail!("the relay is not reading: frames have waited {stalled:?} to be sent");
            }
            nonce += 1;
            // Ahead of queued transfers, so a full queue never silences us.
            self.tx
                .try_send_priority(frame(F::Heartbeat(mp::Heartbeat { nonce })));
        }
    }

    async fn read(self: Arc<Self>, inbound: &mut Streaming<Vec<u8>>) -> Result<()> {
        while let Some(raw) = inbound.message().await? {
            *self
                .last_recv
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Instant::now();
            let parsed = wire::parse_frame(&raw).context("a frame from the relay")?;
            match parsed.frame.payload {
                Some(F::Hello(_)) => bail!("the relay repeated its hello"),
                Some(F::Heartbeat(_)) => {}
                Some(F::RouteResult(r)) => {
                    let id = r.claim_id.clone();
                    self.deliver(
                        &id,
                        mp::FederationFrame {
                            payload: Some(F::RouteResult(r)),
                        },
                    );
                }
                Some(F::TrustPage(p)) => {
                    let id = p.query_id.clone();
                    self.deliver(
                        &id,
                        mp::FederationFrame {
                            payload: Some(F::TrustPage(p)),
                        },
                    );
                }
                Some(F::TrustChanged(c)) => self.trust_changed(c.namespace),
                Some(F::Transfer(t)) => {
                    self.on_transfer(t, parsed.envelope.unwrap_or_default());
                }
                Some(F::TransferResult(r)) => self.on_transfer_result(r),
                Some(F::DirectoryQuery(q)) => {
                    if let Some((rec, q)) = self.check_directory_query(q) {
                        let s = self.clone();
                        self.spawn(async move { s.answer_directory(rec, q).await });
                    }
                }
                Some(F::DirectoryAnswer(a)) => self.on_directory_answer(a),
                Some(F::DirectoryUnavailable(u)) => self.on_directory_unavailable(u),
                // Find frames only from a relay that listed find.v1 (Hub's
                // onFind); from another they fall to the catch-all below.
                Some(F::FindQuery(fq)) if self.finds() => {
                    self.on_find_query::<mp::FindQuery>(fq.query, fq.credential)
                }
                Some(F::FindContextQuery(fq)) if self.finds() => {
                    self.on_find_query::<mp::FindContextQuery>(fq.query, fq.credential)
                }
                Some(F::FindAnswer(a)) if self.finds() => {
                    let hash = answer_hash::<mp::FindQuery>(a.answer.as_ref());
                    self.on_find_answer(hash, F::FindAnswer(a));
                }
                Some(F::FindContextAnswer(a)) if self.finds() => {
                    let hash = answer_hash::<mp::FindContextQuery>(a.answer.as_ref());
                    self.on_find_answer(hash, F::FindContextAnswer(a));
                }
                Some(F::FindUnavailable(u)) if self.finds() => self.on_find_unavailable(u),
                // Group frames (D134) only from a relay that listed
                // group-read.v1, as find's.
                Some(F::GroupQuery(gq)) if self.groups() => self.on_group_query(gq),
                Some(F::GroupAnswer(a)) if self.groups() => {
                    let hash = group_answer_hash(a.answer.as_ref());
                    self.on_find_answer(hash, F::GroupAnswer(a));
                }
                Some(F::GroupUnavailable(u)) if self.groups() => self.on_group_unavailable(u),
                Some(other) => {
                    tracing::debug!("ignoring an unexpected frame from the relay: {other:?}")
                }
                None => tracing::debug!("ignoring a frame with no payload this adapter knows"),
            }
        }
        Ok(())
    }

    /// Refresh a namespace's trust after the relay says it changed, retried
    /// until it applies or the stream ends (a revocation must not wait for
    /// the next stream), unless the relay refuses it for good. One refresh
    /// per namespace at a time: a change during one makes it run once more
    /// when it ends, so the latest state wins.
    fn trust_changed(self: &Arc<Self>, namespace: String) {
        {
            let mut refreshing = self
                .refreshing
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(again) = refreshing.get_mut(&namespace) {
                *again = true;
                return;
            }
            refreshing.insert(namespace.clone(), false);
        }
        let s = self.clone();
        self.spawn(async move {
            let mut wait = s.shared.opts.backoff_min;
            loop {
                match s.refresh_trust(&namespace).await {
                    Err(err) if retryable(&err) => {
                        tracing::warn!(
                            namespace,
                            "trust refresh after a change: {err:#}; retrying in {wait:?}"
                        );
                        tokio::time::sleep(wait).await;
                        wait = (wait * 2).min(s.shared.opts.backoff_max);
                        continue;
                    }
                    Err(err) => tracing::error!(
                        namespace,
                        "trust refresh after a change: {err:#}; not retrying"
                    ),
                    Ok(()) => {}
                }
                let mut refreshing = s.refreshing.lock().unwrap_or_else(PoisonError::into_inner);
                match refreshing.get_mut(&namespace) {
                    Some(again) if *again => *again = false,
                    _ => {
                        refreshing.remove(&namespace);
                        return;
                    }
                }
            }
        });
    }

    /// Admit one transfer for BBS: verify the envelope from its exact bytes,
    /// then store it pending. Its result comes from BBS's import; a conflict,
    /// or a duplicate of a settled import, is answered here, and BBS is not
    /// offered it again. A duplicate of an import not yet settled gets that
    /// import's result once it has one.
    fn on_transfer(&self, t: mp::Transfer, raw: Vec<u8>) {
        let shared = &self.shared;
        let reply = |disposition: mp::TransferDisposition, code_: &str, detail: &str| {
            self.send(F::TransferResult(mp::TransferResult {
                handoff_id: t.handoff_id.clone(),
                disposition: disposition as i32,
                error_code: code_.to_string(),
                detail: bounded(detail, 1024),
                refused: Vec::new(),
            }));
        };
        let reject = |r: verify::Reason| {
            tracing::info!(
                handoff = t.handoff_id,
                reason = r.code,
                "refused a transfer: {}",
                r.detail
            );
            reply(mp::TransferDisposition::Rejected, r.code, &r.detail);
        };
        if !verify::valid_id(&t.handoff_id) {
            return reject(reason(verify::INVALID_MESSAGE, "invalid handoff ID"));
        }
        let verified = {
            let store = shared.store();
            verify::envelope(&store, &raw)
        };
        let v = match verified {
            Ok(v) => v,
            Err(r) => return reject(r),
        };
        let m = &v.message;
        let id = m.id.clone().unwrap_or_default();
        let ours = &shared.s.namespace;
        if id.namespace == *ours {
            return reject(reason(
                verify::NOT_AUTHORIZED,
                format!("messages from {ours} originate only at its home"),
            ));
        }
        // D138: the transfer is for its destination; empty is the
        // recipient's namespace. It must be ours and name someone here.
        let to = m
            .recipient
            .as_ref()
            .and_then(|r| r.entity.as_ref())
            .map(|e| e.namespace.clone())
            .unwrap_or_default();
        let destination = if t.destination.is_empty() {
            to.clone()
        } else {
            t.destination.clone()
        };
        if destination != *ours {
            return reject(reason(
                verify::NOT_AUTHORIZED,
                format!("this home does not relay to {destination}"),
            ));
        }
        let named = bbs_core::cc::named(m, ours);
        if named.is_empty() {
            return reject(reason(
                verify::NOT_AUTHORIZED,
                format!("the message names no address in {ours}"),
            ));
        }
        // A connected BBS without cc.v1 never sees cc: refused here, each
        // address named.
        if !m.cc.is_empty() && *shared.bbs_cc.borrow() == Some(false) {
            let detail = "BBS does not support cc (cc.v1)";
            tracing::info!(
                handoff = t.handoff_id,
                "refused a transfer with cc: {detail}"
            );
            self.send(F::TransferResult(mp::TransferResult {
                handoff_id: t.handoff_id.clone(),
                disposition: mp::TransferDisposition::Rejected as i32,
                error_code: verify::CC_UNSUPPORTED.to_string(),
                detail: detail.to_string(),
                refused: bbs_core::cc::refusals(&named, verify::CC_UNSUPPORTED, detail),
            }));
            return;
        }
        // Offered to BBS as it came: empty for the recipient's namespace.
        let offered = if destination == to {
            ""
        } else {
            destination.as_str()
        };
        let intake = shared.store().intake_inbound(
            &new_id(),
            &t.handoff_id,
            &self.connection,
            &id,
            offered,
            &v.bytes,
            &raw,
            m.expires_at_unix_micros.unwrap_or_default(),
            now_micros(),
        );
        match intake {
            Ok(Intake::New) => {
                tracing::info!(
                    handoff = t.handoff_id,
                    origin = format!("{}:{}", id.namespace, id.message_id),
                    "received a transfer for BBS"
                );
                shared.bbs_kick.notify_one();
            }
            // The same message again: answered as the first was, rejected
            // if it was (expired, or refused by BBS), else already known.
            // One whose first has no result yet waits for it, so the two
            // are never answered differently.
            Ok(Intake::Duplicate(prior)) if prior.state == "rejected" => {
                let code_ = crate::adapter::relay_code(&prior.reason);
                reply(mp::TransferDisposition::Rejected, &code_, &prior.detail)
            }
            Ok(Intake::Duplicate(prior)) if prior.settled() => {
                reply(mp::TransferDisposition::AlreadyKnown, "", "")
            }
            Ok(Intake::Duplicate(_)) => tracing::info!(
                handoff = t.handoff_id,
                origin = format!("{}:{}", id.namespace, id.message_id),
                "a duplicate transfer waits for its first's result"
            ),
            // Outbound only.
            Ok(Intake::Repeated(_) | Intake::HandoffReused) => {}
            Ok(Intake::Conflict) => reject(reason(
                verify::MESSAGE_CONFLICT,
                format!(
                    "{}:{} is already known with different content",
                    id.namespace, id.message_id
                ),
            )),
            Err(err) => {
                tracing::error!("storing a transfer: {err:#}");
                reject(reason(
                    verify::STORAGE_UNAVAILABLE,
                    "the adapter could not store it",
                ));
            }
        }
    }

    /// The relay's informative result for one of our transfers, accepted
    /// only on the stream it was attempted on.
    fn on_transfer_result(&self, r: mp::TransferResult) {
        let (state, why) = match mp::TransferDisposition::try_from(r.disposition) {
            Ok(mp::TransferDisposition::Received) => ("received", String::new()),
            Ok(mp::TransferDisposition::AlreadyKnown) => ("received", "already_known".to_string()),
            // Rejected, and any disposition this adapter does not know (D108).
            _ => ("rejected", code(&r.error_code)),
        };
        let detail = if state == "rejected" {
            bounded(&r.detail, 1024)
        } else {
            String::new()
        };
        // D138: the addresses refused, within Hub's bounds; a malformed
        // list is dropped rather than passed on.
        let refused = if r.refused.len() <= bbs_core::cc::MAX + 1
            && r.refused.iter().all(|x| {
                x.address.as_ref().is_some_and(bbs_core::cc::valid_address)
                    && x.reason.len() <= 64
                    && x.detail.len() <= 1024
            }) {
            r.refused.clone()
        } else {
            tracing::warn!(
                handoff = r.handoff_id,
                "the relay refused malformed addresses"
            );
            Vec::new()
        };
        let recorded = self.shared.store().outbound_result(
            &r.handoff_id,
            &self.connection,
            state,
            &why,
            &detail,
            &refused,
            now_micros(),
        );
        match recorded {
            Ok(true) => {}
            Ok(false) => {
                tracing::debug!(
                    handoff = r.handoff_id,
                    "a result for no transfer attempted on this stream"
                );
                return;
            }
            Err(err) => {
                tracing::error!("recording a transfer result: {err:#}");
                return;
            }
        }
        tracing::info!(
            handoff = r.handoff_id,
            state,
            reason = why,
            "the relay answered a transfer"
        );
        self.shared.report_kick.notify_one();
    }

    /// An answer to a query this adapter asked on this stream, found by the
    /// query record hash it binds; any other is ignored, as Hub does.
    fn on_directory_answer(&self, fa: mp::FederatedDirectoryAnswer) {
        let Some(rec) = &fa.answer else {
            return;
        };
        let Ok(a) = verify::decode::<mp::DirectoryAnswer>(&rec.payload, wire::MAX_DIRECTORY) else {
            tracing::debug!("ignoring an undecodable directory answer");
            return;
        };
        let waiter = answered(
            &mut self
                .shared
                .remote
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
            &self.connection,
            &a.query_record_hash,
        );
        match waiter {
            Some(q) => {
                let _ = q.done.send(F::DirectoryAnswer(fa));
            }
            None => tracing::debug!("a late or unknown directory answer"),
        }
    }

    /// The relay's refusal of a query this adapter asked on this stream.
    fn on_directory_unavailable(&self, u: mp::DirectoryUnavailable) {
        let waiter = {
            let mut remote = self
                .shared
                .remote
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            match remote.get(&u.query_id) {
                Some(q) if q.connection == self.connection => remote.remove(&u.query_id),
                _ => None,
            }
        };
        match waiter {
            Some(q) => {
                let _ = q.done.send(F::DirectoryUnavailable(u));
            }
            None => tracing::debug!(query = u.query_id, "a late or unknown directory refusal"),
        }
    }

    fn finds(&self) -> bool {
        self.find.load(Ordering::Acquire)
    }

    /// An answer to a find this adapter asked on this stream, found by the
    /// query record hash it binds; any other is ignored, as Hub does.
    fn on_find_answer(&self, hash: Option<Vec<u8>>, f: F) {
        let Some(hash) = hash else {
            tracing::debug!("ignoring an undecodable find answer");
            return;
        };
        let waiter = answered(
            &mut self
                .shared
                .remote
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
            &self.connection,
            &hash,
        );
        match waiter {
            Some(q) => {
                let _ = q.done.send(f);
            }
            None => tracing::debug!("a late or unknown find answer"),
        }
    }

    /// The relay's refusal of a find this adapter asked on this stream
    /// (Hub's `onUnavailable`).
    fn on_find_unavailable(&self, u: mp::FindUnavailable) {
        let waiter = {
            let mut remote = self
                .shared
                .remote
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            match remote.get(&u.query_id) {
                Some(q) if q.connection == self.connection => remote.remove(&u.query_id),
                _ => None,
            }
        };
        match waiter {
            Some(q) => {
                let _ = q.done.send(F::FindUnavailable(u));
            }
            None => tracing::debug!(query = u.query_id, "a late or unknown find refusal"),
        }
    }

    fn groups(&self) -> bool {
        self.group.load(Ordering::Acquire)
    }

    /// The relay's refusal of a group query this adapter asked on this
    /// stream.
    fn on_group_unavailable(&self, u: mp::GroupUnavailable) {
        let waiter = {
            let mut remote = self
                .shared
                .remote
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            match remote.get(&u.query_id) {
                Some(q) if q.connection == self.connection => remote.remove(&u.query_id),
                _ => None,
            }
        };
        match waiter {
            Some(q) => {
                let _ = q.done.send(F::GroupUnavailable(u));
            }
            None => tracing::debug!(query = u.query_id, "a late or unknown group refusal"),
        }
    }

    fn group_unavailable(&self, query_id: &str, code_: &str, detail: &str) {
        self.send(F::GroupUnavailable(mp::GroupUnavailable {
            query_id: query_id.to_string(),
            error_code: code_.to_string(),
            detail: bounded(detail, groupread::MAX_DETAIL_BYTES),
        }));
    }

    /// A group query from another home (D134). BBS hosts no Hub groups, so
    /// it is a home whose switch is always off: a query for this namespace
    /// is answered `group_not_exposed`, signed, before any other check, as
    /// Hub's `answerGroup` puts the switch first. One for another namespace
    /// is refused as Hub's non-relay home refuses it: the credential and the
    /// query's own checks first, then `namespace_unknown`. A query that does
    /// not decode, has no valid ID, or is past its deadline is dropped.
    fn on_group_query(self: &Arc<Self>, fq: mp::FederatedGroupQuery) {
        let shared = &self.shared;
        let (Some(rec), Some(cred)) = (fq.query, fq.credential) else {
            return;
        };
        // Capped before it is decoded.
        let Ok(q) = verify::decode::<mp::GroupQuery>(&rec.payload, groupread::MAX_QUERY_BYTES)
        else {
            return;
        };
        if !verify::valid_id(&q.query_id) {
            return;
        }
        if q.namespace == shared.s.namespace {
            if now_micros() > q.deadline_unix_micros {
                return;
            }
            let Some(hash) = sign::hash(&rec) else {
                return;
            };
            tracing::info!(query = q.query_id, "refused a group query: not exposed");
            let answer = mp::GroupAnswer {
                query_record_hash: hash.to_vec(),
                namespace: shared.s.namespace.clone(),
                result: Some(mp::GroupResult {
                    query_id: q.query_id,
                    error_code: groupread::NOT_EXPOSED.into(),
                    detail: "this home does not answer group reads".into(),
                    ..Default::default()
                }),
            };
            let signed = sign::sign(
                &shared.s.key,
                mp::RecordKind::GroupAnswer,
                answer.encode_to_vec(),
            );
            self.send(F::GroupAnswer(mp::FederatedGroupAnswer {
                answer: Some(signed),
                credential: Some(shared.s.credential.clone()),
            }));
            return;
        }
        let checked = {
            let store = shared.store();
            verify::credential(&store, &cred).and_then(|c| {
                verify::subject(&rec, mp::RecordKind::GroupQuery, &c)?;
                groupread::check_query(&q, now_micros())
                    .map_err(|e| reason(verify::INVALID_MESSAGE, e))?;
                let ns = q.requester.as_ref().map(|r| r.namespace.as_str());
                if !c.host_namespace || ns != Some(c.namespace.as_str()) {
                    return Err(reason(
                        verify::NOT_AUTHORIZED,
                        "the credential does not host the requester's namespace",
                    ));
                }
                Ok(())
            })
        };
        let (code_, detail) = match checked {
            // As for a find query: a store failure takes Hub's fallback.
            Err(r) if r.code == verify::STORAGE_UNAVAILABLE => {
                (verify::INVALID_SIGNATURE, r.detail)
            }
            Err(r) => (r.code, r.detail),
            Ok(()) if now_micros() > q.deadline_unix_micros => return,
            Ok(()) => (
                verify::NAMESPACE_UNKNOWN,
                format!("this home does not serve {}", q.namespace),
            ),
        };
        tracing::info!(
            query = q.query_id,
            reason = code_,
            "refused a group query: {detail}"
        );
        self.group_unavailable(&q.query_id, code_, &detail);
    }

    fn find_unavailable(&self, query_id: &str, code_: &str, detail: &str) {
        self.send(F::FindUnavailable(mp::FindUnavailable {
            query_id: query_id.to_string(),
            error_code: code_.to_string(),
            detail: bounded(detail, 1024),
        }));
    }

    /// Check a find query of either kind in Hub's order
    /// (`verifyFindQuery`), refusing what fails, and answer one for this
    /// namespace beside the reader. A query that does not decode, or has no
    /// valid ID, is dropped: there is no ID to refuse it under. So is one
    /// past its deadline: its asker has given up.
    fn on_find_query<Q: Query>(
        self: &Arc<Self>,
        rec: Option<mp::SignedRecord>,
        cred: Option<mp::SignedRecord>,
    ) {
        let shared = &self.shared;
        let (Some(rec), Some(cred)) = (rec, cred) else {
            return;
        };
        // Capped before it is decoded.
        let Ok(q) = verify::decode::<Q>(&rec.payload, find::MAX_QUERY_BYTES) else {
            return;
        };
        if !verify::valid_id(q.query_id()) {
            return;
        }
        let checked = {
            let store = shared.store();
            verify::credential(&store, &cred).and_then(|c| {
                verify::subject(&rec, Q::QUERY_KIND, &c)?;
                q.check().map_err(|e| reason(verify::INVALID_MESSAGE, e))?;
                let who = q.requester().and_then(|r| r.entity.as_ref());
                if !c.assert_senders || who.is_none_or(|e| e.namespace != c.namespace) {
                    return Err(reason(
                        verify::NOT_AUTHORIZED,
                        "query requester is not asserted by its credential",
                    ));
                }
                Ok(())
            })
        };
        if let Err(r) = checked {
            // As for a directory query: a store failure takes Hub's fallback.
            let code_ = if r.code == verify::STORAGE_UNAVAILABLE {
                verify::INVALID_SIGNATURE
            } else {
                r.code
            };
            tracing::info!(
                query = q.query_id(),
                reason = code_,
                "refused a {} query: {}",
                Q::WHAT,
                r.detail
            );
            self.find_unavailable(q.query_id(), code_, &r.detail);
            return;
        }
        if now_micros() > q.deadline() {
            return;
        }
        if q.namespace() != shared.s.namespace {
            self.find_unavailable(
                q.query_id(),
                verify::NAMESPACE_UNKNOWN,
                &format!("this home does not serve {}", q.namespace()),
            );
            return;
        }
        let s = self.clone();
        self.spawn(async move { s.answer_find(rec, q).await });
    }

    /// Answer a checked find query for this namespace with BBS's result,
    /// signed and bound to the query (HOST_NAMESPACE), or refuse it as
    /// [`Shared::local_find`] says. A result from BBS that the asker would
    /// refuse as out of bounds is answered as a failure instead.
    async fn answer_find<Q: Query>(self: Arc<Self>, rec: mp::SignedRecord, q: Q) {
        let shared = &self.shared;
        let deadline = q.deadline().min(now_micros() + MAX_DIRECTORY_WAIT);
        let query_id = q.query_id().to_string();
        let Some(hash) = sign::hash(&rec) else {
            return;
        };
        let result = match shared.local_find(q.clone(), deadline).await {
            Ok(Some(result)) => result,
            Ok(None) => {
                tracing::info!(
                    query = query_id,
                    "BBS did not answer a {} query in time",
                    Q::WHAT
                );
                return;
            }
            Err((code_, detail)) => {
                tracing::info!(
                    query = query_id,
                    reason = code_,
                    "refused a {} query: {detail}",
                    Q::WHAT
                );
                self.find_unavailable(&query_id, code_, &detail);
                return;
            }
        };
        let result = find::within_bounds(&q, result);
        let answer = Q::answer(hash.to_vec(), shared.s.namespace.clone(), result);
        let signed = sign::sign(&shared.s.key, Q::ANSWER_KIND, answer.encode_to_vec());
        self.send(Q::answer_frame(signed, shared.s.credential.clone()));
    }

    fn unavailable(&self, query_id: &str, code_: &str, detail: &str) {
        self.send(F::DirectoryUnavailable(mp::DirectoryUnavailable {
            query_id: query_id.to_string(),
            error_code: code_.to_string(),
            detail: bounded(detail, 1024),
        }));
    }

    /// Check a directory query in Hub's order, refusing what fails. Returns
    /// the query to answer: one for this namespace, before its deadline.
    fn check_directory_query(
        &self,
        fq: mp::FederatedDirectoryQuery,
    ) -> Option<(mp::SignedRecord, mp::DirectoryQuery)> {
        let shared = &self.shared;
        let (Some(rec), Some(cred)) = (fq.query, &fq.credential) else {
            return None;
        };
        let Ok(q) = verify::decode::<mp::DirectoryQuery>(&rec.payload, wire::MAX_DIRECTORY) else {
            return None;
        };
        if !verify::valid_id(&q.query_id) {
            return None;
        }
        let checked = {
            let store = shared.store();
            verify::credential(&store, cred).and_then(|c| {
                verify::subject(&rec, mp::RecordKind::DirectoryQuery, &c)?;
                let who = q.requester.as_ref().and_then(|r| r.entity.as_ref());
                if !c.assert_senders
                    || who.is_none_or(|e| {
                        e.namespace != c.namespace || !verify::valid_entity_id(&e.entity_id)
                    })
                {
                    return Err(reason(
                        verify::NOT_AUTHORIZED,
                        "query requester is not asserted by its credential",
                    ));
                }
                if !q.alias.is_empty() && !q.entity_id.is_empty() {
                    return Err(reason(
                        verify::INVALID_MESSAGE,
                        "alias and entity_id are mutually exclusive",
                    ));
                }
                Ok(())
            })
        };
        if let Err(r) = checked {
            // A store failure takes Hub's fallback for a query that fails
            // verification (asReason(err, RInvalidSignature)).
            let code_ = if r.code == verify::STORAGE_UNAVAILABLE {
                verify::INVALID_SIGNATURE
            } else {
                r.code
            };
            self.unavailable(&q.query_id, code_, &r.detail);
            return None;
        }
        if now_micros() > q.deadline_unix_micros {
            return None; // late: the asker has given up
        }
        if q.namespace != shared.s.namespace {
            self.unavailable(
                &q.query_id,
                verify::NAMESPACE_UNKNOWN,
                &format!("this home does not serve {}", q.namespace),
            );
            return None;
        }
        Some((rec, q))
    }

    /// Answer a checked directory query for this namespace with BBS's
    /// answer, signed and bound to the query (HOST_NAMESPACE).
    async fn answer_directory(self: Arc<Self>, rec: mp::SignedRecord, q: mp::DirectoryQuery) {
        let shared = &self.shared;
        let now = now_micros();
        let deadline = q.deadline_unix_micros.min(now + 30_000_000);
        let query_id = q.query_id.clone();
        let Some(mut result) = shared.local_directory(q, deadline).await else {
            tracing::info!(
                query = query_id,
                "BBS did not answer a directory query in time"
            );
            return;
        };
        result.query_id = query_id.clone();
        let Some(hash) = sign::hash(&rec) else {
            return;
        };
        let mut answer = mp::DirectoryAnswer {
            query_record_hash: hash.to_vec(),
            namespace: shared.s.namespace.clone(),
            result: Some(result),
        };
        if answer.encoded_len() > wire::MAX_DIRECTORY {
            answer.result = Some(mp::DirectoryResult {
                query_id,
                error_code: verify::FRAME_TOO_LARGE.to_string(),
                detail: "the directory page is too large".to_string(),
                ..Default::default()
            });
        }
        let signed = sign::sign(
            &shared.s.key,
            mp::RecordKind::DirectoryAnswer,
            answer.encode_to_vec(),
        );
        self.send(F::DirectoryAnswer(mp::FederatedDirectoryAnswer {
            answer: Some(signed),
            credential: Some(shared.s.credential.clone()),
        }));
    }
}

/// The longest a directory query may wait for its answer, and the wait
/// when BBS sets no deadline (Hub's `Directory`).
const MAX_DIRECTORY_WAIT: i64 = 30_000_000;
const DEFAULT_DIRECTORY_WAIT: i64 = 5_000_000;
/// The shortest wait: BBS's deadline is from BBS's clock, so one already
/// past here (by skew, or a slow hop) still gets a moment.
const MIN_DIRECTORY_WAIT: i64 = 1_000_000;
/// The longest page token passed either way, as BBS bounds its clients'.
const MAX_PAGE_TOKEN: usize = 4096;
/// The longest alias a query may carry.
const MAX_ALIAS: usize = 128;

/// Its place among the queries waiting on the relay, given up however the
/// asker stops waiting.
struct Asked<'a> {
    shared: &'a Shared,
    id: String,
}

impl Drop for Asked<'_> {
    fn drop(&mut self) {
        self.shared
            .remote
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.id);
    }
}

/// Answer BBS's directory query about another namespace: sign it as this
/// installation, with a fresh query ID and BBS's deadline, kept between 1
/// and 30 seconds from now on this clock (5 when BBS sets none), ask the
/// relay, and return the destination
/// home's answer once it is verified as bound to the query and signed by a
/// host of that namespace. Every failure is a result with an error code
/// (the relay's, or `relay_unavailable`, `directory_timeout`, `queue_full`,
/// and `invalid_signature` or `route_not_authorized` when the answer fails
/// verification here, so a local trust gap cannot pass for the destination's
/// own reason), never an empty directory. The result carries BBS's query ID.
pub(crate) async fn remote_directory(
    shared: &Shared,
    q: mp::DirectoryQuery,
) -> mp::DirectoryResult {
    let bbs_query = q.query_id.clone();
    let failed = |code_: &str, detail: &str| mp::DirectoryResult {
        query_id: bbs_query.clone(),
        error_code: code_.to_string(),
        detail: bounded(detail, 1024),
        ..Default::default()
    };
    if let Err((code_, detail)) = check_asked(shared, q.requester.as_ref(), &q.namespace) {
        return failed(code_, &detail);
    }
    if !q.alias.is_empty() && !q.entity_id.is_empty() {
        return failed(
            verify::INVALID_ARGUMENT,
            "alias and entity_id are mutually exclusive",
        );
    }
    if !q.entity_id.is_empty() && !verify::valid_entity_id(&q.entity_id) {
        return failed(verify::INVALID_ARGUMENT, "the entity ID is invalid");
    }
    if q.alias.len() > MAX_ALIAS || q.alias.chars().any(char::is_control) {
        return failed(verify::INVALID_ARGUMENT, "the alias is invalid");
    }
    if q.page_token.len() > MAX_PAGE_TOKEN {
        return failed(verify::INVALID_ARGUMENT, "the page token is too long");
    }
    let now = now_micros();
    let deadline = match q.deadline_unix_micros {
        0 => now + DEFAULT_DIRECTORY_WAIT,
        d => d.clamp(now + MIN_DIRECTORY_WAIT, now + MAX_DIRECTORY_WAIT),
    };
    let Some(relay) = shared.relay.borrow().clone() else {
        return failed(
            verify::RELAY_UNAVAILABLE,
            "the adapter is not connected to the relay",
        );
    };
    let namespace = q.namespace.clone();
    let query = mp::DirectoryQuery {
        query_id: new_id(),
        deadline_unix_micros: deadline,
        ..q
    };
    let rec = sign::sign(
        &shared.s.key,
        mp::RecordKind::DirectoryQuery,
        query.encode_to_vec(),
    );
    let Some(hash) = sign::hash(&rec) else {
        return failed(verify::INVALID_MESSAGE, "the query could not be hashed");
    };
    let (tx, rx) = oneshot::channel();
    let asked = {
        let mut remote = shared.remote.lock().unwrap_or_else(PoisonError::into_inner);
        if remote.len() >= MAX_DIRECTORY_QUERIES {
            return failed(verify::QUEUE_FULL, "too many pending directory queries");
        }
        remote.insert(
            query.query_id.clone(),
            RemoteQuery {
                hash,
                connection: relay.connection.clone(),
                done: tx,
            },
        );
        Asked {
            shared,
            id: query.query_id.clone(),
        }
    };
    let sent = relay
        .tx
        .try_send_control(frame(F::DirectoryQuery(mp::FederatedDirectoryQuery {
            query: Some(rec),
            credential: Some(shared.s.credential.clone()),
        })));
    if let Err(refused) = sent {
        return match refused {
            link::Refused::Full => failed(verify::QUEUE_FULL, "the relay stream is full"),
            link::Refused::Closed => failed(verify::RELAY_UNAVAILABLE, "the relay stream closed"),
        };
    }
    tracing::info!(
        query = query.query_id,
        namespace,
        "asked the relay a directory query"
    );
    let wait = Duration::from_micros((deadline - now_micros()).max(0) as u64);
    let reply = tokio::time::timeout(wait, rx).await;
    drop(asked);
    let reply = match reply {
        Ok(Ok(reply)) => reply,
        Ok(Err(_)) => return failed(verify::RELAY_UNAVAILABLE, "the relay stream closed"),
        Err(_) => {
            return failed(
                verify::DIRECTORY_TIMEOUT,
                &format!("no answer from {namespace} before the deadline"),
            );
        }
    };
    let fa = match reply {
        F::DirectoryUnavailable(u) => {
            let code_ = if u.error_code.is_empty() {
                verify::HOME_OFFLINE.to_string()
            } else {
                code(&u.error_code)
            };
            return failed(&code_, &format!("directory unavailable: {}", u.detail));
        }
        F::DirectoryAnswer(fa) => fa,
        _ => return failed(verify::INVALID_MESSAGE, "an unexpected reply"),
    };
    let verified = {
        let store = shared.store();
        verify_answer(&store, &fa, &hash, &namespace)
    };
    let mut result = match verified {
        Ok(result) => result,
        Err(r) => {
            // This installation's own refusal of the answer, under a code of
            // its own: a local trust gap (no binding here is
            // namespace_unknown) must not read as the destination's answer.
            let code_ = if r.code == verify::NOT_AUTHORIZED {
                verify::NOT_AUTHORIZED
            } else {
                verify::INVALID_SIGNATURE
            };
            tracing::warn!(
                namespace,
                reason = r.code,
                "refused a directory answer: {}",
                r.detail
            );
            return failed(code_, &format!("the answer failed verification: {r}"));
        }
    };
    // BBS takes at most a page of entries; a home that sends more is
    // answering out of contract.
    const MAX_ENTRIES: usize = 100;
    if result.entities.len() > MAX_ENTRIES || result.runs.len() > MAX_ENTRIES {
        return failed(
            verify::INVALID_MESSAGE,
            &format!("the answer carries over {MAX_ENTRIES} entries"),
        );
    }
    if result.next_page_token.len() > MAX_PAGE_TOKEN {
        return failed(
            verify::INVALID_MESSAGE,
            &format!("the answer's page token is over {MAX_PAGE_TOKEN} bytes"),
        );
    }
    result.query_id = bbs_query;
    result.detail = bounded(&result.detail, 1024);
    if !result.error_code.is_empty() {
        result.error_code = code(&result.error_code);
    }
    result
}

/// Check what any query BBS asks of another namespace must be: asked by an
/// entity of this namespace, which this installation asserts, with a valid
/// run if one is named (as Hub's `checkAddress`), of another namespace.
fn check_asked(
    shared: &Shared,
    requester: Option<&mp::Requester>,
    namespace: &str,
) -> Result<(), (&'static str, String)> {
    let ours = &shared.s.namespace;
    let who = requester.and_then(|r| r.entity.as_ref());
    if who.is_none_or(|e| e.namespace != *ours || !verify::valid_entity_id(&e.entity_id)) {
        return Err((
            verify::NOT_AUTHORIZED,
            format!("this installation asserts only requesters in {ours}"),
        ));
    }
    let run = requester.and_then(|r| r.run_id.as_deref());
    if run.is_some_and(|r| !verify::valid_id(r)) {
        return Err((
            verify::INVALID_ARGUMENT,
            "the requester's run ID is invalid".into(),
        ));
    }
    if !verify::valid_namespace(namespace) || namespace == ours {
        return Err((
            verify::INVALID_ARGUMENT,
            format!("{namespace:?} is not another installation's namespace"),
        ));
    }
    Ok(())
}

/// How long a find waits for its answer when BBS sets no deadline (Hub's
/// `FindDeadline`); it is kept between [`MIN_DIRECTORY_WAIT`] and
/// [`MAX_DIRECTORY_WAIT`] as a directory query's is.
const DEFAULT_FIND_WAIT: i64 = 10_000_000;

/// Answer BBS's find query of either kind about another namespace, as
/// Hub's `Node.Find` asks one: give it a fresh query ID and BBS's deadline
/// (kept between 1 and 30 seconds from now, 10 when BBS sets none), check
/// its bounds, sign it as this installation, and ask the relay, but only a
/// relay whose hello listed find.v1. The destination's answer is returned
/// once it is verified: signed by a host of that namespace, bound to this
/// query, and within the query's bounds as received. Every failure is a
/// result with an error code (the relay's, or `find_unsupported`,
/// `relay_unavailable`, `find_timeout`, `queue_full`, `invalid_argument`;
/// when the answer fails verification here, `route_not_authorized` for a
/// signer that does not host the namespace and `invalid_signature` for every
/// other failure, an undecodable answer included, as for directory answers;
/// and `invalid_message` for a verified result out of bounds), never an
/// empty result. The destination's own `error_code` passes through as a
/// reason code (`code`). The result carries BBS's query ID.
pub(crate) async fn remote_find<Q: Query>(shared: &Shared, mut q: Q) -> Q::Result {
    let bbs_query = q.query_id().to_string();
    let failed = |code_: &str, detail: &str| {
        Q::error(bbs_query.clone(), code_.into(), bounded(detail, 1024))
    };
    if let Err((code_, detail)) = check_asked(shared, q.requester(), q.namespace()) {
        return failed(code_, &detail);
    }
    let now = now_micros();
    let deadline = match q.deadline() {
        0 => now + DEFAULT_FIND_WAIT,
        d => d.clamp(now + MIN_DIRECTORY_WAIT, now + MAX_DIRECTORY_WAIT),
    };
    let Some(relay) = shared.relay.borrow().clone() else {
        return failed(
            verify::RELAY_UNAVAILABLE,
            "the adapter is not connected to the relay",
        );
    };
    if !relay.find {
        return failed(find::FIND_UNSUPPORTED, "the relay does not support find");
    }
    let namespace = q.namespace().to_string();
    q.stamp(new_id(), deadline);
    if let Err(e) = q.check() {
        return failed(verify::INVALID_ARGUMENT, &e);
    }
    let query_id = q.query_id().to_string();
    let rec = sign::sign(&shared.s.key, Q::QUERY_KIND, q.encode_to_vec());
    let Some(hash) = sign::hash(&rec) else {
        return failed(verify::INVALID_MESSAGE, "the query could not be hashed");
    };
    let (tx, rx) = oneshot::channel();
    let asked = {
        let mut remote = shared.remote.lock().unwrap_or_else(PoisonError::into_inner);
        if remote.len() >= MAX_DIRECTORY_QUERIES {
            return failed(verify::QUEUE_FULL, "too many pending queries");
        }
        remote.insert(
            query_id.clone(),
            RemoteQuery {
                hash,
                connection: relay.connection.clone(),
                done: tx,
            },
        );
        Asked {
            shared,
            id: query_id.clone(),
        }
    };
    let sent = relay
        .tx
        .try_send_control(frame(Q::query_frame(rec, shared.s.credential.clone())));
    if let Err(refused) = sent {
        return match refused {
            link::Refused::Full => failed(verify::QUEUE_FULL, "the relay stream is full"),
            link::Refused::Closed => failed(verify::RELAY_UNAVAILABLE, "the relay stream closed"),
        };
    }
    tracing::info!(
        query = query_id,
        namespace,
        "asked the relay a {} query",
        Q::WHAT
    );
    let wait = Duration::from_micros((deadline - now_micros()).max(0) as u64);
    let reply = tokio::time::timeout(wait, rx).await;
    drop(asked);
    let reply = match reply {
        Ok(Ok(reply)) => reply,
        Ok(Err(_)) => return failed(verify::RELAY_UNAVAILABLE, "the relay stream closed"),
        Err(_) => {
            return failed(
                find::FIND_TIMEOUT,
                &format!("no answer from {namespace} before the deadline"),
            );
        }
    };
    let (answer, credential) = match reply {
        // A stream that closed fails its queries as a directory refusal.
        F::FindUnavailable(mp::FindUnavailable {
            error_code, detail, ..
        })
        | F::DirectoryUnavailable(mp::DirectoryUnavailable {
            error_code, detail, ..
        }) => {
            let code_ = if error_code.is_empty() {
                verify::HOME_OFFLINE.to_string()
            } else {
                code(&error_code)
            };
            return failed(&code_, &format!("{namespace} unavailable: {detail}"));
        }
        other => match Q::answer_of(other) {
            Some(parts) => parts,
            None => return failed(verify::INVALID_MESSAGE, "an unexpected reply"),
        },
    };
    let verified = {
        let store = shared.store();
        verify_find::<Q>(
            &store,
            answer.as_ref(),
            credential.as_ref(),
            &hash,
            &namespace,
        )
    };
    let mut result = match verified {
        Ok(result) => result,
        Err(r) => {
            let code_ = if r.code == verify::NOT_AUTHORIZED {
                verify::NOT_AUTHORIZED
            } else {
                verify::INVALID_SIGNATURE
            };
            tracing::warn!(
                namespace,
                reason = r.code,
                "refused a {} answer: {}",
                Q::WHAT,
                r.detail
            );
            return failed(code_, &format!("the answer failed verification: {r}"));
        }
    };
    // The bounds apply to the result's bytes as received (answer field 3).
    let raw = find::result_bytes(&answer.as_ref().expect("verified").payload);
    if let Err(e) = q.check_result(&result, raw) {
        tracing::warn!(namespace, "refused a {} answer: {e}", Q::WHAT);
        return failed(
            verify::INVALID_MESSAGE,
            &format!("answer from {namespace}: {e}"),
        );
    }
    Q::set_result_id(&mut result, bbs_query);
    Q::normalize_error(&mut result);
    result
}

/// Answer BBS's group query (D134) about another namespace, as Hub's
/// `Node.GroupRead` asks one: this home is the requester, so the query gets
/// this namespace's `HomeRequester`, a fresh query ID and BBS's deadline
/// (kept between 1 and 30 seconds from now, 10 when BBS sets none); it is
/// checked, signed as this installation (HOST_NAMESPACE) and asked of a
/// relay whose hello listed group-read.v1. The answer is returned once it
/// is verified: signed by a host of the namespace the query names, bound to
/// this query, and within its bounds as received. A home's signed refusal
/// passes through as it came. Every other failure is a result whose
/// `error_code` is one of [`groupread::RELAY_CODES`], never a signed
/// refusal's code, so BBS can't mistake one for the other: the relay's own
/// (any other code it sends is reported as `invalid_message`),
/// `group_unsupported`, `relay_unavailable`, `group_timeout`, `queue_full`;
/// `invalid_message` for a query that fails its checks or an answer out of
/// bounds; and, for an answer that fails verification, the reason as Hub's
/// `asReason` keeps it (`route_not_authorized`, `invalid_credential`,
/// `key_revoked`, `frame_too_large`, `invalid_message`), with
/// `invalid_signature` for a bad signature, an answer not bound to this
/// query, and anything else. The result carries BBS's query ID.
pub(crate) async fn remote_group(shared: &Shared, mut q: mp::GroupQuery) -> mp::GroupResult {
    let bbs_query = q.query_id.clone();
    let failed = |code_: &str, detail: &str| mp::GroupResult {
        query_id: bbs_query.clone(),
        error_code: code_.into(),
        detail: bounded(detail, groupread::MAX_DETAIL_BYTES),
        ..Default::default()
    };
    let ours = shared.s.namespace.clone();
    if !verify::valid_namespace(&q.namespace) || q.namespace == ours {
        return failed(
            verify::INVALID_MESSAGE,
            &format!("{:?} is not another installation's namespace", q.namespace),
        );
    }
    let now = now_micros();
    let deadline = match q.deadline_unix_micros {
        0 => now + DEFAULT_FIND_WAIT,
        d => d.clamp(now + MIN_DIRECTORY_WAIT, now + MAX_DIRECTORY_WAIT),
    };
    let Some(relay) = shared.relay.borrow().clone() else {
        return failed(
            groupread::RELAY_UNAVAILABLE,
            "the adapter is not connected to the relay",
        );
    };
    if !relay.group {
        return failed(
            groupread::UNSUPPORTED,
            "the relay does not support group reads",
        );
    }
    let namespace = q.namespace.clone();
    q.requester = Some(mp::HomeRequester { namespace: ours });
    q.query_id = new_id();
    q.deadline_unix_micros = deadline;
    if let Err(e) = groupread::check_query(&q, now_micros()) {
        return failed(verify::INVALID_MESSAGE, &e);
    }
    let query_id = q.query_id.clone();
    let rec = sign::sign(&shared.s.key, mp::RecordKind::GroupQuery, q.encode_to_vec());
    let Some(hash) = sign::hash(&rec) else {
        return failed(verify::INVALID_MESSAGE, "the query could not be hashed");
    };
    let (tx, rx) = oneshot::channel();
    let asked = {
        let mut remote = shared.remote.lock().unwrap_or_else(PoisonError::into_inner);
        if remote.len() >= MAX_DIRECTORY_QUERIES {
            return failed(verify::QUEUE_FULL, "too many pending queries");
        }
        remote.insert(
            query_id.clone(),
            RemoteQuery {
                hash,
                connection: relay.connection.clone(),
                done: tx,
            },
        );
        Asked {
            shared,
            id: query_id.clone(),
        }
    };
    let sent = relay
        .tx
        .try_send_control(frame(F::GroupQuery(mp::FederatedGroupQuery {
            query: Some(rec),
            credential: Some(shared.s.credential.clone()),
        })));
    if let Err(refused) = sent {
        return match refused {
            link::Refused::Full => failed(verify::QUEUE_FULL, "the relay stream is full"),
            link::Refused::Closed => {
                failed(groupread::RELAY_UNAVAILABLE, "the relay stream closed")
            }
        };
    }
    tracing::info!(query = query_id, namespace, "asked the relay a group query");
    let wait = Duration::from_micros((deadline - now_micros()).max(0) as u64);
    let reply = tokio::time::timeout(wait, rx).await;
    drop(asked);
    let reply = match reply {
        Ok(Ok(reply)) => reply,
        Ok(Err(_)) => return failed(groupread::RELAY_UNAVAILABLE, "the relay stream closed"),
        Err(_) => {
            return failed(
                groupread::TIMEOUT,
                &format!("no answer from {namespace} before the deadline"),
            );
        }
    };
    let (answer, credential) = match reply {
        // A stream that closed fails its queries as a directory refusal.
        F::GroupUnavailable(mp::GroupUnavailable {
            error_code, detail, ..
        })
        | F::DirectoryUnavailable(mp::DirectoryUnavailable {
            error_code, detail, ..
        }) => {
            let code_ = match error_code.as_str() {
                "" => verify::HOME_OFFLINE,
                c if groupread::RELAY_CODES.contains(&c) => c,
                _ => verify::INVALID_MESSAGE,
            };
            return failed(
                code_,
                &format!("{namespace} unavailable: {error_code} {detail}"),
            );
        }
        F::GroupAnswer(a) => (a.answer, a.credential),
        _ => return failed(verify::INVALID_MESSAGE, "an unexpected reply"),
    };
    let verified = {
        let store = shared.store();
        verify_group(&store, answer.as_ref(), credential.as_ref(), &namespace)
    };
    let a = match verified {
        Ok(a) => a,
        Err(r) => {
            // The specific reason, as Hub's asReason keeps it; one outside
            // the relay's codes (a store failure) is invalid_signature.
            let code_ = if groupread::RELAY_CODES.contains(&r.code) {
                r.code
            } else {
                verify::INVALID_SIGNATURE
            };
            tracing::warn!(
                namespace,
                reason = r.code,
                "refused a group answer: {}",
                r.detail
            );
            return failed(code_, &format!("the answer failed verification: {r}"));
        }
    };
    // Bound to this query and namespace, with a result (Hub's `bound`).
    if a.namespace != namespace || a.query_record_hash[..] != hash[..] || a.result.is_none() {
        tracing::warn!(namespace, "refused a group answer: not bound to this query");
        return failed(
            verify::INVALID_SIGNATURE,
            "the answer is not bound to this query and namespace",
        );
    }
    let size = answer.as_ref().expect("verified").payload.len();
    if let Err(e) = groupread::check_answer(&q, &hash, &a, size) {
        tracing::warn!(namespace, "refused a group answer: {e}");
        return failed(
            verify::INVALID_MESSAGE,
            &format!("answer from {namespace}: {e}"),
        );
    }
    let mut result = a.result.expect("checked");
    result.query_id = bbs_query;
    result
}

/// Check that a group answer is signed by a HOST_NAMESPACE credential of
/// `ns`, the namespace the query names (Hub's `GroupRead` with
/// `verifySigned`); the binding and bounds are [`groupread::check_answer`]'s.
fn verify_group(
    store: &crate::store::Store,
    rec: Option<&mp::SignedRecord>,
    cred: Option<&mp::SignedRecord>,
    ns: &str,
) -> Result<mp::GroupAnswer, verify::Reason> {
    let (Some(rec), Some(cred)) = (rec, cred) else {
        return Err(reason(
            verify::INVALID_MESSAGE,
            "answer and credential required",
        ));
    };
    let c = verify::credential(store, cred)?;
    verify::subject(rec, mp::RecordKind::GroupAnswer, &c)?;
    if !c.host_namespace || c.namespace != ns {
        return Err(reason(
            verify::NOT_AUTHORIZED,
            format!("answer signer does not host {ns}"),
        ));
    }
    verify::decode(&rec.payload, groupread::MAX_ANSWER_BYTES)
}

/// The query hash a group answer claims, if it decodes.
fn group_answer_hash(rec: Option<&mp::SignedRecord>) -> Option<Vec<u8>> {
    let a: mp::GroupAnswer = verify::decode(&rec?.payload, groupread::MAX_ANSWER_BYTES).ok()?;
    Some(a.query_record_hash)
}

/// Check that a find answer is signed by a HOST_NAMESPACE credential of the
/// namespace it names, which is `ns`, and bound to exactly our query
/// (Hub's `verifyFind` and `bound`).
fn verify_find<Q: Query>(
    store: &crate::store::Store,
    rec: Option<&mp::SignedRecord>,
    cred: Option<&mp::SignedRecord>,
    hash: &[u8; 32],
    ns: &str,
) -> Result<Q::Result, verify::Reason> {
    let (Some(rec), Some(cred)) = (rec, cred) else {
        return Err(reason(
            verify::INVALID_MESSAGE,
            "answer and credential required",
        ));
    };
    let c = verify::credential(store, cred)?;
    verify::subject(rec, Q::ANSWER_KIND, &c)?;
    if !c.host_namespace {
        return Err(reason(
            verify::NOT_AUTHORIZED,
            "answer signer hosts no namespace",
        ));
    }
    let a: Q::Answer = verify::decode(&rec.payload, find::MAX_ANSWER_BYTES)?;
    let (bound, answer_ns, result) = Q::parts(a);
    if c.namespace != answer_ns {
        return Err(reason(
            verify::NOT_AUTHORIZED,
            format!("answer signer does not host {answer_ns}"),
        ));
    }
    match result {
        Some(result) if answer_ns == ns && bound[..] == hash[..] => Ok(result),
        _ => Err(reason(
            verify::INVALID_SIGNATURE,
            "answer is not bound to this query and namespace",
        )),
    }
}

/// The query hash a find answer of kind `Q` claims, if it decodes.
fn answer_hash<Q: Query>(rec: Option<&mp::SignedRecord>) -> Option<Vec<u8>> {
    let a: Q::Answer = verify::decode(&rec?.payload, find::MAX_ANSWER_BYTES).ok()?;
    Some(Q::parts(a).0)
}

/// Check that an answer is signed by a HOST_NAMESPACE credential of `ns`
/// and bound to exactly our query (Hub's `verifyAnswer`).
fn verify_answer(
    store: &crate::store::Store,
    fa: &mp::FederatedDirectoryAnswer,
    hash: &[u8; 32],
    ns: &str,
) -> Result<mp::DirectoryResult, verify::Reason> {
    let (Some(rec), Some(cred)) = (&fa.answer, &fa.credential) else {
        return Err(reason(
            verify::INVALID_MESSAGE,
            "answer and credential required",
        ));
    };
    let c = verify::credential(store, cred)?;
    verify::subject(rec, mp::RecordKind::DirectoryAnswer, &c)?;
    if !c.host_namespace || c.namespace != ns {
        return Err(reason(
            verify::NOT_AUTHORIZED,
            format!("answer signer does not host {ns}"),
        ));
    }
    let a: mp::DirectoryAnswer = verify::decode(&rec.payload, wire::MAX_DIRECTORY)?;
    match a.result {
        Some(result) if a.namespace == ns && a.query_record_hash[..] == hash[..] => Ok(result),
        _ => Err(reason(
            verify::INVALID_SIGNATURE,
            "answer is not bound to this query and namespace",
        )),
    }
}

/// The envelope for a message BBS froze: its exact bytes signed as a
/// MESSAGE record, with this installation's credential.
pub(crate) fn seal(shared: &Shared, message: &[u8]) -> Vec<u8> {
    mp::SignedEnvelope {
        message: Some(sign::sign(
            &shared.s.key,
            mp::RecordKind::Message,
            message.to_vec(),
        )),
        credential: Some(shared.s.credential.clone()),
    }
    .encode_to_vec()
}

/// Aborts its task when dropped, so a session's helper tasks end with it.
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An answer binds a query only on the stream it was asked on.
    #[test]
    fn answers_match_only_queries_asked_on_their_stream() {
        let mut remote = HashMap::new();
        let (done, _rx) = oneshot::channel();
        remote.insert(
            "q1".to_string(),
            RemoteQuery {
                hash: [7; 32],
                connection: "a".into(),
                done,
            },
        );
        assert!(answered(&mut remote, "b", &[7; 32]).is_none());
        assert!(answered(&mut remote, "a", &[8; 32]).is_none());
        assert_eq!(remote.len(), 1, "a stray answer leaves the query waiting");
        assert!(answered(&mut remote, "a", &[7; 32]).is_some());
        assert!(remote.is_empty());
    }
}
