//! `bbs serve`: a gRPC server over the service layer. It owns the SQLite file;
//! message writers must use this process so waiters see their commits. Local
//! credential administration is observed separately on calls and stream checks.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::Connection;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;
use tokio_stream::wrappers::{ReceiverStream, TcpListenerStream};
use tokio_stream::{Stream, StreamExt};
use tonic::{Request, Response, Status, Streaming};

use crate::db;
use crate::proto::bbs_server::{Bbs, BbsServer};
use crate::proto::{self, Kind};
use crate::protocol::Policy;
use crate::service::{self, Caller, TimerLimits, Watched};

mod call_log;
mod credentials;
mod integration;
mod mail;
mod origin;
mod web;

/// SQLite's page cache for the server's connection, in KiB: enough to keep the
/// hot tables in memory, within the container's memory limit.
const SERVER_CACHE_KIB: i64 = 128 * 1024;
/// The search reader's page cache: a scan reads the board's text once, so a
/// large cache would only hold what the system's file cache already does.
const READER_CACHE_KIB: i64 = 16 * 1024;
/// Keepalive pings let a vanished client free its waiter slot within ~30s.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);
const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(10);
/// A waiting agent is alive; keep it clear of stale-agent retirement.
const WAIT_TOUCH_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// A waiter re-checks its inbox this often even unwoken, so a change the
/// mail hook can't attribute, such as another process's write, still arrives.
const WAIT_RECHECK_INTERVAL: Duration = Duration::from_secs(60);
/// An open stream re-checks its caller's credentials this often even when
/// nothing it can see has changed them.
const CREDENTIAL_RECHECK_INTERVAL: Duration = Duration::from_secs(60);
/// How often the server looks for another process's commit, such as `bbs
/// admin human revoke`, so a revoked caller's streams end within this long.
const OTHER_WRITERS_INTERVAL: Duration = Duration::from_secs(5);
/// Leave time for process teardown within a ten-second container grace period.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(8);
/// Activity events stored together: at most this many, waiting at most this
/// long for more after the first.
const ACTIVITY_BATCH: usize = 64;
const ACTIVITY_BATCH_WAIT: Duration = Duration::from_millis(50);

/// `bbs serve --web`: where the web UI listens, and the origin browsers reach
/// it at when that is not the listening address itself.
pub struct Web {
    pub addr: SocketAddr,
    pub origin: Option<String>,
    /// Take the caller's address from the proxy's X-Forwarded-For.
    pub forwarded: bool,
}

/// A proxy in front of the server that says where its callers are.
#[derive(Default)]
pub struct Proxy {
    /// Also serve gRPC here, to connections opening with a PROXY header.
    pub listen: Option<SocketAddr>,
    /// The socket of a tailscaled that knows its callers' device names.
    pub tailscaled: Option<PathBuf>,
}

#[allow(clippy::too_many_arguments)]
pub async fn run(
    listen: SocketAddr,
    web: Option<Web>,
    integration: Option<SocketAddr>,
    proxy: Proxy,
    dir: &Path,
    namespace: Option<&str>,
    require_human_token: bool,
    protocol: Policy,
    timer_limits: TimerLimits,
) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let mut conn = db::open(&dir.join("bbs.db"))?;
    // Every call shares this connection; with SQLite's 2 MB default each feed
    // query re-reads its pages from the file through system calls.
    conn.pragma_update(None, "cache_size", -SERVER_CACHE_KIB)?;
    db::migrate_in(&mut conn, namespace)?;
    serve(
        conn,
        listen,
        web,
        integration,
        proxy,
        dir,
        require_human_token,
        protocol,
        timer_limits,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn serve(
    mut conn: Connection,
    listen: SocketAddr,
    web: Option<Web>,
    integration: Option<SocketAddr>,
    proxy: Proxy,
    dir: &Path,
    require_human_token: bool,
    protocol: Policy,
    timer_limits: TimerLimits,
) -> Result<()> {
    let signal = shutdown_signal()?;
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .with_context(|| format!("binding {listen}"))?;
    let addr = listener.local_addr()?;
    // Bound and checked before anything is served, so a bad origin or a busy
    // port stops `serve` at once.
    let web = match web {
        Some(web) => {
            let listener = tokio::net::TcpListener::bind(web.addr)
                .await
                .with_context(|| format!("binding {}", web.addr))?;
            let boundary = web::Boundary::new(listener.local_addr()?, web.origin.as_deref())?;
            Some((listener, boundary, web.forwarded))
        }
        None => None,
    };
    let integration = match integration {
        Some(addr) => Some(
            tokio::net::TcpListener::bind(addr)
                .await
                .with_context(|| format!("binding {addr}"))?,
        ),
        None => None,
    };
    let proxied = match proxy.listen {
        Some(addr) => Some(
            tokio::net::TcpListener::bind(addr)
                .await
                .with_context(|| format!("binding {addr}"))?,
        ),
        None => None,
    };
    // Handoffs a stopped server left attempted are uncertain: they become
    // unknown, and nothing offers them again.
    let interrupted = service::integration::interrupt_attempted(&mut conn)?;
    if interrupted > 0 {
        tracing::warn!(
            interrupted,
            "integration handoffs interrupted by the last stop are now unknown"
        );
    }
    let reader = open_reader(&dir.join("bbs.db"))?;
    let state = Arc::new(State {
        conn: Mutex::new(conn),
        reader: Mutex::new(Some(reader)),
        notify: watch::Sender::new(0),
        activity: watch::Sender::new(0),
        waiters: Mutex::new(HashSet::new()),
        mail: Default::default(),
        credentials: Default::default(),
        shutdown: watch::Sender::new(false),
        require_human_token,
        protocol,
        auth_failures: Mutex::new(HashMap::new()),
        timer_limits,
        clock: Arc::new(Utc::now),
        integrations: Default::default(),
        origins: origin::Origins::new(proxy.tailscaled),
    });
    // A new recommendation, as from a deploy, may leave humans behind.
    state.notify_behind_clients(&mut state.lock_conn());
    tokio::spawn(run_timers(state.clone()));
    tokio::spawn(watch_other_writers(state.clone()));
    tokio::spawn(integration::sweep(state.clone()));
    let (health, health_service) = tonic_health::server::health_reporter();
    health.set_serving::<BbsServer<Server>>().await;
    let (_none, mut proxied_conns) = mpsc::channel(1);
    let proxy_addr = proxied.as_ref().map(|l| l.local_addr()).transpose()?;
    if let Some(listener) = proxied {
        proxied_conns = origin::accept_proxied(listener);
    }
    let incoming = TcpListenerStream::new(listener)
        .map(|conn| conn.map(origin::Conn::direct))
        .merge(ReceiverStream::new(proxied_conns));
    let server = tonic::transport::Server::builder()
        .http2_keepalive_interval(Some(KEEPALIVE_INTERVAL))
        .http2_keepalive_timeout(Some(KEEPALIVE_TIMEOUT))
        .add_service(health_service)
        .add_service(BbsServer::new(Server(state.clone())))
        .serve_with_incoming_shutdown(incoming, state.stopping());
    tokio::pin!(server);
    // Tests read this line to learn the port when listening on port 0.
    println!("bbs serve listening on {addr}");
    // The web UI runs alongside the gRPC server, never apart from it: if it
    // fails, `serve` exits with its error rather than carry on without it.
    type WebUi = std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>;
    let mut web_ui: Option<WebUi> = match web {
        Some((listener, boundary, forwarded)) => {
            let web_addr = listener.local_addr()?;
            println!("bbs serve web UI on http://{web_addr}");
            tracing::info!(%web_addr, origin = %boundary.origin(), "serving web UI");
            Some(Box::pin(web::serve(
                listener,
                Server(state.clone()),
                boundary,
                forwarded,
            )))
        }
        None => None,
    };
    if let Some(proxy_addr) = proxy_addr {
        tracing::info!(%proxy_addr, "serving proxied connections");
    }
    type Listener = std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>;
    let mut integration: Option<Listener> = match integration {
        Some(listener) => {
            let integration_addr = listener.local_addr()?;
            println!("bbs serve integration stream on {integration_addr}");
            tracing::info!(%integration_addr, "serving the integration stream");
            let server = tonic::transport::Server::builder()
                .http2_keepalive_interval(Some(KEEPALIVE_INTERVAL))
                .http2_keepalive_timeout(Some(KEEPALIVE_TIMEOUT))
                .max_concurrent_streams(Some(integration::MAX_STREAMS_PER_CONNECTION))
                .add_service(integration::service(
                    state.clone(),
                    Some(&dir.join("bbs.db")),
                )?)
                .serve_with_incoming_shutdown(TcpListenerStream::new(listener), {
                    let state = state.clone();
                    async move { state.stopping().await }
                });
            Some(Box::pin(async move { Ok(server.await?) }))
        }
        None => None,
    };
    tracing::info!(%addr, state_dir = %dir.display(), "serving");
    tokio::select! {
        result = &mut server => result?,
        result = async {
            match web_ui.as_mut() {
                Some(web_ui) => web_ui.await,
                None => std::future::pending().await,
            }
        } => {
            // It only returns once shutdown begins, which has not.
            result?;
            anyhow::bail!("the web UI stopped serving");
        }
        result = async {
            match integration.as_mut() {
                Some(integration) => integration.await,
                None => std::future::pending().await,
            }
        } => {
            result?;
            anyhow::bail!("the integration listener stopped serving");
        }
        result = signal => {
            result?;
            health.set_not_serving::<BbsServer<Server>>().await;
            health.set_service_status("", tonic_health::ServingStatus::NotServing).await;
            state.shutdown.send_replace(true);
            let drained = async {
                let web = async {
                    match web_ui.as_mut() {
                        Some(web_ui) => web_ui.await,
                        None => Ok(()),
                    }
                };
                let integration = async {
                    match integration.as_mut() {
                        Some(integration) => integration.await,
                        None => Ok(()),
                    }
                };
                let (grpc, web, integration) = tokio::join!(&mut server, web, integration);
                grpc?;
                web?;
                integration
            };
            match tokio::time::timeout(SHUTDOWN_GRACE, drained).await {
                Ok(result) => result?,
                // Health watchers and clients that stop consuming streams can
                // otherwise keep the HTTP/2 connection alive indefinitely.
                Err(_) => tracing::warn!("shutdown grace expired; closing remaining connections"),
            }
        }
    }
    Ok(())
}

fn shutdown_signal() -> Result<impl std::future::Future<Output = Result<()>>> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate())?;
        let mut interrupt = signal(SignalKind::interrupt())?;
        Ok(async move {
            tokio::select! {
                _ = terminate.recv() => {},
                _ = interrupt.recv() => {},
            }
            Ok(())
        })
    }
    #[cfg(not(unix))]
    Ok(async { tokio::signal::ctrl_c().await.map_err(Into::into) })
}

/// The status a failed service call returns.
fn status_of(err: anyhow::Error) -> Status {
    if err
        .downcast_ref::<crate::auth::AuthenticationError>()
        .is_some()
    {
        Status::unauthenticated(err.to_string())
    } else if err.downcast_ref::<service::SyncPageTooLarge>().is_some() {
        Status::resource_exhausted(err.to_string())
    } else if let Some(e) = err.downcast_ref::<service::integration::InvalidRequest>() {
        Status::invalid_argument(e.to_string())
    } else {
        Status::failed_precondition(format!("{err:#}"))
    }
}

/// A read-only connection to the server's database (WAL, so it reads beside
/// the writer), for searches.
fn open_reader(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("opening {} for searches", path.display()))?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.pragma_update(None, "cache_size", -READER_CACHE_KIB)?;
    Ok(conn)
}

struct State {
    conn: Mutex<Connection>,
    /// Bumped after every committed change; waiters and feeds re-check on it.
    notify: watch::Sender<u64>,
    /// Bumped after each batch of agent activity, which nothing else watches.
    activity: watch::Sender<u64>,
    /// A read-only connection for searches, which read every message's text,
    /// so they never hold `conn`. None runs them on `conn` (tests).
    reader: Mutex<Option<Connection>>,
    /// Inboxes with a `WaitForMail` stream open.
    waiters: Mutex<HashSet<mail::Key>>,
    /// Wakes those waiters when a call may have given them mail.
    mail: mail::Mail,
    /// Wakes open streams when a call or another process may have changed
    /// their caller's credentials.
    credentials: credentials::Credentials,
    shutdown: watch::Sender<bool>,
    require_human_token: bool,
    protocol: Policy,
    auth_failures: Mutex<HashMap<IpAddr, (Instant, u32)>>,
    timer_limits: TimerLimits,
    /// The time timers fire by; tests set it.
    clock: Clock,
    /// Open integration streams, so RPCs can ask their adapters.
    integrations: integration::Sessions,
    origins: origin::Origins,
}

type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

struct ConnGuard<'a> {
    conn: MutexGuard<'a, Connection>,
    mail: &'a mail::Mail,
    credentials: &'a credentials::Credentials,
}

impl std::ops::Deref for ConnGuard<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        &self.conn
    }
}

impl std::ops::DerefMut for ConnGuard<'_> {
    fn deref_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }
}

impl Drop for ConnGuard<'_> {
    fn drop(&mut self) {
        self.mail.after_call(&self.conn);
        self.credentials.after_call();
    }
}

/// What a watch stream waits on between snapshots: one change signal, or
/// two, and optionally a shortest time between fetches, so a busy board
/// costs a watcher at most one fetch per interval.
struct Changes {
    signal: watch::Receiver<u64>,
    also: Option<watch::Receiver<u64>>,
    interval: Option<(Duration, tokio::time::Instant)>,
}

impl Changes {
    fn new(signal: watch::Receiver<u64>) -> Changes {
        Changes {
            signal,
            also: None,
            interval: None,
        }
    }

    /// Wake on either signal, at most once per `interval`.
    fn coalesced(
        signal: watch::Receiver<u64>,
        also: watch::Receiver<u64>,
        interval: Duration,
    ) -> Changes {
        Changes {
            signal,
            also: Some(also),
            interval: Some((interval, tokio::time::Instant::now())),
        }
    }

    /// Until a change, and then until the interval since the last fetch is up.
    async fn changed(&mut self) {
        // A signal's sender lives as long as the server state, so neither ends.
        match &mut self.also {
            Some(also) => {
                tokio::select! {
                    _ = self.signal.changed() => {}
                    _ = also.changed() => {}
                }
            }
            None => {
                let _ = self.signal.changed().await;
            }
        }
        if let Some((interval, last)) = self.interval {
            tokio::time::sleep_until(last + interval).await;
        }
    }

    /// About to fetch: what has changed so far is covered.
    fn taken(&mut self) {
        self.signal.borrow_and_update();
        if let Some(also) = &mut self.also {
            also.borrow_and_update();
        }
        if let Some((_, last)) = &mut self.interval {
            *last = tokio::time::Instant::now();
        }
    }
}

/// The shortest time between a summary watcher's fetches.
const SUMMARY_INTERVAL: Duration = Duration::from_secs(1);

/// The longest the scheduler sleeps, so a changed wall clock is noticed.
const TIMER_RECHECK: Duration = Duration::from_secs(60);

/// Fire due timers, then sleep until the next is due (or the recheck), waking
/// early after any committed change, which may have added one. A timer due
/// while the server was down fires on the first pass.
async fn run_timers(state: Arc<State>) {
    let mut changes = state.notify.subscribe();
    loop {
        changes.borrow_and_update();
        let now = (state.clock)();
        let wait = match state
            .call(move |conn| {
                let completed = service::check_agent_drains(conn, now)?;
                let (fired, next) = service::fire_timers(conn, now)?;
                Ok((fired + completed, next))
            })
            .await
        {
            Ok((fired, next)) => {
                if fired > 0 {
                    state.changed();
                }
                match next {
                    // Already due (more than one pass's worth): go again now.
                    Some(next) => (next - now)
                        .to_std()
                        .unwrap_or(Duration::ZERO)
                        .min(TIMER_RECHECK),
                    None => TIMER_RECHECK,
                }
            }
            Err(status) if status.code() == tonic::Code::Unavailable => return,
            Err(status) => {
                tracing::warn!("firing timers: {}", status.message());
                TIMER_RECHECK
            }
        };
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = changes.changed() => {}
            _ = state.stopping() => return,
        }
    }
}

/// Have every credential watcher re-check when another process commits to
/// the database, as `bbs admin` does when it rotates or revokes a credential.
/// The update hook sees only this server's own writes.
async fn watch_other_writers(state: Arc<State>) {
    let mut tick = tokio::time::interval(OTHER_WRITERS_INTERVAL);
    let mut last = None;
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = state.stopping() => return,
        }
        match state.call(|conn| db::data_version(conn)).await {
            Ok(version) => {
                if last.is_some_and(|last| last != version) {
                    state.credentials.everyone();
                }
                last = Some(version);
            }
            Err(status) if status.code() == tonic::Code::Unavailable => return,
            Err(status) => {
                tracing::warn!("checking for other writers: {}", status.message());
                state.credentials.everyone();
            }
        }
    }
}

impl State {
    fn check_auth_rate(&self, peer: Option<IpAddr>) -> Result<(), Status> {
        let mut failures = self
            .auth_failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        failures.retain(|_, (since, _)| since.elapsed() < Duration::from_secs(60));
        if peer.is_some_and(|ip| failures.get(&ip).is_some_and(|(_, count)| *count >= 20))
            || (failures.len() >= 1024 && peer.is_some_and(|ip| !failures.contains_key(&ip)))
        {
            return Err(Status::resource_exhausted(
                "too many authentication failures; retry after one minute",
            ));
        }
        Ok(())
    }

    /// Who is calling and from where, once their address is allowed to try.
    fn identify<T>(
        self: &Arc<Self>,
        req: &Request<T>,
    ) -> impl Future<Output = Result<(Option<IpAddr>, Caller), Status>> + Send + use<T> {
        let state = self.clone();
        let remote = req.remote_addr();
        let mut caller = caller(req, self.require_human_token);
        async move {
            let peer = remote.map(|addr| addr.ip());
            state.enforce_auth_rate(peer, &caller).await?;
            if let Some(remote) = remote {
                caller.origin = Some(state.origins.of(remote).await);
            }
            Ok((peer, caller))
        }
    }

    async fn enforce_auth_rate(
        self: &Arc<Self>,
        peer: Option<IpAddr>,
        caller: &Caller,
    ) -> Result<(), Status> {
        if let Err(limited) = self.check_auth_rate(peer) {
            // NAT, proxies and port-forwards can put many humans on one IP.
            // An invalid client must never lock out authenticated colleagues.
            let caller = caller.clone();
            self.call(move |conn| service::whoami(conn, &caller))
                .await
                .map_err(|_| limited)?;
        }
        Ok(())
    }

    fn record_auth_failure(&self, peer: Option<IpAddr>, status: &Status) {
        if status.code() != tonic::Code::Unauthenticated {
            return;
        }
        if let Some(peer) = peer {
            let mut failures = self
                .auth_failures
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if failures.len() < 1024 || failures.contains_key(&peer) {
                let entry = failures.entry(peer).or_insert((Instant::now(), 0));
                entry.1 = entry.1.saturating_add(1);
            }
        }
    }

    /// The status that ends a stream once its caller's credentials fail:
    /// checked at once, then whenever a call or another process may have
    /// changed them, and every [`CREDENTIAL_RECHECK_INTERVAL`] regardless.
    /// Runs independently of message delivery, including blocked channel sends.
    async fn watch_credentials(self: &Arc<Self>, caller: Arc<Caller>) -> Status {
        if !self.require_human_token && caller.human_token.is_none() {
            return std::future::pending().await;
        }
        let mut changes = self.credentials.subscribe();
        let mut recheck = tokio::time::interval_at(
            Instant::now() + CREDENTIAL_RECHECK_INTERVAL,
            CREDENTIAL_RECHECK_INTERVAL,
        );
        loop {
            // Mark seen before checking, so a change after the check still wakes us.
            let seen = changes.borrow_and_update().latest();
            let c = caller.clone();
            let me = match self.call(move |conn| service::whoami(conn, &c)).await {
                Ok(me) => (me.kind, me.id),
                Err(status) => return status,
            };
            loop {
                tokio::select! {
                    _ = changes.changed() => {
                        if changes.borrow_and_update().changed_since(me, seen) {
                            break;
                        }
                    }
                    _ = recheck.tick() => break,
                }
            }
        }
    }

    async fn stopping(&self) {
        let _ = self
            .shutdown
            .subscribe()
            .wait_for(|stopping| *stopping)
            .await;
    }

    /// Run `f` on the connection off the async runtime, labelled in the call
    /// log by where it was called from.
    #[track_caller]
    fn call<T, F>(
        self: &Arc<Self>,
        f: F,
    ) -> impl Future<Output = Result<T, Status>> + Send + 'static
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    {
        let at = std::panic::Location::caller();
        self.clone()
            .call_as(call_log::Label::At(at), move |conn, _| f(conn))
    }

    /// Run `f` on the connection off the async runtime. Every call takes the
    /// one connection in turn, so the call log records how long each waited
    /// for it and held it.
    async fn call_as<T, F>(self: Arc<Self>, label: call_log::Label, f: F) -> Result<T, Status>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection, &mut call_log::Record) -> Result<T> + Send + 'static,
    {
        let state = self;
        let record = call_log::Record::new(label, std::time::Instant::now());
        tokio::task::spawn_blocking(move || {
            // Before the guard, so the guard drops first.
            let mut record = record;
            let mut conn = state.lock_conn();
            record.locked();
            if *state.shutdown.borrow() {
                return Err(Status::unavailable("server is shutting down"));
            }
            let out = f(&mut conn, &mut record).map_err(status_of);
            // An agent calling with a new client changes what agent
            // listings show, and may leave its human behind. The flag is set
            // even when `f` then rolled back; the check reads committed state,
            // so it then finds nothing new.
            if db::take_client_changed() {
                state.notify_behind_clients(&mut conn);
                state.changed();
            }
            out
        })
        .await
        .map_err(|err| {
            tracing::error!("service call failed: {err}");
            Status::internal("internal error")
        })?
    }

    /// Run `f` off the async runtime on the search reader, in one read
    /// transaction, or on the server's connection when there is no reader.
    async fn read<T, F>(self: Arc<Self>, rpc: &'static str, f: F) -> Result<T, Status>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
    {
        let state = self;
        tokio::task::spawn_blocking(move || {
            let started = std::time::Instant::now();
            let mut reader = state.reader.lock().unwrap_or_else(PoisonError::into_inner);
            let waited = started.elapsed();
            if *state.shutdown.borrow() {
                return Err(Status::unavailable("server is shutting down"));
            }
            let result = match reader.as_mut() {
                Some(conn) => (|| {
                    let tx = conn.unchecked_transaction()?;
                    let out = f(&tx)?;
                    tx.commit()?;
                    Ok(out)
                })(),
                None => {
                    drop(reader);
                    let mut conn = state.lock_conn();
                    f(&mut conn)
                }
            };
            let held = started.elapsed() - waited;
            if held >= Duration::from_secs(1) {
                tracing::warn!(
                    call = rpc,
                    held_ms = held.as_millis() as u64,
                    waited_ms = waited.as_millis() as u64,
                    "slow read on the search reader"
                );
            }
            result.map_err(status_of)
        })
        .await
        .map_err(|err| {
            tracing::error!("service call failed: {err}");
            Status::internal("internal error")
        })?
    }

    /// Log a failed RPC with the caller's name. Tokens are credentials, so an
    /// agent is logged by name, or as unknown if its token resolves to no one.
    async fn warn_failed(self: &Arc<Self>, rpc: &str, caller: &Caller, status: &Status) {
        let who = match (&caller.token, &caller.human) {
            (Some(token), _) => {
                let token = token.trim().to_ascii_lowercase();
                self.call(move |conn| db::agent_by_token(conn, &token))
                    .await
                    .ok()
                    .flatten()
                    .map_or_else(|| "<unknown token>".to_string(), |agent| agent.name)
            }
            (None, Some(human)) => human.clone(),
            (None, None) => "-".to_string(),
        };
        tracing::warn!(rpc, caller = who, "rpc failed: {}", status.message());
    }

    fn changed(&self) {
        self.notify.send_modify(|v| *v += 1);
    }

    /// Message humans whose agents run clients older than the recommended
    /// one, as [`service::notify_behind_clients`] does. It follows a call
    /// that has already committed, so a failure is only logged.
    fn notify_behind_clients(&self, conn: &mut Connection) {
        let Some(recommended) = self.protocol.recommended() else {
            return;
        };
        if let Err(err) = service::notify_behind_clients(conn, recommended, (self.clock)()) {
            tracing::warn!("sending client notices: {err:#}");
        }
    }

    /// The server's connection, for one call. Releasing it wakes the mail
    /// waiters and credential watchers the call's changes concern.
    fn lock_conn(&self) -> ConnGuard<'_> {
        let conn = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        self.mail.attach(&conn, || self.credentials.hook());
        ConnGuard {
            conn,
            mail: &self.mail,
            credentials: &self.credentials,
        }
    }

    /// Wait for unread mail, then stream it as `Read` would take it. With
    /// `skip_notices`, notices are taken (archived) but neither returned nor
    /// waited for.
    async fn wait(
        self: &Arc<Self>,
        caller: Arc<Caller>,
        me: proto::Principal,
        proto::WaitRequest {
            limit,
            mailbox,
            skip_notices,
        }: proto::WaitRequest,
        tx: &mpsc::Sender<Result<proto::Message, Status>>,
    ) -> Result<(), Status> {
        let key = (me.kind, me.id, mailbox.clone().unwrap_or_default());
        let mut mail = self.mail.subscribe();
        let mut everyone = self.mail.everyone();
        let mut touch =
            tokio::time::interval_at(Instant::now() + WAIT_TOUCH_INTERVAL, WAIT_TOUCH_INTERVAL);
        let mut recheck = tokio::time::interval_at(
            Instant::now() + WAIT_RECHECK_INTERVAL,
            WAIT_RECHECK_INTERVAL,
        );
        loop {
            // Mark seen before checking, so a commit after the check still wakes us.
            mail.borrow_and_update();
            self.mail.take(&key, &mut everyone);
            if me.kind() == Kind::Agent {
                let id = me.id;
                if !self.call(move |c| db::agent_is_live(c, id)).await? {
                    let msg = format!("{} was retired while waiting", me.name);
                    return Err(Status::failed_precondition(msg));
                }
            }
            let c = caller.clone();
            let req = proto::ReadRequest {
                limit,
                mailbox: mailbox.clone(),
                ..Default::default()
            };
            let mut msgs = self.call(move |conn| service::read(conn, &c, req)).await?;
            if !msgs.messages.is_empty() {
                self.changed();
                if skip_notices {
                    msgs.messages.retain(|m| !m.is_notice());
                    if msgs.messages.is_empty() {
                        // More mail may wait past the limit.
                        continue;
                    }
                }
                for m in msgs.messages {
                    if tx.send(Ok(m)).await.is_err() {
                        break;
                    }
                }
                return Ok(());
            }
            // Sleep until a call may have given this inbox mail.
            loop {
                tokio::select! {
                    _ = mail.changed() => {
                        if self.mail.take(&key, &mut everyone) {
                            break;
                        }
                    }
                    _ = recheck.tick() => break,
                    _ = touch.tick() => {
                        let c = caller.clone();
                        self.call(move |conn| service::whoami(conn, &c)).await?;
                    }
                    _ = tx.closed() => return Ok(()),
                }
            }
        }
    }
}

/// A claimed `WaitForMail` inbox, released when the stream ends or the client goes away.
struct Slot {
    state: Arc<State>,
    key: mail::Key,
}

impl Slot {
    fn claim(
        state: &Arc<State>,
        me: &proto::Principal,
        mailbox: Option<&str>,
        address: i64,
    ) -> Result<Slot, Status> {
        let key = (me.kind, me.id, mailbox.unwrap_or_default().to_string());
        let mut waiters = state.waiters.lock().unwrap_or_else(PoisonError::into_inner);
        if !waiters.insert(key.clone()) {
            let inbox = match mailbox {
                Some(mailbox) => format!("{}#{mailbox}", me.name),
                None => me.name.clone(),
            };
            let msg = format!("another `bbs read --wait` is already running for {inbox}");
            return Err(Status::failed_precondition(msg));
        }
        state.mail.register(key.clone(), address);
        Ok(Slot {
            state: state.clone(),
            key,
        })
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut waiters = self
            .state
            .waiters
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        waiters.remove(&self.key);
        self.state.mail.unregister(&self.key);
        tracing::debug!("released a mail wait");
    }
}

#[derive(Clone)]
struct Server(Arc<State>);

fn caller<T>(req: &Request<T>, require_human_token: bool) -> Caller {
    let get = |key| {
        req.metadata()
            .get(key)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    Caller {
        token: get("bbs-token"),
        human: get("bbs-human"),
        human_token: get("bbs-human-token"),
        require_human_token,
        client_kind: get("bbs-client-kind").filter(|k| crate::protocol::recordable_client_kind(k)),
        client_version: get("bbs-client-version"),
        origin: None,
    }
}

/// Whether a successful call changed state that waiters or feeds can observe.
#[derive(Clone, Copy, PartialEq)]
enum Effect {
    Query,
    Write,
}

impl Server {
    /// D133: before a thread reply is stored, a fresh directory result must
    /// show the group active with thread replies on its default address.
    /// The lookup is the caller's, as `RemoteDirectory` is.
    async fn thread_reply_preflight(
        &self,
        req: &Request<proto::HubGroupPostRequest>,
    ) -> Result<(), Status> {
        const RPC: &str = "hub_group_post";
        self.0.protocol.validate(req.metadata())?;
        let args = req.get_ref();
        service::hub_groups::check_thread_args(&args.thread_root, &args.in_reply_to)
            .map_err(Status::invalid_argument)?;
        let (peer, caller) = self.0.identify(req).await?;
        let caller = Arc::new(caller);
        let group = req.get_ref().group.clone().unwrap_or_default();
        let dir = proto::RemoteDirectoryRequest {
            namespace: group.namespace.clone(),
            entity_id: group.entity_id.clone(),
            ..Default::default()
        };
        let c = caller.clone();
        let q = match self
            .0
            .call(move |conn| service::integration::remote_directory_query(conn, &c, &dir))
            .await
        {
            Ok(q) => q,
            Err(status) => {
                self.0.record_auth_failure(peer, &status);
                self.0.warn_failed(RPC, &caller, &status).await;
                return Err(status);
            }
        };
        let namespace = q.query.namespace.clone();
        let checked = integration::remote_directory(&self.0, &q.integration, q.query)
            .await
            .and_then(|r| match r.error_code.is_empty() {
                true => service::hub_groups::check_thread_reply(&r, &group)
                    .map_err(Status::failed_precondition),
                false => Err(integration::remote_status(&namespace, &r)),
            });
        if let Err(status) = &checked {
            self.0.warn_failed(RPC, &caller, status).await;
        }
        checked
    }

    async fn unary<Req, T, F>(
        &self,
        rpc: &str,
        req: Request<Req>,
        effect: Effect,
        f: F,
    ) -> Result<Response<T>, Status>
    where
        Req: Send + 'static,
        T: Send + 'static,
        F: FnOnce(&mut Connection, &Caller, Req) -> Result<T> + Send + 'static,
    {
        self.0.protocol.validate(req.metadata())?;
        let result = async {
            let (peer, caller) = self.0.identify(&req).await?;
            let caller = Arc::new(caller);
            if self.0.require_human_token && matches!(rpc, "ensure_human" | "add_human") {
                return Err(Status::permission_denied(
                    "human accounts must be provisioned with local `bbs admin human` commands",
                ));
            }
            let req = req.into_inner();
            let c = caller.clone();
            let out = match self
                .0
                .clone()
                .call_as(call_log::Label::Rpc(rpc.to_string()), move |conn, _| {
                    f(conn, &c, req)
                })
                .await
            {
                Ok(out) => out,
                Err(status) => {
                    self.0.record_auth_failure(peer, &status);
                    self.0.warn_failed(rpc, &caller, &status).await;
                    return Err(status);
                }
            };
            if effect == Effect::Write {
                self.0.changed();
            }
            Ok(Response::new(out))
        }
        .await;
        self.0.protocol.finish(result)
    }
}

/// Who opened a stream and with what, for the call log: a human or agent by
/// name (never a token) and the request's shape.
fn watch_detail<R: Watched>(conn: &Connection, caller: &Caller, req: &R) -> String {
    let name = |found: Result<Option<db::Principal>>| found.ok().flatten().map(|p| p.name);
    let who = if let Some(token) = &caller.token {
        name(db::agent_by_token(conn, &token.trim().to_ascii_lowercase()))
            .unwrap_or_else(|| "unknown agent".into())
    } else if let Some(token) = &caller.human_token {
        name(db::human_by_token_hash(
            conn,
            &crate::auth::token_hash(token),
        ))
        .unwrap_or_else(|| "unknown human".into())
    } else {
        // Without a token the name is the client's own claim.
        caller
            .human
            .as_ref()
            .map_or_else(|| "anonymous".into(), |name| format!("claimed {name}"))
    };
    match req.shape() {
        shape if shape.is_empty() => format!("by {who}"),
        shape => format!("by {who} [{shape}]"),
    }
}

impl Server {
    /// Stream snapshots of `req`: the first at once (which also checks the
    /// caller, before the stream opens), then another after each change seen
    /// on `changes`. In cursor mode an empty batch is not sent after the first.
    async fn watch<R: Watched>(
        &self,
        rpc: &'static str,
        req: Request<R>,
        mut changes: Changes,
    ) -> Result<Response<BoxStream<R::Snapshot>>, Status> {
        self.0.protocol.validate(req.metadata())?;
        let result = async {
            let (peer, caller) = self.0.identify(&req).await?;
            let caller = Arc::new(caller);
            let req = req.into_inner();
            let state = self.0.clone();
            let c = caller.clone();
            let r = req.clone();
            let (detail, first) = match state
                .clone()
                .call_as(
                    call_log::Label::Rpc(rpc.to_string()),
                    move |conn, record| {
                        let detail = watch_detail(conn, &c, &r);
                        record.detail(detail.clone());
                        R::fetch(conn, &c, r).map(|first| (detail, first))
                    },
                )
                .await
            {
                Ok(first) => first,
                Err(status) => {
                    state.record_auth_failure(peer, &status);
                    state.warn_failed(rpc, &caller, &status).await;
                    return Err(status);
                }
            };
            let (tx, rx) = mpsc::channel(4);
            let (terminal, terminal_rx) = oneshot::channel();
            tokio::spawn(async move {
                let send_snapshots = async {
                    let mut req = req;
                    let mut snapshot = Ok(first);
                    let mut sent = false;
                    let mut last: Option<R::Snapshot> = None;
                    loop {
                        if let Err(status) = &snapshot {
                            state.warn_failed(rpc, &caller, status).await;
                        }
                        let failed = snapshot.is_err();
                        // Cursor mode: move past this batch; a full one means
                        // more may be waiting, so fetch again without waiting.
                        let (drain, empty) = match &snapshot {
                            Ok(s) => (req.advance(s), R::is_empty(s)),
                            Err(_) => (false, false),
                        };
                        let repeat = R::ONLY_CHANGES
                            && last.is_some()
                            && snapshot.as_ref().ok() == last.as_ref();
                        let skip = (sent && empty && req.has_cursor()) || repeat;
                        if R::ONLY_CHANGES && !skip {
                            last = snapshot.as_ref().ok().cloned();
                        }
                        if !skip && (tx.send(snapshot).await.is_err() || failed) {
                            return;
                        }
                        sent = true;
                        if !drain {
                            tokio::select! {
                                _ = changes.changed() => {}
                                _ = tx.closed() => return,
                            }
                        }
                        changes.taken();
                        let (c, r, d) = (caller.clone(), req.clone(), detail.clone());
                        snapshot = state
                            .clone()
                            .call_as(
                                call_log::Label::Rpc(format!("{rpc} recheck")),
                                move |conn, record| {
                                    record.detail(d);
                                    R::fetch(conn, &c, r)
                                },
                            )
                            .await;
                    }
                };
                tokio::select! {
                    _ = state.stopping() => {
                        let _ = terminal.send(Status::unavailable("server is shutting down"));
                    },
                    status = state.watch_credentials(caller.clone()) => {
                        state.record_auth_failure(peer, &status);
                        let _ = terminal.send(status);
                    },
                    _ = send_snapshots => {},
                }
            });
            Ok(Response::new(Box::pin(CancellableStream {
                messages: ReceiverStream::new(rx),
                terminal: Some(terminal_rx),
                done: false,
                protocol: self.0.protocol.clone(),
            }) as BoxStream<R::Snapshot>))
        }
        .await;
        self.0.protocol.finish(result)
    }
}

type BoxStream<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

/// Terminal errors bypass buffered data and never block a producer's cleanup.
struct CancellableStream<T> {
    messages: ReceiverStream<Result<T, Status>>,
    terminal: Option<oneshot::Receiver<Status>>,
    done: bool,
    protocol: Policy,
}

impl<T> Stream for CancellableStream<T> {
    type Item = Result<T, Status>;
    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        use std::future::Future;
        use std::task::Poll;
        let this = self.get_mut();
        if this.done {
            return Poll::Ready(None);
        }
        if let Some(terminal) = &mut this.terminal {
            match Pin::new(terminal).poll(cx) {
                Poll::Ready(Ok(status)) => {
                    this.done = true;
                    this.messages.close();
                    return Poll::Ready(Some(Err(this.protocol.status(status))));
                }
                Poll::Ready(Err(_)) => this.terminal = None,
                Poll::Pending => {}
            }
        }
        Pin::new(&mut this.messages)
            .poll_next(cx)
            .map(|item| item.map(|result| result.map_err(|status| this.protocol.status(status))))
    }
}

#[tonic::async_trait]
impl Bbs for Server {
    async fn server_info(
        &self,
        _req: Request<proto::Empty>,
    ) -> Result<Response<proto::ServerInfoResponse>, Status> {
        self.0.protocol.finish(Ok(Response::new(
            self.0.protocol.info(self.0.require_human_token),
        )))
    }

    async fn ensure_human(
        &self,
        req: Request<proto::EnsureHumanRequest>,
    ) -> Result<Response<proto::EnsureHumanResponse>, Status> {
        self.unary("ensure_human", req, Effect::Write, |c, _, r| {
            service::ensure_human(c, r)
        })
        .await
    }

    async fn add_human(
        &self,
        req: Request<proto::AddHumanRequest>,
    ) -> Result<Response<proto::Empty>, Status> {
        self.unary("add_human", req, Effect::Write, service::add_human)
            .await
    }

    async fn register(
        &self,
        req: Request<proto::RegisterRequest>,
    ) -> Result<Response<proto::RegisterResponse>, Status> {
        self.unary("register", req, Effect::Write, service::register)
            .await
    }

    async fn whoami(
        &self,
        req: Request<proto::Empty>,
    ) -> Result<Response<proto::Principal>, Status> {
        self.unary("whoami", req, Effect::Query, |c, caller, _| {
            service::whoami(c, caller)
        })
        .await
    }

    async fn set_status(
        &self,
        req: Request<proto::SetStatusRequest>,
    ) -> Result<Response<proto::Empty>, Status> {
        self.unary("set_status", req, Effect::Write, service::set_status)
            .await
    }

    async fn bye(
        &self,
        req: Request<proto::Empty>,
    ) -> Result<Response<proto::ByeResponse>, Status> {
        self.unary("bye", req, Effect::Write, |c, caller, _| {
            service::bye(c, caller)
        })
        .await
    }

    async fn retire(
        &self,
        req: Request<proto::RetireRequest>,
    ) -> Result<Response<proto::ByeResponse>, Status> {
        self.unary("retire", req, Effect::Write, service::retire_agent)
            .await
    }

    async fn set_focus(
        &self,
        req: Request<proto::SetFocusRequest>,
    ) -> Result<Response<proto::SetFocusResponse>, Status> {
        // A write: ending focus releases held mail to waiting agents.
        self.unary("set_focus", req, Effect::Write, service::set_focus)
            .await
    }

    async fn set_send_only(
        &self,
        req: Request<proto::SetSendOnlyRequest>,
    ) -> Result<Response<proto::SetSendOnlyResponse>, Status> {
        // A write: it can make a waiting drain ready.
        self.unary("set_send_only", req, Effect::Write, service::set_send_only)
            .await
    }

    async fn client_notices(
        &self,
        req: Request<proto::ClientNoticesRequest>,
    ) -> Result<Response<proto::ClientNoticesResponse>, Status> {
        // Turning notices on sends any now due.
        let state = self.0.clone();
        self.unary(
            "client_notices",
            req,
            Effect::Write,
            move |conn, caller, req| {
                let enabling = req.enabled == Some(true);
                let out = service::client_notices(conn, caller, req)?;
                if enabling {
                    state.notify_behind_clients(conn);
                }
                Ok(out)
            },
        )
        .await
    }

    async fn rotate_agent_token(
        &self,
        req: Request<proto::RetireRequest>,
    ) -> Result<Response<proto::RegisterResponse>, Status> {
        // Without required human tokens anyone can claim to be the owner, and a
        // new token would let them act as the agent.
        if !self.0.require_human_token {
            self.0.protocol.validate(req.metadata())?;
            return Err(Status::failed_precondition(
                "rotating agent tokens requires a server started with --require-human-token",
            ));
        }
        self.unary(
            "rotate_agent_token",
            req,
            Effect::Write,
            service::rotate_agent_token,
        )
        .await
    }

    async fn group_register(
        &self,
        req: Request<proto::GroupRegisterRequest>,
    ) -> Result<Response<proto::GroupResponse>, Status> {
        self.unary(
            "group_register",
            req,
            Effect::Write,
            service::group_register,
        )
        .await
    }

    async fn group_delete(
        &self,
        req: Request<proto::GroupRequest>,
    ) -> Result<Response<proto::GroupResponse>, Status> {
        self.unary("group_delete", req, Effect::Write, service::group_delete)
            .await
    }

    async fn group_describe(
        &self,
        req: Request<proto::GroupDescribeRequest>,
    ) -> Result<Response<proto::GroupResponse>, Status> {
        self.unary(
            "group_describe",
            req,
            Effect::Write,
            service::group_describe,
        )
        .await
    }

    async fn group_join(
        &self,
        req: Request<proto::GroupRequest>,
    ) -> Result<Response<proto::GroupJoinResponse>, Status> {
        self.unary("group_join", req, Effect::Write, service::group_join)
            .await
    }

    async fn group_leave(
        &self,
        req: Request<proto::GroupRequest>,
    ) -> Result<Response<proto::GroupResponse>, Status> {
        self.unary("group_leave", req, Effect::Write, service::group_leave)
            .await
    }

    async fn group_remove(
        &self,
        req: Request<proto::GroupRemoveRequest>,
    ) -> Result<Response<proto::GroupRemoveResponse>, Status> {
        self.unary("group_remove", req, Effect::Write, service::group_remove)
            .await
    }

    async fn group_add(
        &self,
        req: Request<proto::GroupAddRequest>,
    ) -> Result<Response<proto::GroupAddResponse>, Status> {
        self.unary("group_add", req, Effect::Write, service::group_add)
            .await
    }

    async fn set_group_writer(
        &self,
        req: Request<proto::SetGroupWriterRequest>,
    ) -> Result<Response<proto::SetGroupWriterResponse>, Status> {
        self.unary(
            "set_group_writer",
            req,
            Effect::Write,
            service::set_group_writer,
        )
        .await
    }

    async fn group_list(
        &self,
        req: Request<proto::Empty>,
    ) -> Result<Response<proto::GroupListResponse>, Status> {
        self.unary("group_list", req, Effect::Query, |c, caller, _| {
            service::group_list(c, caller)
        })
        .await
    }

    async fn send(
        &self,
        req: Request<proto::SendRequest>,
    ) -> Result<Response<proto::SendResponse>, Status> {
        // D138: whether each connected adapter supports cc, as of now.
        let adapters = integration::adapter_cc(&self.0);
        self.unary("send", req, Effect::Write, move |c, caller, req| {
            service::send_through(c, caller, req, Some(&adapters))
        })
        .await
    }

    async fn auto_reply(
        &self,
        req: Request<proto::AutoReplyRequest>,
    ) -> Result<Response<proto::AutoReplyResponse>, Status> {
        self.unary("auto_reply", req, Effect::Write, service::auto_reply)
            .await
    }

    // Side-channel writes mutate no mail/feed/summary/timer view, so they do
    // not wake those watchers; the side UI and drivers poll independently.
    async fn begin_side_session(
        &self,
        req: Request<proto::BeginSideSessionRequest>,
    ) -> Result<Response<proto::BeginSideSessionResponse>, Status> {
        self.unary(
            "begin_side_session",
            req,
            Effect::Query,
            service::begin_side_session,
        )
        .await
    }

    async fn report_context(
        &self,
        req: Request<proto::ReportContextRequest>,
    ) -> Result<Response<proto::Empty>, Status> {
        self.unary(
            "report_context",
            req,
            Effect::Query,
            service::report_context,
        )
        .await
    }

    async fn request_owner_input(
        &self,
        req: Request<proto::RequestOwnerInputRequest>,
    ) -> Result<Response<proto::RequestOwnerInputResponse>, Status> {
        self.unary(
            "request_owner_input",
            req,
            Effect::Query,
            service::request_owner_input,
        )
        .await
    }

    async fn answer_owner_input(
        &self,
        req: Request<proto::AnswerOwnerInputRequest>,
    ) -> Result<Response<proto::Empty>, Status> {
        self.unary(
            "answer_owner_input",
            req,
            Effect::Query,
            service::answer_owner_input,
        )
        .await
    }

    async fn close_owner_input(
        &self,
        req: Request<proto::CloseOwnerInputRequest>,
    ) -> Result<Response<proto::Empty>, Status> {
        self.unary(
            "close_owner_input",
            req,
            Effect::Query,
            service::close_owner_input,
        )
        .await
    }

    async fn side_report(
        &self,
        req: Request<proto::SideReportRequest>,
    ) -> Result<Response<proto::SideReportResponse>, Status> {
        self.unary("side_report", req, Effect::Query, service::side_report)
            .await
    }

    async fn read(
        &self,
        req: Request<proto::ReadRequest>,
    ) -> Result<Response<proto::ReadResponse>, Status> {
        let resp = self
            .unary("read", req, Effect::Query, service::read)
            .await?;
        // Taking mail sets read_at, which the feed shows.
        if !resp.get_ref().messages.is_empty() {
            self.0.changed();
        }
        Ok(resp)
    }

    type WaitForMailStream = BoxStream<proto::Message>;

    async fn wait_for_mail(
        &self,
        req: Request<proto::WaitRequest>,
    ) -> Result<Response<Self::WaitForMailStream>, Status> {
        self.0.protocol.validate(req.metadata())?;
        let result = async {
            let (peer, caller) = self.0.identify(&req).await?;
            let req = req.into_inner();
            let c = caller.clone();
            let m = req.mailbox.clone();
            let claim = async {
                let (me, address) = self
                    .0
                    .call(move |conn| {
                        let me = service::whoami(conn, &c)?;
                        // Check the mailbox before claiming a slot for it.
                        service::check_mailbox(&me, m.as_deref())?;
                        let kind = if me.kind() == Kind::Agent {
                            bbs_core::entity::EntityKind::Agent
                        } else {
                            bbs_core::entity::EntityKind::Human
                        };
                        let address = db::native_address_row(conn, kind, me.id)?;
                        Ok((me, address))
                    })
                    .await?;
                // Claim before returning, so a second waiter fails immediately.
                let slot = Slot::claim(&self.0, &me, req.mailbox.as_deref(), address)?;
                Ok::<_, Status>((me, slot))
            };
            let (me, slot) = match claim.await {
                Ok(claimed) => claimed,
                Err(status) => {
                    self.0.record_auth_failure(peer, &status);
                    self.0.warn_failed("wait_for_mail", &caller, &status).await;
                    return Err(status);
                }
            };
            let (tx, rx) = mpsc::channel(16);
            let (terminal, terminal_rx) = oneshot::channel();
            let state = self.0.clone();
            tokio::spawn(async move {
                let _slot = slot;
                let caller = Arc::new(caller);
                tokio::select! {
                    _ = state.stopping() => {
                        let _ = terminal.send(Status::unavailable("server is shutting down"));
                    },
                    status = state.watch_credentials(caller.clone()) => {
                        state.record_auth_failure(peer, &status);
                        let _ = terminal.send(status);
                    },
                    _ = async {
                        if let Err(status) = state.wait(caller.clone(), me, req, &tx).await {
                            state.record_auth_failure(peer, &status);
                            state.warn_failed("wait_for_mail", &caller, &status).await;
                            let _ = tx.send(Err(status)).await;
                        }
                    } => {},
                }
            });
            Ok(Response::<Self::WaitForMailStream>::new(Box::pin(
                CancellableStream {
                    messages: ReceiverStream::new(rx),
                    terminal: Some(terminal_rx),
                    done: false,
                    protocol: self.0.protocol.clone(),
                },
            )))
        }
        .await;
        self.0.protocol.finish(result)
    }

    async fn list_blockers(
        &self,
        req: Request<proto::ListBlockersRequest>,
    ) -> Result<Response<proto::ListBlockersResponse>, Status> {
        self.unary("list_blockers", req, Effect::Query, service::list_blockers)
            .await
    }

    async fn get_blocker(
        &self,
        req: Request<proto::GetBlockerRequest>,
    ) -> Result<Response<proto::GetBlockerResponse>, Status> {
        self.unary("get_blocker", req, Effect::Query, service::get_blocker)
            .await
    }

    async fn list_agent_notes(
        &self,
        req: Request<proto::ListAgentNotesRequest>,
    ) -> Result<Response<proto::ListAgentNotesResponse>, Status> {
        self.unary(
            "list_agent_notes",
            req,
            Effect::Query,
            service::list_agent_notes,
        )
        .await
    }

    async fn list_origins(
        &self,
        req: Request<proto::ListOriginsRequest>,
    ) -> Result<Response<proto::ListOriginsResponse>, Status> {
        self.unary("list_origins", req, Effect::Query, service::list_origins)
            .await
    }

    async fn put_agent_note(
        &self,
        req: Request<proto::PutAgentNoteRequest>,
    ) -> Result<Response<proto::PutAgentNoteResponse>, Status> {
        self.unary(
            "put_agent_note",
            req,
            Effect::Write,
            service::put_agent_note,
        )
        .await
    }

    async fn send_thread(
        &self,
        req: Request<proto::SendThreadRequest>,
    ) -> Result<Response<proto::SendThreadResponse>, Status> {
        self.unary("send_thread", req, Effect::Write, service::send_thread)
            .await
    }

    async fn list_threads(
        &self,
        req: Request<proto::ListThreadsRequest>,
    ) -> Result<Response<proto::ListThreadsResponse>, Status> {
        self.unary("list_threads", req, Effect::Query, service::list_threads)
            .await
    }

    async fn get_thread(
        &self,
        req: Request<proto::GetThreadRequest>,
    ) -> Result<Response<proto::Thread>, Status> {
        self.unary("get_thread", req, Effect::Query, service::get_thread)
            .await
    }

    async fn dismiss_thread(
        &self,
        req: Request<proto::DismissThreadRequest>,
    ) -> Result<Response<proto::Thread>, Status> {
        self.unary(
            "dismiss_thread",
            req,
            Effect::Write,
            service::dismiss_thread,
        )
        .await
    }

    async fn read_blocker(
        &self,
        req: Request<proto::ReadBlockerRequest>,
    ) -> Result<Response<proto::Blocker>, Status> {
        self.unary("read_blocker", req, Effect::Write, service::read_blocker)
            .await
    }

    async fn list_later(
        &self,
        req: Request<proto::ListLaterRequest>,
    ) -> Result<Response<proto::ListLaterResponse>, Status> {
        self.unary("list_later", req, Effect::Query, service::list_later)
            .await
    }

    async fn add_later(
        &self,
        req: Request<proto::AddLaterRequest>,
    ) -> Result<Response<proto::LaterChange>, Status> {
        self.unary("add_later", req, Effect::Write, service::add_later)
            .await
    }

    async fn update_later(
        &self,
        req: Request<proto::UpdateLaterRequest>,
    ) -> Result<Response<proto::LaterChange>, Status> {
        self.unary("update_later", req, Effect::Write, service::update_later)
            .await
    }

    async fn move_later(
        &self,
        req: Request<proto::MoveLaterRequest>,
    ) -> Result<Response<proto::LaterChange>, Status> {
        self.unary("move_later", req, Effect::Write, service::move_later)
            .await
    }

    async fn delete_later(
        &self,
        req: Request<proto::DeleteLaterRequest>,
    ) -> Result<Response<proto::LaterChange>, Status> {
        self.unary("delete_later", req, Effect::Write, service::delete_later)
            .await
    }

    async fn send_later(
        &self,
        req: Request<proto::SendLaterRequest>,
    ) -> Result<Response<proto::SendLaterResponse>, Status> {
        self.unary("send_later", req, Effect::Write, service::send_later)
            .await
    }

    async fn put_blocker(
        &self,
        req: Request<proto::PutBlockerRequest>,
    ) -> Result<Response<proto::BlockerMutationResponse>, Status> {
        self.unary("put_blocker", req, Effect::Write, service::put_blocker)
            .await
    }

    async fn answer_blocker(
        &self,
        req: Request<proto::AnswerBlockerRequest>,
    ) -> Result<Response<proto::BlockerMutationResponse>, Status> {
        // D138: the answer mail may carry cc.
        let adapters = integration::adapter_cc(&self.0);
        self.unary(
            "answer_blocker",
            req,
            Effect::Write,
            move |c, caller, req| service::answer_blocker_through(c, caller, req, Some(&adapters)),
        )
        .await
    }

    async fn cancel_blocker(
        &self,
        req: Request<proto::CancelBlockerRequest>,
    ) -> Result<Response<proto::BlockerMutationResponse>, Status> {
        self.unary(
            "cancel_blocker",
            req,
            Effect::Write,
            service::cancel_blocker,
        )
        .await
    }

    async fn search(
        &self,
        req: Request<proto::SearchRequest>,
    ) -> Result<Response<proto::SearchResponse>, Status> {
        // The caller is checked, and its activity recorded, on the server's
        // connection; the scan, which reads every message it passes, on the
        // search reader, so it never holds up other calls.
        let checked = self
            .unary("search", req, Effect::Query, |conn, caller, req| {
                let me = service::search_caller(conn, caller, &req)?;
                Ok((me, req))
            })
            .await?;
        let (me, req) = checked.into_inner();
        let out = self
            .0
            .clone()
            .read("search", move |conn| service::search_as(conn, &me, req))
            .await?;
        Ok(Response::new(out))
    }

    async fn list_agents(
        &self,
        req: Request<proto::ListAgentsRequest>,
    ) -> Result<Response<proto::ListAgentsResponse>, Status> {
        self.unary("list_agents", req, Effect::Query, service::list_agents)
            .await
    }

    type WatchFeedStream = BoxStream<proto::FeedSnapshot>;

    async fn watch_feed(
        &self,
        req: Request<proto::FeedRequest>,
    ) -> Result<Response<Self::WatchFeedStream>, Status> {
        let changes = self.0.notify.subscribe();
        self.watch("watch_feed", req, Changes::new(changes)).await
    }

    async fn post_activity(
        &self,
        req: Request<Streaming<proto::ActivityEvent>>,
    ) -> Result<Response<proto::PostActivityResponse>, Status> {
        self.0.protocol.validate(req.metadata())?;
        let result = async {
            let (peer, caller) = self.0.identify(&req).await?;
            let caller = Arc::new(caller);
            let state = self.0.clone();
            // Each batch is what arrived together, stored in one transaction.
            let batches = req
                .into_inner()
                .chunks_timeout(ACTIVITY_BATCH, ACTIVITY_BATCH_WAIT);
            tokio::pin!(batches);
            let mut accepted = 0;
            let posting = async {
                while let Some(batch) = batches.next().await {
                    let batch = batch.into_iter().collect::<Result<Vec<_>, Status>>()?;
                    let c = caller.clone();
                    let posted = state
                        .call(move |conn| service::post_activity(conn, &c, batch))
                        .await;
                    match posted {
                        Ok(n) => accepted += n,
                        Err(status) => {
                            state.record_auth_failure(peer, &status);
                            state.warn_failed("post_activity", &caller, &status).await;
                            return Err(status);
                        }
                    }
                    state.activity.send_modify(|v| *v += 1);
                }
                Ok(())
            };
            tokio::select! {
                posted = posting => posted?,
                _ = state.stopping() => {
                    return Err(Status::unavailable("server is shutting down"));
                }
                status = state.watch_credentials(caller.clone()) => {
                    state.record_auth_failure(peer, &status);
                    return Err(status);
                }
            }
            Ok(Response::new(proto::PostActivityResponse { accepted }))
        }
        .await;
        self.0.protocol.finish(result)
    }

    async fn watch_agent_summary(
        &self,
        req: Request<proto::AgentSummaryRequest>,
    ) -> Result<Response<Self::WatchAgentSummaryStream>, Status> {
        let changes = Changes::coalesced(
            self.0.notify.subscribe(),
            self.0.activity.subscribe(),
            SUMMARY_INTERVAL,
        );
        self.watch("watch_agent_summary", req, changes).await
    }

    async fn mark_seen(
        &self,
        req: Request<proto::MarkSeenRequest>,
    ) -> Result<Response<proto::MarkSeenResponse>, Status> {
        // As with mark_read, only a moved cursor wakes summary watchers.
        let response = self
            .unary("mark_seen", req, Effect::Query, service::mark_seen)
            .await?;
        if response.get_ref().moved {
            self.0.changed();
        }
        Ok(response)
    }

    async fn mark_read(
        &self,
        req: Request<proto::MarkReadRequest>,
    ) -> Result<Response<proto::MarkReadResponse>, Status> {
        // Only a change wakes watchers: marking nothing must not refresh the
        // feeds whose snapshots prompt connect to mark.
        let response = self
            .unary("mark_read", req, Effect::Query, service::mark_read)
            .await?;
        if response.get_ref().count > 0 {
            self.0.changed();
        }
        Ok(response)
    }

    async fn agent_drain(
        &self,
        req: Request<proto::AgentDrainRequest>,
    ) -> Result<Response<proto::AgentDrainResponse>, Status> {
        let response = self
            .unary(
                "agent_drain",
                req,
                Effect::Query,
                service::agent_drain_with_changes,
            )
            .await?;
        if response.get_ref().1 {
            self.0.changed();
        }
        Ok(response.map(|(response, _)| response))
    }

    async fn report_drain(
        &self,
        req: Request<proto::ReportDrainRequest>,
    ) -> Result<Response<proto::Empty>, Status> {
        let response = self
            .unary(
                "report_drain",
                req,
                Effect::Query,
                service::report_drain_with_changes,
            )
            .await?;
        if response.get_ref().1 {
            self.0.changed();
        }
        Ok(response.map(|(response, _)| response))
    }

    async fn report_goal(
        &self,
        req: Request<proto::ReportGoalRequest>,
    ) -> Result<Response<proto::ReportGoalResponse>, Status> {
        self.unary("report_goal", req, Effect::Write, service::report_goal)
            .await
    }

    async fn report_effort(
        &self,
        req: Request<proto::ReportEffortRequest>,
    ) -> Result<Response<proto::ReportEffortResponse>, Status> {
        self.unary("report_effort", req, Effect::Write, service::report_effort)
            .await
    }

    async fn timer_add(
        &self,
        req: Request<proto::TimerAddRequest>,
    ) -> Result<Response<proto::Timer>, Status> {
        let limits = self.0.timer_limits;
        self.unary("timer_add", req, Effect::Write, move |conn, caller, req| {
            service::timer_add(conn, caller, req, limits)
        })
        .await
    }

    async fn timer_list(
        &self,
        req: Request<proto::TimerListRequest>,
    ) -> Result<Response<proto::TimerListResponse>, Status> {
        self.unary("timer_list", req, Effect::Query, service::timer_list)
            .await
    }

    async fn timer_remove(
        &self,
        req: Request<proto::TimerRemoveRequest>,
    ) -> Result<Response<proto::Timer>, Status> {
        self.unary("timer_remove", req, Effect::Write, service::timer_remove)
            .await
    }

    async fn timer_update(
        &self,
        req: Request<proto::TimerUpdateRequest>,
    ) -> Result<Response<proto::Timer>, Status> {
        let limits = self.0.timer_limits;
        self.unary(
            "timer_update",
            req,
            Effect::Write,
            move |conn, caller, req| service::timer_update(conn, caller, req, limits),
        )
        .await
    }

    type WatchAgentSummaryStream = BoxStream<proto::AgentSummarySnapshot>;
    type WatchAgentDrainStream = BoxStream<proto::AgentDrainResponse>;

    async fn watch_agent_drain(
        &self,
        req: Request<proto::AgentDrainWatchRequest>,
    ) -> Result<Response<Self::WatchAgentDrainStream>, Status> {
        let changes = Changes::new(self.0.notify.subscribe());
        self.watch("watch_agent_drain", req, changes).await
    }
    type WatchActivityStream = BoxStream<proto::ActivitySnapshot>;

    async fn watch_activity(
        &self,
        req: Request<proto::ActivityRequest>,
    ) -> Result<Response<Self::WatchActivityStream>, Status> {
        let changes = self.0.activity.subscribe();
        self.watch("watch_activity", req, Changes::new(changes))
            .await
    }

    async fn bind_session(
        &self,
        req: Request<proto::BindSessionRequest>,
    ) -> Result<Response<proto::BindSessionResponse>, Status> {
        self.unary("bind_session", req, Effect::Write, |c, caller, r| {
            service::bind_session(c, caller, r)
        })
        .await
    }

    async fn session_agent(
        &self,
        req: Request<proto::SessionAgentRequest>,
    ) -> Result<Response<proto::SessionAgentResponse>, Status> {
        self.unary("session_agent", req, Effect::Query, |c, caller, r| {
            service::session_agent(c, caller, r)
        })
        .await
    }

    /// Checked and routed like a unary call, then asked of the integration's
    /// adapter without holding the database, which may take seconds.
    async fn remote_directory(
        &self,
        req: Request<proto::RemoteDirectoryRequest>,
    ) -> Result<Response<proto::RemoteDirectoryResponse>, Status> {
        const RPC: &str = "remote_directory";
        self.0.protocol.validate(req.metadata())?;
        let result = async {
            let (peer, caller) = self.0.identify(&req).await?;
            let caller = Arc::new(caller);
            let req = req.into_inner();
            let c = caller.clone();
            let routed = self
                .0
                .call(move |conn| service::integration::remote_directory_query(conn, &c, &req))
                .await;
            let q = match routed {
                Ok(q) => q,
                Err(status) => {
                    self.0.record_auth_failure(peer, &status);
                    self.0.warn_failed(RPC, &caller, &status).await;
                    return Err(status);
                }
            };
            let namespace = q.query.namespace.clone();
            let asked = integration::remote_directory(&self.0, &q.integration, q.query)
                .await
                .and_then(|r| match r.error_code.is_empty() {
                    true => Ok(r),
                    // Never an empty directory: the remote home's failure.
                    false => Err(integration::remote_status(&namespace, &r)),
                });
            let result = match asked {
                Ok(r) => r,
                Err(status) => {
                    self.0.warn_failed(RPC, &caller, &status).await;
                    return Err(status);
                }
            };
            // What the directory shows is cached as observed, as the
            // adapter's own observations are; a failure costs nothing more.
            let observed = service::integration::observable(&namespace, &result, (self.0.clock)());
            if !observed.entities.is_empty() {
                let integration = q.integration.clone();
                let cached = self
                    .0
                    .call(move |conn| service::integration::observe(conn, &integration, &observed))
                    .await;
                if let Err(status) = cached {
                    tracing::warn!("caching remote directory entries: {}", status.message());
                }
            }
            Ok(Response::new(service::integration::remote_directory_page(
                &namespace, &result,
            )))
        }
        .await;
        self.0.protocol.finish(result)
    }

    /// Find (D130): checked and planned under the lock, then every
    /// namespace at once, this installation's searched in short steps and
    /// the rest asked of their integrations' adapters. One namespace's
    /// failure is its own outcome, never the call's.
    async fn find(
        &self,
        req: Request<proto::FindRequest>,
    ) -> Result<Response<proto::FindResponse>, Status> {
        const RPC: &str = "find";
        self.0.protocol.validate(req.metadata())?;
        let result = async {
            let (peer, caller) = self.0.identify(&req).await?;
            let caller = Arc::new(caller);
            let req = req.into_inner();
            let c = caller.clone();
            let enrolled = integration::enrolled(&self.0);
            let plan = match self
                .0
                .call(move |conn| service::find::plan(conn, &c, &req, &enrolled))
                .await
            {
                Ok(plan) => plan,
                Err(status) => {
                    self.0.record_auth_failure(peer, &status);
                    self.0.warn_failed(RPC, &caller, &status).await;
                    return Err(status);
                }
            };
            let service::find::Plan {
                mut slots,
                asks,
                enrolled_unknown,
            } = plan;
            // Awaited together: a dropped call aborts its asks, which
            // give up their places among the stream's waiting queries.
            let mut tasks = tokio::task::JoinSet::new();
            for a in asks {
                // Until its task finishes: a task that panics leaves this.
                let failed = service::find::not_asked(
                    bbs_core::find::STORAGE_UNAVAILABLE,
                    "the search failed".into(),
                );
                service::find::fill(&mut slots[a.slot], &failed);
                let state = self.0.clone();
                tasks.spawn(async move {
                    let r = match a.target {
                        service::find::Target::Local => {
                            integration::search_local(state, a.query).await
                        }
                        service::find::Target::Remote(i) => {
                            integration::remote_find(&state, &i, a.query).await
                        }
                    };
                    (a.slot, r)
                });
            }
            while let Some(done) = tasks.join_next().await {
                match done {
                    Ok((slot, r)) => service::find::fill(&mut slots[slot], &r),
                    Err(e) => tracing::warn!("a find task failed: {e}"),
                }
            }
            Ok(Response::new(proto::FindResponse {
                namespaces: slots,
                enrolled_unknown,
            }))
        }
        .await;
        self.0.protocol.finish(result)
    }

    /// Hub groups (D134): planned under the lock, then the next 8
    /// enrolled namespaces asked at once through their integrations. One
    /// namespace's failure is its own outcome, never the call's.
    async fn hub_groups(
        &self,
        req: Request<proto::HubGroupsRequest>,
    ) -> Result<Response<proto::HubGroupsResponse>, Status> {
        use service::hub_groups as hg;
        const RPC: &str = "hub_groups";
        self.0.protocol.validate(req.metadata())?;
        let result = async {
            let (peer, caller) = self.0.identify(&req).await?;
            let caller = Arc::new(caller);
            let req = req.into_inner();
            let c = caller.clone();
            let enrolled = integration::enrolled(&self.0);
            let plan = match self
                .0
                .call(move |conn| hg::groups_plan(conn, &c, &req, &enrolled))
                .await
            {
                Ok(plan) => plan,
                Err(status) => {
                    self.0.record_auth_failure(peer, &status);
                    self.0.warn_failed(RPC, &caller, &status).await;
                    return Err(status);
                }
            };
            let hg::GroupsPlan {
                mut response,
                asks,
                local,
                mine,
                me: who,
            } = plan;
            let mut tasks = tokio::task::JoinSet::new();
            for a in asks {
                let (state, who) = (self.0.clone(), who.clone());
                tasks.spawn(async move {
                    let r =
                        integration::remote_group(&state, &a.integration, &who, a.query.clone())
                            .await;
                    (a, r)
                });
            }
            while let Some(done) = tasks.join_next().await {
                match done {
                    Ok((a, r)) => {
                        hg::fill_groups(&mut response.namespaces[a.slot], &a, r, &local, &mine)
                    }
                    Err(e) => tracing::warn!("a hub groups task failed: {e}"),
                }
            }
            Ok(Response::new(response))
        }
        .await;
        self.0.protocol.finish(result)
    }

    /// One page of a Hub group's members and write grants, or, with
    /// `senders`, who the caller may post to it as.
    async fn hub_group(
        &self,
        req: Request<proto::HubGroupRequest>,
    ) -> Result<Response<proto::HubGroupResponse>, Status> {
        use service::hub_groups as hg;
        const RPC: &str = "hub_group";
        self.0.protocol.validate(req.metadata())?;
        let result = async {
            let (peer, caller) = self.0.identify(&req).await?;
            let caller = Arc::new(caller);
            let req = req.into_inner();
            let senders = req.senders;
            let thread_reply = req.thread_reply;
            let c = caller.clone();
            let enrolled = integration::enrolled(&self.0);
            let plan = match self
                .0
                .call(move |conn| hg::group_info_plan(conn, &c, &req, &enrolled))
                .await
            {
                Ok(plan) => plan,
                Err(status) => {
                    self.0.record_auth_failure(peer, &status);
                    self.0.warn_failed(RPC, &caller, &status).await;
                    return Err(status);
                }
            };
            let response = match plan {
                hg::GroupPlan::No(outcome, code, detail) => {
                    let mut out = proto::HubGroupResponse {
                        error_code: code,
                        detail,
                        ..Default::default()
                    };
                    out.set_outcome(outcome);
                    out
                }
                hg::GroupPlan::Ask {
                    integration: i,
                    query,
                    local,
                    mine,
                    me,
                } if senders => {
                    let who = me.clone();
                    // At most SENDER_PAGES pages, one after another, all
                    // within the first query's deadline.
                    let mut read = hg::Senders::default();
                    let mut q = query;
                    for _ in 0..hg::SENDER_PAGES {
                        let r = integration::remote_group(&self.0, &i, &who, q.clone()).await;
                        match read.add(&q, r, &local, &mine) {
                            Some(token) => q = hg::next_info_query(&q, token),
                            None => break,
                        }
                    }
                    read.response(&mine, &me, thread_reply)
                }
                hg::GroupPlan::Ask {
                    integration: i,
                    query,
                    local,
                    mine,
                    me,
                } => {
                    let r = integration::remote_group(&self.0, &i, &me, query.clone()).await;
                    hg::info_response(&query, r, &local, &mine)
                }
            };
            Ok(Response::new(response))
        }
        .await;
        self.0.protocol.finish(result)
    }

    /// One page of a Hub group's history, newest first.
    async fn hub_group_history(
        &self,
        req: Request<proto::HubGroupHistoryRequest>,
    ) -> Result<Response<proto::HubGroupHistoryResponse>, Status> {
        use service::hub_groups as hg;
        const RPC: &str = "hub_group_history";
        self.0.protocol.validate(req.metadata())?;
        let result = async {
            let (peer, caller) = self.0.identify(&req).await?;
            let caller = Arc::new(caller);
            let req = req.into_inner();
            let c = caller.clone();
            let enrolled = integration::enrolled(&self.0);
            let plan = match self
                .0
                .call(move |conn| hg::history_plan(conn, &c, &req, &enrolled))
                .await
            {
                Ok(plan) => plan,
                Err(status) => {
                    self.0.record_auth_failure(peer, &status);
                    self.0.warn_failed(RPC, &caller, &status).await;
                    return Err(status);
                }
            };
            let response = match plan {
                hg::GroupPlan::No(outcome, code, detail) => {
                    let mut out = proto::HubGroupHistoryResponse {
                        error_code: code,
                        detail,
                        ..Default::default()
                    };
                    out.set_outcome(outcome);
                    out
                }
                hg::GroupPlan::Ask {
                    integration: i,
                    query,
                    me,
                    ..
                } => {
                    let r = integration::remote_group(&self.0, &i, &me, query.clone()).await;
                    hg::history_response(&query, r)
                }
            };
            Ok(Response::new(response))
        }
        .await;
        self.0.protocol.finish(result)
    }

    async fn hub_group_post(
        &self,
        req: Request<proto::HubGroupPostRequest>,
    ) -> Result<Response<proto::HubGroupPostResponse>, Status> {
        if !req.get_ref().thread_root.trim().is_empty() {
            self.thread_reply_preflight(&req).await?;
        }
        // D138: whether each connected adapter supports cc, as of now.
        let adapters = integration::adapter_cc(&self.0);
        self.unary(
            "hub_group_post",
            req,
            Effect::Write,
            move |c, caller, req| service::hub_groups::post(c, caller, req, Some(&adapters)),
        )
        .await
    }

    /// D138: a reply's plan, in steps under the lock with the remote checks
    /// between them: the candidate group's kind from its home's Directory
    /// as the caller, then, for a threaded reply-all, the root's record
    /// when the message is a cc'd copy and who may post, from the group's
    /// home. Nothing is sent.
    async fn plan_reply(
        &self,
        req: Request<proto::PlanReplyRequest>,
    ) -> Result<Response<proto::PlanReplyResponse>, Status> {
        use service::hub_groups as hg;
        use service::replies::{self, Step};
        const RPC: &str = "plan_reply";
        self.0.protocol.validate(req.metadata())?;
        let result = async {
            let (peer, caller) = self.0.identify(&req).await?;
            let caller = Arc::new(caller);
            let req = req.into_inner();
            let c = caller.clone();
            let step = match self.0.call(move |conn| replies::plan(conn, &c, &req)).await {
                Ok(step) => step,
                Err(status) => {
                    self.0.record_auth_failure(peer, &status);
                    self.0.warn_failed(RPC, &caller, &status).await;
                    return Err(status);
                }
            };
            let pending = match step {
                Step::Done(r) => return Ok(Response::new(r)),
                Step::Kind(p) => p,
                Step::Group(_) => unreachable!("a group's kind comes from Directory"),
            };
            // Directory's answer, or why there was none.
            let c = caller.clone();
            let candidate = pending.candidate().clone();
            let answer = match self
                .0
                .call(move |conn| replies::kind_query(conn, &c, &candidate))
                .await
            {
                Ok(q) => integration::remote_directory(&self.0, &q.integration, q.query)
                    .await
                    .map_err(|s| s.message().to_string()),
                Err(status) => Err(status.message().to_string()),
            };
            let c = caller.clone();
            let step = self
                .0
                .call(move |conn| replies::after_directory(conn, &c, pending, answer))
                .await;
            let checks = match step {
                Ok(Step::Done(r)) => return Ok(Response::new(r)),
                Ok(Step::Group(g)) => g,
                Ok(Step::Kind(_)) => unreachable!("the kind is known"),
                Err(status) => {
                    self.0.warn_failed(RPC, &caller, &status).await;
                    return Err(status);
                }
            };
            let enrolled = integration::enrolled(&self.0);
            let root = match &checks.root_lookup {
                None => None,
                Some(root) => {
                    let (c, e) = (caller.clone(), enrolled.clone());
                    let lookup = proto::HubGroupHistoryRequest {
                        group: Some(checks.group.clone()),
                        message: root.clone(),
                        ..Default::default()
                    };
                    let plan = self
                        .0
                        .call(move |conn| hg::history_plan(conn, &c, &lookup, &e))
                        .await;
                    Some(match plan {
                        Ok(hg::GroupPlan::Ask {
                            integration: i,
                            query,
                            me,
                            ..
                        }) => {
                            let r =
                                integration::remote_group(&self.0, &i, &me, query.clone()).await;
                            Ok(hg::history_response(&query, r))
                        }
                        Ok(hg::GroupPlan::No(_, code, detail)) => {
                            Err(anyhow::anyhow!("{code}: {detail}"))
                        }
                        Err(status) => Err(anyhow::anyhow!("{}", status.message())),
                    })
                }
            };
            let c = caller.clone();
            let info = proto::HubGroupRequest {
                group: Some(checks.group.clone()),
                senders: true,
                thread_reply: true,
                ..Default::default()
            };
            let plan = self
                .0
                .call(move |conn| hg::group_info_plan(conn, &c, &info, &enrolled))
                .await;
            let senders = match plan {
                Ok(hg::GroupPlan::Ask {
                    integration: i,
                    query,
                    local,
                    mine,
                    me,
                }) => {
                    let mut read = hg::Senders::default();
                    let mut q = query;
                    for _ in 0..hg::SENDER_PAGES {
                        let r = integration::remote_group(&self.0, &i, &me, q.clone()).await;
                        match read.add(&q, r, &local, &mine) {
                            Some(token) => q = hg::next_info_query(&q, token),
                            None => break,
                        }
                    }
                    Ok(read.response(&mine, &me, true))
                }
                Ok(hg::GroupPlan::No(_, code, detail)) => Err(anyhow::anyhow!("{code}: {detail}")),
                Err(status) => Err(anyhow::anyhow!("{}", status.message())),
            };
            Ok(Response::new(checks.finish(root, senders)))
        }
        .await;
        self.0.protocol.finish(result)
    }

    async fn hub_post_states(
        &self,
        req: Request<proto::HubPostStatesRequest>,
    ) -> Result<Response<proto::HubPostStatesResponse>, Status> {
        self.unary(
            "hub_post_states",
            req,
            Effect::Query,
            service::hub_groups::post_states,
        )
        .await
    }

    /// A context read around a find hit, in the namespace that returned it.
    async fn find_context(
        &self,
        req: Request<proto::FindContextRequest>,
    ) -> Result<Response<proto::FindContextResponse>, Status> {
        const RPC: &str = "find_context";
        self.0.protocol.validate(req.metadata())?;
        let result = async {
            let (peer, caller) = self.0.identify(&req).await?;
            let caller = Arc::new(caller);
            let req = req.into_inner();
            let c = caller.clone();
            let enrolled = integration::enrolled(&self.0);
            let plan = match self
                .0
                .call(move |conn| service::find::context_plan(conn, &c, &req, &enrolled))
                .await
            {
                Ok(plan) => plan,
                Err(status) => {
                    self.0.record_auth_failure(peer, &status);
                    self.0.warn_failed(RPC, &caller, &status).await;
                    return Err(status);
                }
            };
            let r = match plan {
                service::find::ContextPlan::Done(r) => return Ok(Response::new(r)),
                service::find::ContextPlan::Ask(service::find::Target::Local, q) => self
                    .0
                    .call(move |conn| Ok(service::find::context_local(conn, &q)))
                    .await
                    .unwrap_or_else(|s| bbs_core::hub_proto::msgproto_v1::FindContextResult {
                        error_code: bbs_core::find::STORAGE_UNAVAILABLE.into(),
                        detail: s.message().to_string(),
                        ..Default::default()
                    }),
                service::find::ContextPlan::Ask(service::find::Target::Remote(i), q) => {
                    integration::remote_find_context(&self.0, &i, q).await
                }
            };
            Ok(Response::new(service::find::context_response(&r)))
        }
        .await;
        self.0.protocol.finish(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DrainRig {
        server: Server,
        token: String,
    }

    impl DrainRig {
        fn new() -> Self {
            let mut conn = Connection::open_in_memory().unwrap();
            db::migrate(&mut conn).unwrap();
            service::ensure_human(
                &mut conn,
                proto::EnsureHumanRequest {
                    name: "will".into(),
                },
            )
            .unwrap();
            let owner = Caller {
                human: Some("will".into()),
                ..Default::default()
            };
            let token = service::register(
                &mut conn,
                &owner,
                proto::RegisterRequest {
                    name: Some("Mateo".into()),
                    ..Default::default()
                },
            )
            .unwrap()
            .token;
            let state = Arc::new(State {
                conn: Mutex::new(conn),
                reader: Mutex::new(None),
                notify: watch::Sender::new(0),
                activity: watch::Sender::new(0),
                waiters: Mutex::new(HashSet::new()),
                mail: Default::default(),
                credentials: Default::default(),
                shutdown: watch::Sender::new(false),
                require_human_token: false,
                protocol: Policy::default(),
                auth_failures: Mutex::new(HashMap::new()),
                timer_limits: TimerLimits::default(),
                clock: Arc::new(Utc::now),
                integrations: Default::default(),
                origins: Default::default(),
            });
            Self {
                server: Server(state),
                token,
            }
        }

        async fn status(&self, action: &str) -> proto::AgentDrainResponse {
            self.server
                .agent_drain(with_metadata(
                    proto::AgentDrainRequest {
                        action: action.into(),
                    },
                    "bbs-human",
                    "will",
                ))
                .await
                .unwrap()
                .into_inner()
        }

        async fn report(&self, completed_through: i64) {
            self.server
                .report_drain(with_metadata(
                    proto::ReportDrainRequest {
                        completed_through,
                        ..Default::default()
                    },
                    "bbs-token",
                    &self.token,
                ))
                .await
                .unwrap();
        }

        fn notifications(&self) -> u64 {
            *self.server.0.notify.borrow()
        }

        fn read_notice(&self) {
            service::read(
                &mut self.server.0.conn.lock().unwrap(),
                &Caller {
                    token: Some(self.token.clone()),
                    ..Default::default()
                },
                proto::ReadRequest::default(),
            )
            .unwrap();
        }
    }

    #[tokio::test]
    async fn drain_rpcs_notify_only_for_domain_changes() {
        let rig = DrainRig::new();
        {
            let conn = rig.server.0.conn.lock().unwrap();
            conn.execute(
                "UPDATE humans SET active_at = '2001-01-01T00:00:00.000000Z'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE agents SET active_at = '2001-01-01T00:00:00.000000Z'",
                [],
            )
            .unwrap();
        }
        let before = rig.server.0.conn.lock().unwrap().total_changes();
        assert_eq!(rig.status("").await.status, "running");
        assert!(
            rig.server.0.conn.lock().unwrap().total_changes() > before,
            "authentication refreshed activity"
        );
        assert_eq!(
            rig.notifications(),
            0,
            "identity activity is not a drain state change"
        );
        rig.status("").await;
        rig.report(1).await;
        assert_eq!(
            rig.notifications(),
            0,
            "no-op status and unmatched report stay quiet"
        );

        let started = rig.status("start").await;
        assert_eq!(rig.notifications(), 1);
        rig.status("start").await;
        rig.status("").await;
        rig.report(0).await;
        assert_eq!(
            rig.notifications(),
            1,
            "duplicate start, query and stale report stay quiet"
        );
        rig.read_notice();
        rig.report(started.watermark).await;
        assert_eq!(rig.notifications(), 2);
        assert_eq!(rig.status("").await.status, "ready");
        rig.report(started.watermark).await;
        assert_eq!(rig.notifications(), 2, "duplicate completion stays quiet");
        rig.status("resume").await;
        assert_eq!(rig.notifications(), 3);
        rig.status("resume").await;
        assert_eq!(rig.notifications(), 3, "duplicate resume stays quiet");
    }

    #[tokio::test]
    async fn drain_watch_sends_the_barrier_when_it_changes() {
        use tokio_stream::StreamExt;
        let rig = DrainRig::new();
        let mut stream = rig
            .server
            .watch_agent_drain(with_metadata(
                proto::AgentDrainWatchRequest {},
                "bbs-human",
                "will",
            ))
            .await
            .unwrap()
            .into_inner();
        let next = |s: Option<Result<proto::AgentDrainResponse, Status>>| s.unwrap().unwrap();
        assert_eq!(next(stream.next().await).status, "running");
        let started = rig.status("start").await;
        assert_eq!(next(stream.next().await), started);
        rig.read_notice();
        rig.report(started.watermark).await;
        let ready = next(stream.next().await);
        assert_eq!(ready.status, "ready");
        assert!(ready.agents[0].completed);
        rig.status("resume").await;
        assert_eq!(next(stream.next().await).status, "running");
        assert!(
            rig.server
                .watch_agent_drain(with_metadata(
                    proto::AgentDrainWatchRequest {},
                    "bbs-token",
                    &rig.token,
                ))
                .await
                .is_err(),
            "humans only"
        );
    }

    #[tokio::test]
    async fn drain_status_query_notifies_when_reconciliation_creates_a_timeout_message() {
        let rig = DrainRig::new();
        rig.status("start").await;
        rig.server
            .0
            .conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE agent_drains SET deadline = '2001-01-01T00:00:00.000000Z'",
                [],
            )
            .unwrap();
        assert_eq!(rig.status("").await.status, "timed_out");
        assert_eq!(rig.notifications(), 2);
        rig.status("").await;
        assert_eq!(rig.notifications(), 2);
        let messages: i64 = rig
            .server
            .0
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM deliveries d
                     JOIN entity_addresses a ON a.id = d.recipient_address_id
                     JOIN entity_local_bindings b ON b.entity_id = a.entity_id
                     WHERE b.human_id IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(messages, 1);
    }

    #[tokio::test]
    async fn blockers_round_trip_and_old_capability_refusal_preserve_atomicity() {
        use crate::backend::{BLOCKER_CHOICES, BLOCKERS, BLOCKERS_MINE, Backend, Remote};
        for withheld in [
            Some(BLOCKERS),
            Some(BLOCKERS_MINE),
            Some(BLOCKER_CHOICES),
            None,
        ] {
            let supported = withheld.is_none();
            let mut conn = Connection::open_in_memory().unwrap();
            db::migrate(&mut conn).unwrap();
            service::ensure_human(
                &mut conn,
                proto::EnsureHumanRequest {
                    name: "will".into(),
                },
            )
            .unwrap();
            let will = Caller {
                human: Some("will".into()),
                ..Default::default()
            };
            service::group_register(
                &mut conn,
                &will,
                proto::GroupRegisterRequest {
                    group: "crew".into(),
                    description: None,
                },
            )
            .unwrap();
            let token = service::register(
                &mut conn,
                &will,
                proto::RegisterRequest {
                    name: Some("Mateo".into()),
                    ..Default::default()
                },
            )
            .unwrap()
            .token;
            let mateo = Caller {
                token: Some(token),
                ..Default::default()
            };
            service::group_join(
                &mut conn,
                &mateo,
                proto::GroupRequest {
                    group: "crew".into(),
                },
            )
            .unwrap();
            let first = service::put_blocker(
                &mut conn,
                &mateo,
                proto::PutBlockerRequest {
                    group: "crew".into(),
                    body: "Question one".into(),
                    request_key: "one".into(),
                    ..Default::default()
                },
            )
            .unwrap()
            .blocker
            .unwrap()
            .id;
            let state = Arc::new(State {
                conn: Mutex::new(conn),
                reader: Mutex::new(None),
                notify: watch::Sender::new(0),
                activity: watch::Sender::new(0),
                waiters: Mutex::new(HashSet::new()),
                mail: Default::default(),
                credentials: Default::default(),
                shutdown: watch::Sender::new(false),
                require_human_token: false,
                protocol: withheld
                    .map_or_else(Policy::default, |cap| Policy::default().without(cap)),
                auth_failures: Mutex::new(HashMap::new()),
                timer_limits: TimerLimits::default(),
                clock: Arc::new(Utc::now),
                integrations: Default::default(),
                origins: Default::default(),
            });
            let snapshot = || {
                let conn = state.conn.lock().unwrap();
                ["blockers", "blocker_events", "messages", "deliveries"].map(|table| {
                    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| {
                        r.get::<_, i64>(0)
                    })
                    .unwrap()
                })
            };
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap().to_string();
            let server = tokio::spawn(
                tonic::transport::Server::builder()
                    .add_service(BbsServer::new(Server(state.clone())))
                    .serve_with_incoming(TcpListenerStream::new(listener)),
            );
            let mut human = Backend::Remote(Remote::connect(&address, will).await.unwrap());
            let mut agent = Backend::Remote(Remote::connect(&address, mateo).await.unwrap());
            let put = proto::PutBlockerRequest {
                group: "crew".into(),
                body: "Question two".into(),
                request_key: "two".into(),
                ..Default::default()
            };
            let answer = proto::AnswerBlockerRequest {
                id: first,
                answer: "Proceed".into(),
                request_key: "answer".into(),
                ..Default::default()
            };
            let cancel = proto::CancelBlockerRequest {
                id: first,
                request_key: "cancel".into(),
            };
            if withheld == Some(BLOCKERS_MINE) {
                let before = snapshot();
                let error = human
                    .list_blockers(proto::ListBlockersRequest {
                        mine: true,
                        ..Default::default()
                    })
                    .await
                    .unwrap_err();
                assert_eq!(
                    error.downcast_ref::<Status>().unwrap().code(),
                    tonic::Code::FailedPrecondition
                );
                assert!(format!("{error:#}").contains(BLOCKERS_MINE));
                assert_eq!(snapshot(), before);
                // A pre-extension server still supports ordinary blocker reads.
                assert_eq!(
                    human
                        .list_blockers(proto::ListBlockersRequest::default())
                        .await
                        .unwrap()
                        .active_count,
                    1
                );
                server.abort();
                continue;
            }
            if withheld == Some(BLOCKER_CHOICES) {
                let before = snapshot();
                let choices = proto::BlockerChoices {
                    mode: proto::BlockerChoiceMode::BlockerSelectOne.into(),
                    options: ["a", "b"]
                        .map(|id| proto::BlockerOption {
                            id: id.into(),
                            label: id.into(),
                            detail: None,
                        })
                        .into(),
                    ..Default::default()
                };
                let errors = [
                    agent
                        .put_blocker(proto::PutBlockerRequest {
                            choices: Some(choices),
                            ..put.clone()
                        })
                        .await
                        .unwrap_err(),
                    human
                        .answer_blocker(proto::AnswerBlockerRequest {
                            selected: vec!["a".into()],
                            ..answer.clone()
                        })
                        .await
                        .unwrap_err(),
                ];
                for error in errors {
                    assert_eq!(
                        error.downcast_ref::<Status>().unwrap().code(),
                        tonic::Code::FailedPrecondition
                    );
                    assert!(format!("{error:#}").contains(BLOCKER_CHOICES));
                }
                assert_eq!(snapshot(), before);
                // Text-only blockers still work against a pre-choices server.
                agent.put_blocker(put).await.unwrap();
                human.answer_blocker(answer).await.unwrap();
                server.abort();
                continue;
            }
            if !supported {
                let before = snapshot();
                let errors = [
                    agent.put_blocker(put).await.unwrap_err(),
                    human.answer_blocker(answer).await.unwrap_err(),
                    agent.cancel_blocker(cancel).await.unwrap_err(),
                    human
                        .list_blockers(proto::ListBlockersRequest::default())
                        .await
                        .unwrap_err(),
                    human
                        .get_blocker(proto::GetBlockerRequest {
                            id: first,
                            ..Default::default()
                        })
                        .await
                        .unwrap_err(),
                ];
                for error in errors {
                    assert!(format!("{error:#}").contains(BLOCKERS));
                    assert_eq!(
                        error.downcast_ref::<Status>().unwrap().code(),
                        tonic::Code::FailedPrecondition
                    );
                }
                assert_eq!(snapshot(), before);
            } else {
                let made = agent.put_blocker(put.clone()).await.unwrap();
                assert!(agent.put_blocker(put).await.unwrap().replayed);
                let list = human
                    .list_blockers(proto::ListBlockersRequest {
                        agent: Some("Mateo".into()),
                        limit: Some(1),
                        ..Default::default()
                    })
                    .await
                    .unwrap();
                assert_eq!(list.active_count, 2);
                assert_eq!(list.blockers[0].id, first);
                assert!(list.has_more);
                let response = human.answer_blocker(answer.clone()).await.unwrap();
                let replay = human.answer_blocker(answer).await.unwrap();
                assert_eq!(response.message_id, replay.message_id);
                assert!(replay.replayed);
                let get = human
                    .get_blocker(proto::GetBlockerRequest {
                        id: first,
                        ..Default::default()
                    })
                    .await
                    .unwrap();
                assert_eq!(
                    get.blocker.unwrap().status(),
                    proto::BlockerStatus::BlockerAnswered
                );
                agent
                    .cancel_blocker(proto::CancelBlockerRequest {
                        id: made.blocker.unwrap().id,
                        ..cancel
                    })
                    .await
                    .unwrap();
                assert_eq!(
                    human
                        .list_blockers(proto::ListBlockersRequest::default())
                        .await
                        .unwrap()
                        .active_count,
                    0
                );
            }
            server.abort();
        }
    }

    /// A server requiring human tokens over a board in `dir`: the human will
    /// and his agents Ana and Bo, as they call.
    fn credential_board(dir: &Path) -> (Arc<State>, [Caller; 3]) {
        let mut conn = db::open(&dir.join("bbs.db")).unwrap();
        db::migrate(&mut conn).unwrap();
        let will = Caller {
            human_token: Some(service::admin_issue_token(&mut conn, "will", true).unwrap()),
            require_human_token: true,
            ..Default::default()
        };
        let mut agent = |name: &str| {
            let req = proto::RegisterRequest {
                name: Some(name.into()),
                ..Default::default()
            };
            Caller {
                token: Some(service::register(&mut conn, &will, req).unwrap().token),
                require_human_token: true,
                ..Default::default()
            }
        };
        let (ana, bo) = (agent("Ana"), agent("Bo"));
        let state = Arc::new(State {
            conn: Mutex::new(conn),
            reader: Mutex::new(None),
            notify: watch::Sender::new(0),
            activity: watch::Sender::new(0),
            waiters: Mutex::new(HashSet::new()),
            mail: Default::default(),
            credentials: Default::default(),
            shutdown: watch::Sender::new(false),
            require_human_token: true,
            protocol: Policy::default(),
            auth_failures: Mutex::new(HashMap::new()),
            timer_limits: TimerLimits::default(),
            clock: Arc::new(Utc::now),
            integrations: Default::default(),
            origins: Default::default(),
        });
        (state, [will, ana, bo])
    }

    /// An agent first calling with an older client than the recommended one
    /// gets its human a notice at once; a second agent then sends no other.
    #[tokio::test]
    async fn an_agent_on_an_older_client_gets_its_human_one_notice() {
        let dir = tempfile::tempdir().unwrap();
        let (mut state, [will, ana, bo]) = credential_board(dir.path());
        Arc::get_mut(&mut state).unwrap().protocol =
            Policy::new(None, Some(semver::Version::new(0, 55, 0))).unwrap();
        let old = |agent: Caller| Caller {
            client_kind: Some(crate::protocol::HEADLESS.into()),
            client_version: Some("0.48.0".into()),
            ..agent
        };
        for agent in [old(ana), old(bo)] {
            state
                .call(move |c| service::whoami(c, &agent))
                .await
                .unwrap();
        }
        let mail = state
            .call(move |c| service::read(c, &will, proto::ReadRequest::default()))
            .await
            .unwrap()
            .messages;
        assert_eq!(mail.len(), 1, "{mail:?}");
        assert!(
            mail[0].body.starts_with(
                "[bbs server] bbs 0.55.0 is recommended. Your agents last seen on older clients: unknown host (1 agent, 0.48.0). "
            ),
            "{}",
            mail[0].body
        );
    }

    /// A search scans on the reader, so while it waits for or holds the
    /// reader, other calls still get the server's connection.
    #[tokio::test]
    async fn a_search_on_the_reader_holds_up_no_other_call() {
        let dir = tempfile::tempdir().unwrap();
        let (state, [will, ana, _]) = credential_board(dir.path());
        *state.reader.lock().unwrap() = Some(open_reader(&dir.path().join("bbs.db")).unwrap());
        let req = proto::SendRequest {
            to: "Bo".into(),
            body: "a needle".into(),
            ..Default::default()
        };
        let (a, r) = (ana.clone(), req.clone());
        state.call(move |c| service::send(c, &a, r)).await.unwrap();
        let req = proto::SearchRequest {
            query: "needle".into(),
            ..Default::default()
        };
        let (w, r) = (will.clone(), req.clone());
        let me = state
            .call(move |c| service::search_caller(c, &w, &r))
            .await
            .unwrap();
        // Another thread holds the reader until told to let it go.
        let (locked_tx, locked) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = {
            let state = state.clone();
            std::thread::spawn(move || {
                let _held = state.reader.lock().unwrap();
                locked_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            })
        };
        locked.recv().unwrap();
        let search = tokio::spawn(
            state
                .clone()
                .read("search", move |c| service::search_as(c, &me, req)),
        );
        let w = will.clone();
        state.call(move |c| service::whoami(c, &w)).await.unwrap();
        assert!(!search.is_finished());
        release.send(()).unwrap();
        holder.join().unwrap();
        let hits = search.await.unwrap().unwrap().hits;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].message.as_ref().unwrap().body, "a needle");
    }

    fn watch_credentials(state: &Arc<State>, caller: &Caller) -> tokio::task::JoinHandle<Status> {
        let (state, caller) = (state.clone(), Arc::new(caller.clone()));
        tokio::spawn(async move { state.watch_credentials(caller).await })
    }

    /// Until every task is parked, such as each watcher after its first
    /// check: with time paused, the clock moves only then. No race with real
    /// time: tokio advances a paused clock only when nothing can run, and
    /// never while a blocking call (each database call) is under way.
    async fn settle() -> Duration {
        let tick = Duration::from_millis(1);
        tokio::time::sleep(tick).await;
        tick
    }

    #[tokio::test(start_paused = true)]
    async fn a_credential_changed_through_the_server_ends_its_streams_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let (state, [will, ana, bo]) = credential_board(dir.path());
        let start = Instant::now();
        let watches = [&will, &ana, &bo].map(|caller| watch_credentials(&state, caller));
        let [will_watch, ana_watch, bo_watch] = watches;
        let settled = settle().await;
        let human = |f: fn(&mut Connection, &Caller) -> Result<()>| {
            let will = will.clone();
            state.call(move |conn| f(conn, &will))
        };

        // Rotating Ana's token ends her stream, with no time passing.
        human(|conn, will| {
            let req = proto::RetireRequest {
                agent: "Ana".into(),
            };
            service::rotate_agent_token(conn, will, req)?;
            Ok(())
        })
        .await
        .unwrap();
        let status = ana_watch.await.unwrap();
        assert_eq!(status.code(), tonic::Code::Unauthenticated, "{status:?}");
        assert_eq!(start.elapsed(), settled);
        // So does retiring Bo.
        human(|conn, will| {
            let req = proto::RetireRequest { agent: "Bo".into() };
            service::retire_agent(conn, will, req)?;
            Ok(())
        })
        .await
        .unwrap();
        let status = bo_watch.await.unwrap();
        assert_eq!(status.code(), tonic::Code::Unauthenticated, "{status:?}");
        assert_eq!(start.elapsed(), settled);
        // Will's own stream carries on.
        settle().await;
        assert!(!will_watch.is_finished());
    }

    #[tokio::test(start_paused = true)]
    async fn an_unrelated_write_checks_no_one_and_the_backstop_catches_what_the_hook_cannot_see() {
        let dir = tempfile::tempdir().unwrap();
        let (state, [_, ana, bo]) = credential_board(dir.path());
        let start = Instant::now();
        let mut ana_watch = watch_credentials(&state, &ana);
        settle().await;
        // Another process retires Ana; the server's update hook cannot see it.
        let other = db::open(&dir.path().join("bbs.db")).unwrap();
        other
            .execute("UPDATE agents SET retired_at = 't' WHERE name = 'Ana'", [])
            .unwrap();
        // Bo's status wakes the watchers but concerns only Bo, so Ana's
        // stream checks nothing, and does not notice yet.
        let bo = Arc::new(bo);
        state
            .call(move |conn| {
                let text = "busy".to_string();
                service::set_status(conn, &bo, proto::SetStatusRequest { text })?;
                Ok(())
            })
            .await
            .unwrap();
        let before = CREDENTIAL_RECHECK_INTERVAL - start.elapsed() - Duration::from_millis(1);
        let quiet = tokio::time::timeout(before, &mut ana_watch).await;
        assert!(quiet.is_err(), "{quiet:?}");
        // The backstop re-check does.
        let status = ana_watch.await.unwrap();
        assert_eq!(status.code(), tonic::Code::Unauthenticated, "{status:?}");
        assert_eq!(start.elapsed(), CREDENTIAL_RECHECK_INTERVAL);
    }

    #[tokio::test(start_paused = true)]
    async fn another_process_revoking_a_human_token_ends_streams_within_one_check() {
        let dir = tempfile::tempdir().unwrap();
        let (state, [will, ana, _]) = credential_board(dir.path());
        let start = Instant::now();
        tokio::spawn(watch_other_writers(state.clone()));
        let will_watch = watch_credentials(&state, &will);
        let ana_watch = watch_credentials(&state, &ana);
        settle().await;
        // As `bbs admin human revoke will` does, beside the running server.
        let mut other = db::open(&dir.path().join("bbs.db")).unwrap();
        service::admin_revoke_token(&mut other, "will").unwrap();
        // Will's streams end, and so do his agents'.
        for watch in [will_watch, ana_watch] {
            let status = watch.await.unwrap();
            assert_eq!(status.code(), tonic::Code::Unauthenticated, "{status:?}");
            assert_eq!(start.elapsed(), OTHER_WRITERS_INTERVAL);
        }
    }

    #[tokio::test]
    async fn a_waiter_gets_mail_at_once_without_the_backstop() {
        let mut conn = Connection::open_in_memory().unwrap();
        db::migrate(&mut conn).unwrap();
        let will = Caller {
            human: Some("will".into()),
            ..Default::default()
        };
        service::ensure_human(
            &mut conn,
            proto::EnsureHumanRequest {
                name: "will".into(),
            },
        )
        .unwrap();
        let mut agent = |name: &str| Caller {
            token: Some(
                service::register(
                    &mut conn,
                    &will,
                    proto::RegisterRequest {
                        name: Some(name.into()),
                        ..Default::default()
                    },
                )
                .unwrap()
                .token,
            ),
            ..Default::default()
        };
        let (ana, bo) = (agent("Ana"), agent("Bo"));
        let me = service::whoami(&mut conn, &ana).unwrap();
        let address =
            db::native_address_row(&conn, bbs_core::entity::EntityKind::Agent, me.id).unwrap();
        let state = Arc::new(State {
            conn: Mutex::new(conn),
            reader: Mutex::new(None),
            notify: watch::Sender::new(0),
            activity: watch::Sender::new(0),
            waiters: Mutex::new(HashSet::new()),
            mail: Default::default(),
            credentials: Default::default(),
            shutdown: watch::Sender::new(false),
            require_human_token: false,
            protocol: Policy::default(),
            auth_failures: Mutex::new(HashMap::new()),
            timer_limits: TimerLimits::default(),
            clock: Arc::new(Utc::now),
            integrations: Default::default(),
            origins: Default::default(),
        });
        let slot = Slot::claim(&state, &me, None, address).unwrap();
        let (tx, mut rx) = mpsc::channel(16);
        let waiter = {
            let state = state.clone();
            tokio::spawn(async move {
                let _slot = slot;
                state
                    .wait(Arc::new(ana), me, proto::WaitRequest::default(), &tx)
                    .await
            })
        };
        let bo = Arc::new(bo);
        let call = |f: fn(&mut Connection, &Caller) -> Result<()>| {
            let bo = bo.clone();
            state.call(move |conn| f(conn, &bo))
        };
        // A write that delivers nothing to Ana leaves her waiting.
        call(|conn, bo| {
            let text = "busy".to_string();
            service::set_status(conn, bo, proto::SetStatusRequest { text })?;
            Ok(())
        })
        .await
        .unwrap();
        let quiet = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await;
        assert!(quiet.is_err(), "nothing was sent to Ana");
        // Mail to her arrives long before the minute's backstop re-check.
        call(|conn, bo| {
            let to = "Ana".to_string();
            let body = "hello".to_string();
            service::send(
                conn,
                bo,
                proto::SendRequest {
                    to,
                    body,
                    ..Default::default()
                },
            )?;
            Ok(())
        })
        .await
        .unwrap();
        let got = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("woken by the delivery")
            .unwrap()
            .unwrap();
        assert_eq!(got.body, "hello");
        waiter.await.unwrap().unwrap();
        assert!(state.waiters.lock().unwrap().is_empty());
    }

    /// A server without skip-notices.v1 refuses a wait that asks to skip
    /// notices, before claiming the inbox.
    #[tokio::test]
    async fn skipping_notices_needs_the_capability() {
        use crate::backend::{Backend, Remote, SKIP_NOTICES};
        let mut conn = Connection::open_in_memory().unwrap();
        db::migrate(&mut conn).unwrap();
        let will = Caller {
            human: Some("will".into()),
            ..Default::default()
        };
        service::ensure_human(
            &mut conn,
            proto::EnsureHumanRequest {
                name: "will".into(),
            },
        )
        .unwrap();
        let token = service::register(
            &mut conn,
            &will,
            proto::RegisterRequest {
                name: Some("Ana".into()),
                ..Default::default()
            },
        )
        .unwrap()
        .token;
        let state = Arc::new(State {
            conn: Mutex::new(conn),
            reader: Mutex::new(None),
            notify: watch::Sender::new(0),
            activity: watch::Sender::new(0),
            waiters: Mutex::new(HashSet::new()),
            mail: Default::default(),
            credentials: Default::default(),
            shutdown: watch::Sender::new(false),
            require_human_token: false,
            protocol: Policy::default().without(SKIP_NOTICES),
            auth_failures: Mutex::new(HashMap::new()),
            timer_limits: TimerLimits::default(),
            clock: Arc::new(Utc::now),
            integrations: Default::default(),
            origins: Default::default(),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(BbsServer::new(Server(state.clone())))
                .serve_with_incoming(TcpListenerStream::new(listener)),
        );
        let ana = Caller {
            token: Some(token),
            ..Default::default()
        };
        let mut backend = Backend::Remote(Remote::connect(&address, ana).await.unwrap());
        let error = backend
            .wait_for_mail(proto::WaitRequest {
                skip_notices: true,
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<Status>().unwrap().code(),
            tonic::Code::FailedPrecondition
        );
        assert!(
            format!("{error:#}").contains("required capability skip-notices.v1 is unavailable"),
            "{error:#}"
        );
        assert!(state.waiters.lock().unwrap().is_empty());
        server.abort();
    }

    /// Threads work over the wire, and a server without threads.v1 refuses
    /// them before storing anything.
    #[tokio::test]
    async fn threads_need_the_capability() {
        use crate::backend::{Backend, Remote, THREADS};
        for withheld in [false, true] {
            let mut conn = Connection::open_in_memory().unwrap();
            db::migrate(&mut conn).unwrap();
            let will = Caller {
                human: Some("will".into()),
                ..Default::default()
            };
            service::ensure_human(
                &mut conn,
                proto::EnsureHumanRequest {
                    name: "will".into(),
                },
            )
            .unwrap();
            let token = service::register(
                &mut conn,
                &will,
                proto::RegisterRequest {
                    name: Some("Ana".into()),
                    ..Default::default()
                },
            )
            .unwrap()
            .token;
            let state = Arc::new(State {
                conn: Mutex::new(conn),
                reader: Mutex::new(None),
                notify: watch::Sender::new(0),
                activity: watch::Sender::new(0),
                waiters: Mutex::new(HashSet::new()),
                mail: Default::default(),
                credentials: Default::default(),
                shutdown: watch::Sender::new(false),
                require_human_token: false,
                protocol: if withheld {
                    Policy::default().without(THREADS)
                } else {
                    Policy::default()
                },
                auth_failures: Mutex::new(HashMap::new()),
                timer_limits: TimerLimits::default(),
                clock: Arc::new(Utc::now),
                integrations: Default::default(),
                origins: Default::default(),
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap().to_string();
            let server = tokio::spawn(
                tonic::transport::Server::builder()
                    .add_service(BbsServer::new(Server(state.clone())))
                    .serve_with_incoming(TcpListenerStream::new(listener)),
            );
            let ana = Caller {
                token: Some(token),
                ..Default::default()
            };
            let mut human = Backend::Remote(Remote::connect(&address, will).await.unwrap());
            let mut agent = Backend::Remote(Remote::connect(&address, ana).await.unwrap());
            let open = proto::SendThreadRequest {
                agent: Some("Ana".into()),
                body: "How is it going?".into(),
                request_key: "open".into(),
                ..Default::default()
            };
            let reply = |thread_id| proto::PutBlockerRequest {
                thread_id: Some(thread_id),
                informational: true,
                body: "Well.".into(),
                request_key: "reply".into(),
                ..Default::default()
            };
            if withheld {
                for error in [
                    human.send_thread(open).await.unwrap_err(),
                    agent.put_blocker(reply(1)).await.unwrap_err(),
                    human.list_threads(Default::default()).await.unwrap_err(),
                ] {
                    assert_eq!(
                        error.downcast_ref::<Status>().unwrap().code(),
                        tonic::Code::FailedPrecondition
                    );
                    assert!(format!("{error:#}").contains(THREADS), "{error:#}");
                }
                let stored: i64 = state
                    .conn
                    .lock()
                    .unwrap()
                    .query_row(
                        "SELECT (SELECT COUNT(*) FROM threads) + (SELECT COUNT(*) FROM blockers)",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(stored, 0);
            } else {
                human.send_thread(open).await.unwrap();
                let waiting = agent
                    .list_threads(Default::default())
                    .await
                    .unwrap()
                    .threads;
                assert_eq!(waiting.len(), 1);
                let id = waiting[0].id;
                let put = agent.put_blocker(reply(id)).await.unwrap().blocker.unwrap();
                assert_eq!(put.thread_id, Some(id));
                assert!(
                    human
                        .list_threads(Default::default())
                        .await
                        .unwrap()
                        .threads
                        .is_empty()
                );
                let read = human
                    .read_blocker(proto::ReadBlockerRequest { id: put.id })
                    .await
                    .unwrap();
                assert_eq!(read.id, put.id);
                assert!(
                    !human
                        .get_thread(proto::GetThreadRequest { id })
                        .await
                        .unwrap()
                        .waiting
                );
            }
            server.abort();
        }
    }

    #[tokio::test]
    async fn protocol_rejection_precedes_auth_budget_identity_lookup() {
        let mut conn = Connection::open_in_memory().unwrap();
        db::migrate(&mut conn).unwrap();
        service::ensure_human(
            &mut conn,
            proto::EnsureHumanRequest {
                name: "will".into(),
            },
        )
        .unwrap();
        let before = "2001-01-01T00:00:00.000000Z";
        conn.execute("UPDATE humans SET active_at = ?1", [before])
            .unwrap();
        let peer: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        let state = Arc::new(State {
            conn: Mutex::new(conn),
            reader: Mutex::new(None),
            notify: watch::Sender::new(0),
            activity: watch::Sender::new(0),
            waiters: Mutex::new(HashSet::new()),
            mail: Default::default(),
            credentials: Default::default(),
            shutdown: watch::Sender::new(false),
            require_human_token: false,
            protocol: Policy::default(),
            auth_failures: Mutex::new(HashMap::from([(peer.ip(), (Instant::now(), 20))])),
            timer_limits: TimerLimits::default(),
            clock: Arc::new(Utc::now),
            integrations: Default::default(),
            origins: Default::default(),
        });
        let server = Server(state.clone());
        let request = || {
            let mut req = Request::new(proto::Empty {});
            req.metadata_mut()
                .insert("bbs-human", "will".parse().unwrap());
            req.extensions_mut()
                .insert(tonic::transport::server::TcpConnectInfo {
                    local_addr: None,
                    remote_addr: Some(peer),
                });
            req
        };
        assert_eq!(
            server.whoami(request()).await.unwrap_err().code(),
            tonic::Code::FailedPrecondition
        );
        let (metadata, extensions, _) = request().into_parts();
        assert!(
            server
                .wait_for_mail(Request::from_parts(
                    metadata.clone(),
                    extensions.clone(),
                    proto::WaitRequest {
                        limit: None,
                        mailbox: None,
                        skip_notices: false,
                    }
                ))
                .await
                .is_err()
        );
        assert!(
            server
                .watch_feed(Request::from_parts(
                    metadata,
                    extensions,
                    proto::FeedRequest {
                        backlog: 10,
                        ..Default::default()
                    }
                ))
                .await
                .is_err()
        );
        let after: String = state
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT active_at FROM humans WHERE name = 'will'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(after, before);
        assert!(state.waiters.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn agent_notes_refuse_old_servers_and_match_local_results() {
        use crate::backend::{AGENT_NOTES, Backend, Remote};
        for withheld in [true, false] {
            let mut conn = Connection::open_in_memory().unwrap();
            db::migrate(&mut conn).unwrap();
            let will = Caller {
                human: Some("will".into()),
                ..Default::default()
            };
            service::ensure_human(
                &mut conn,
                proto::EnsureHumanRequest {
                    name: "will".into(),
                },
            )
            .unwrap();
            let token = service::register(
                &mut conn,
                &will,
                proto::RegisterRequest {
                    name: Some("Mateo".into()),
                    ..Default::default()
                },
            )
            .unwrap()
            .token;
            let mateo = service::whoami(
                &mut conn,
                &Caller {
                    token: Some(token),
                    ..Default::default()
                },
            )
            .unwrap()
            .id;
            let state = Arc::new(State {
                conn: Mutex::new(conn),
                reader: Mutex::new(None),
                notify: watch::Sender::new(0),
                activity: watch::Sender::new(0),
                waiters: Mutex::new(HashSet::new()),
                mail: Default::default(),
                credentials: Default::default(),
                shutdown: watch::Sender::new(false),
                require_human_token: false,
                protocol: if withheld {
                    Policy::default().without(AGENT_NOTES)
                } else {
                    Policy::default()
                },
                auth_failures: Mutex::new(HashMap::new()),
                timer_limits: TimerLimits::default(),
                clock: Arc::new(Utc::now),
                integrations: Default::default(),
                origins: Default::default(),
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap().to_string();
            let server = tokio::spawn(
                tonic::transport::Server::builder()
                    .add_service(BbsServer::new(Server(state.clone())))
                    .serve_with_incoming(TcpListenerStream::new(listener)),
            );
            let rows = || -> i64 {
                state
                    .conn
                    .lock()
                    .unwrap()
                    .query_row("SELECT COUNT(*) FROM agent_notes", [], |r| r.get(0))
                    .unwrap()
            };
            let mut remote =
                Backend::Remote(Remote::connect(&address, will.clone()).await.unwrap());
            let put = remote
                .put_agent_note(proto::PutAgentNoteRequest {
                    agent_id: mateo,
                    body: "private".into(),
                })
                .await;
            if withheld {
                let error = put.unwrap_err();
                assert!(format!("{error:#}").contains(AGENT_NOTES), "{error:#}");
                let status = error.downcast_ref::<Status>().expect("a gRPC status");
                assert_eq!(status.code(), tonic::Code::FailedPrecondition);
                assert!(
                    remote
                        .list_agent_notes(proto::ListAgentNotesRequest::default())
                        .await
                        .is_err()
                );
                assert_eq!(rows(), 0, "no write on an older server");
            } else {
                let written = put.unwrap().note.unwrap();
                let listed = remote
                    .list_agent_notes(proto::ListAgentNotesRequest::default())
                    .await
                    .unwrap();
                let local = service::list_agent_notes(
                    &mut state.conn.lock().unwrap(),
                    &will,
                    proto::ListAgentNotesRequest::default(),
                )
                .unwrap();
                assert_eq!(listed, local, "remote and local agree");
                assert_eq!(listed.notes, vec![written]);
                assert_eq!(rows(), 1);
            }
            server.abort();
        }
    }

    /// Sync pages until one is caught up, each arriving without a change.
    async fn sync_pages(
        backend: &mut crate::backend::Backend,
        req: proto::FeedRequest,
    ) -> Vec<proto::FeedSnapshot> {
        let mut watch = backend.watch_feed(req, false).await.unwrap();
        let mut pages = Vec::new();
        loop {
            let page =
                tokio::time::timeout(std::time::Duration::from_secs(5), watch.next_snapshot())
                    .await
                    .expect("pages arrive at once")
                    .unwrap();
            let done = page.caught_up == Some(true);
            pages.push(page);
            if done {
                return pages;
            }
        }
    }

    #[tokio::test]
    async fn feed_sync_refuses_old_servers_and_pages_alike_remotely_and_locally() {
        use crate::backend::{Backend, FEED_SYNC, Local, Remote};
        for withheld in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let mut conn = db::open(&dir.path().join("bbs.db")).unwrap();
            db::migrate(&mut conn).unwrap();
            let will = Caller {
                human: Some("will".into()),
                ..Default::default()
            };
            service::ensure_human(
                &mut conn,
                proto::EnsureHumanRequest {
                    name: "will".into(),
                },
            )
            .unwrap();
            let mateo = Caller {
                token: Some(
                    service::register(
                        &mut conn,
                        &will,
                        proto::RegisterRequest {
                            name: Some("Mateo".into()),
                            ..Default::default()
                        },
                    )
                    .unwrap()
                    .token,
                ),
                ..Default::default()
            };
            for n in 0..5 {
                service::send(
                    &mut conn,
                    &mateo,
                    proto::SendRequest {
                        cc: Vec::new(),
                        to: "will".into(),
                        body: format!("mail {n}"),
                        control: None,
                        reply_to: None,
                        not_to_owner: false,
                        mailbox: None,
                        new_mailbox: false,
                        request_key: None,
                    },
                )
                .unwrap();
            }
            let state = Arc::new(State {
                conn: Mutex::new(conn),
                reader: Mutex::new(None),
                notify: watch::Sender::new(0),
                activity: watch::Sender::new(0),
                waiters: Mutex::new(HashSet::new()),
                mail: Default::default(),
                credentials: Default::default(),
                shutdown: watch::Sender::new(false),
                require_human_token: false,
                protocol: if withheld {
                    Policy::default().without(FEED_SYNC)
                } else {
                    Policy::default()
                },
                auth_failures: Mutex::new(HashMap::new()),
                timer_limits: TimerLimits::default(),
                clock: Arc::new(Utc::now),
                integrations: Default::default(),
                origins: Default::default(),
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap().to_string();
            let server = tokio::spawn(
                tonic::transport::Server::builder()
                    .add_service(BbsServer::new(Server(state.clone())))
                    .serve_with_incoming(TcpListenerStream::new(listener)),
            );
            let req = proto::FeedRequest {
                backlog: 2,
                mine: true,
                after_id: Some(0),
                sync: true,
                ..Default::default()
            };
            let mut remote =
                Backend::Remote(Remote::connect(&address, will.clone()).await.unwrap());
            if withheld {
                let error = match remote.watch_feed(req.clone(), false).await {
                    Ok(mut watch) => watch.next_snapshot().await.unwrap_err(),
                    Err(error) => error,
                };
                assert!(format!("{error:#}").contains(FEED_SYNC), "{error:#}");
                let status = error.downcast_ref::<Status>().expect("a gRPC status");
                assert_eq!(status.code(), tonic::Code::FailedPrecondition);
                server.abort();
                continue;
            }
            let remotely = sync_pages(&mut remote, req.clone()).await;
            let mut local = Backend::Local(Local::open(dir.path(), will.clone()).unwrap());
            let locally = sync_pages(&mut local, req.clone()).await;
            assert_eq!(remotely, locally, "remote and local agree");
            let sizes: Vec<_> = remotely
                .iter()
                .map(|p| (p.messages.len(), p.caught_up))
                .collect();
            assert_eq!(sizes, [(2, Some(false)), (2, Some(false)), (1, Some(true))]);
            assert!(
                remotely.iter().flat_map(|p| &p.agent_scopes).all(|s| s
                    .agents
                    .iter()
                    .map(|a| a.name.as_str())
                    .eq(["Mateo"]))
            );
            server.abort();
        }
    }

    #[tokio::test]
    async fn terminal_error_bypasses_full_message_buffer() {
        use tokio_stream::StreamExt;
        let (tx, rx) = mpsc::channel(1);
        tx.send(Ok(42)).await.unwrap();
        let (terminal, terminal_rx) = oneshot::channel();
        let mut stream = CancellableStream {
            messages: ReceiverStream::new(rx),
            terminal: Some(terminal_rx),
            done: false,
            protocol: Policy::default(),
        };
        terminal.send(Status::unauthenticated("revoked")).unwrap();
        assert_eq!(
            stream.next().await.unwrap().unwrap_err().code(),
            tonic::Code::Unauthenticated
        );
        assert!(stream.next().await.is_none());
        assert!(tx.is_closed());
    }

    #[tokio::test]
    async fn an_oversized_sync_row_is_resource_exhausted_not_a_precondition() {
        let state = Arc::new(State {
            conn: Mutex::new(Connection::open_in_memory().unwrap()),
            reader: Mutex::new(None),
            notify: watch::Sender::new(0),
            activity: watch::Sender::new(0),
            waiters: Mutex::new(HashSet::new()),
            mail: Default::default(),
            credentials: Default::default(),
            shutdown: watch::Sender::new(false),
            require_human_token: false,
            protocol: Policy::default(),
            auth_failures: Mutex::new(HashMap::new()),
            timer_limits: TimerLimits::default(),
            clock: Arc::new(Utc::now),
            integrations: Default::default(),
            origins: Default::default(),
        });
        let status = state
            .call(|_| -> Result<()> { Err(service::SyncPageTooLarge { message_id: 7 }.into()) })
            .await
            .unwrap_err();
        assert_eq!(status.code(), tonic::Code::ResourceExhausted);
        assert!(
            status.message().contains("message 7"),
            "{}",
            status.message()
        );
    }

    #[tokio::test]
    async fn shutdown_finishes_active_writes_and_rejects_new_calls() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE writes (value TEXT)")
            .unwrap();
        let state = Arc::new(State {
            conn: Mutex::new(conn),
            reader: Mutex::new(None),
            notify: watch::Sender::new(0),
            activity: watch::Sender::new(0),
            waiters: Mutex::new(HashSet::new()),
            mail: Default::default(),
            credentials: Default::default(),
            shutdown: watch::Sender::new(false),
            require_human_token: false,
            protocol: Policy::default(),
            auth_failures: Mutex::new(HashMap::new()),
            timer_limits: TimerLimits::default(),
            clock: Arc::new(Utc::now),
            integrations: Default::default(),
            origins: Default::default(),
        });
        let (started, active) = tokio::sync::oneshot::channel();
        let (finish, release) = std::sync::mpsc::channel();
        let writer = state.clone();
        let write = tokio::spawn(async move {
            writer
                .call(move |conn| {
                    let tx = conn.transaction()?;
                    tx.execute("INSERT INTO writes VALUES ('committed')", [])?;
                    let _ = started.send(());
                    release.recv_timeout(Duration::from_secs(5))?;
                    tx.commit()?;
                    Ok(())
                })
                .await
        });
        active.await.unwrap();
        state.shutdown.send_replace(true);
        finish.send(()).unwrap();
        write.await.unwrap().unwrap();
        let rejected = state.call(|_| Ok(())).await.unwrap_err();
        assert_eq!(rejected.code(), tonic::Code::Unavailable);
        let value: String = state
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT value FROM writes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(value, "committed");
    }

    /// A server on a free local port over a fresh board with the human will
    /// and their agent Mateo: its address and Mateo's token.
    async fn activity_board() -> (String, String) {
        let mut conn = Connection::open_in_memory().unwrap();
        db::migrate(&mut conn).unwrap();
        let will = Caller {
            human: Some("will".into()),
            ..Default::default()
        };
        service::ensure_human(
            &mut conn,
            proto::EnsureHumanRequest {
                name: "will".into(),
            },
        )
        .unwrap();
        let token = service::register(
            &mut conn,
            &will,
            proto::RegisterRequest {
                name: Some("Mateo".into()),
                ..Default::default()
            },
        )
        .unwrap()
        .token;
        let state = Arc::new(State {
            conn: Mutex::new(conn),
            reader: Mutex::new(None),
            notify: watch::Sender::new(0),
            activity: watch::Sender::new(0),
            waiters: Mutex::new(HashSet::new()),
            mail: Default::default(),
            credentials: Default::default(),
            shutdown: watch::Sender::new(false),
            require_human_token: false,
            protocol: Policy::default(),
            auth_failures: Mutex::new(HashMap::new()),
            timer_limits: TimerLimits::default(),
            clock: Arc::new(Utc::now),
            integrations: Default::default(),
            origins: Default::default(),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(BbsServer::new(Server(state)))
                .serve_with_incoming(TcpListenerStream::new(listener)),
        );
        (format!("http://{addr}"), token)
    }

    fn with_metadata<T>(message: T, key: &'static str, value: &str) -> Request<T> {
        let mut req = Request::new(message);
        req.metadata_mut().insert(key, value.parse().unwrap());
        req.metadata_mut()
            .insert("bbs-protocol-epoch", "3".parse().unwrap());
        req
    }

    fn event(record: &str) -> proto::ActivityEvent {
        proto::ActivityEvent {
            record: record.into(),
            output: None,
        }
    }

    #[tokio::test]
    async fn an_agents_new_client_reaches_summary_watchers() {
        let (addr, token) = activity_board().await;
        let mut client = proto::bbs_client::BbsClient::connect(addr).await.unwrap();
        let mut stream = client
            .watch_agent_summary(with_metadata(
                proto::AgentSummaryRequest {},
                "bbs-human",
                "will",
            ))
            .await
            .unwrap()
            .into_inner();
        let first = stream.message().await.unwrap().unwrap();
        assert_eq!(first.agents[0].client, None);
        // The agent calls as a headless runner would.
        let mut req = with_metadata(proto::Empty {}, "bbs-token", &token);
        req.metadata_mut()
            .insert("bbs-client-kind", "headless".parse().unwrap());
        req.metadata_mut()
            .insert("bbs-client-version", "0.41.0".parse().unwrap());
        client.whoami(req).await.unwrap();
        let next = stream.message().await.unwrap().unwrap();
        let seen = next.agents[0].client.clone().unwrap();
        assert_eq!(
            (seen.kind.as_str(), seen.version.as_str()),
            ("headless", "0.41.0")
        );
        assert!(!seen.since.is_empty());
        // A kind this server doesn't know is recorded, not refused: a newer
        // client may report one.
        let mut req = with_metadata(proto::Empty {}, "bbs-token", &token);
        req.metadata_mut()
            .insert("bbs-client-kind", "robot".parse().unwrap());
        client.whoami(req).await.unwrap();
        let next = stream.message().await.unwrap().unwrap();
        assert_eq!(next.agents[0].client.as_ref().unwrap().kind, "robot");
        // A malformed one is dropped, and the call still succeeds.
        let mut req = with_metadata(proto::Empty {}, "bbs-token", &token);
        req.metadata_mut()
            .insert("bbs-client-kind", "Robot!".parse().unwrap());
        client.whoami(req).await.unwrap();
    }

    #[tokio::test]
    async fn agents_post_activity_and_humans_watch_it() {
        let (addr, token) = activity_board().await;
        let mut client = proto::bbs_client::BbsClient::connect(addr).await.unwrap();
        // Humans watch; a cursor stream sends the first (empty) batch at once.
        let watch = proto::ActivityRequest {
            backlog: 2,
            after_id: Some(0),
            agent: None,
        };
        let mut stream = client
            .watch_activity(with_metadata(watch, "bbs-human", "will"))
            .await
            .unwrap()
            .into_inner();
        assert!(stream.message().await.unwrap().unwrap().events.is_empty());

        let records = [
            r#"{"ts":"t","event":"turn_start"}"#,
            r#"{"ts":"t","event":"text","text":"hi"}"#,
            r#"{"ts":"t","event":"turn_end"}"#,
        ];
        let posted = client
            .post_activity(with_metadata(
                tokio_stream::iter(records.map(event)),
                "bbs-token",
                &token,
            ))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(posted.accepted, 3);
        // A full batch of two, then the third straight after.
        let mut seen = Vec::new();
        while seen.len() < 3 {
            let batch = stream.message().await.unwrap().unwrap();
            for e in batch.events {
                assert_eq!(
                    (e.agent.as_str(), e.owner.as_deref()),
                    ("Mateo", Some("will"))
                );
                seen.push(e.record);
            }
        }
        assert_eq!(seen, records);

        // Without a cursor, the newest window, oldest first.
        let window = client
            .watch_activity(with_metadata(
                proto::ActivityRequest {
                    backlog: 2,
                    after_id: None,
                    // One agent's, named case-insensitively.
                    agent: Some("mateo".into()),
                },
                "bbs-human",
                "will",
            ))
            .await
            .unwrap()
            .into_inner()
            .message()
            .await
            .unwrap()
            .unwrap();
        let records: Vec<_> = window.events.iter().map(|e| e.record.as_str()).collect();
        assert_eq!(records, &seen[1..]);
    }

    #[tokio::test]
    async fn bad_records_and_wrong_callers_are_refused() {
        let (addr, token) = activity_board().await;
        let mut client = proto::bbs_client::BbsClient::connect(addr).await.unwrap();
        let big = format!(
            r#"{{"event":"text","text":"{}"}}"#,
            "x".repeat(service::MAX_ACTIVITY_BYTES)
        );
        for (record, why) in [
            ("not json", "not JSON"),
            (r#"{"text":"no event"}"#, "no string \"event\""),
            (big.as_str(), "the limit is 8192"),
        ] {
            let status = client
                .post_activity(with_metadata(
                    tokio_stream::iter([event(record)]),
                    "bbs-token",
                    &token,
                ))
                .await
                .unwrap_err();
            assert!(status.message().contains(why), "{why}: {status:?}");
        }
        // Only agents post, and only humans watch.
        let status = client
            .post_activity(with_metadata(
                tokio_stream::iter([event(r#"{"event":"text"}"#)]),
                "bbs-human",
                "will",
            ))
            .await
            .unwrap_err();
        assert!(status.message().contains("requires --token"), "{status:?}");
        let status = client
            .watch_activity(with_metadata(
                proto::ActivityRequest {
                    backlog: 10,
                    after_id: None,
                    agent: None,
                },
                "bbs-token",
                &token,
            ))
            .await
            .unwrap_err();
        assert!(status.message().contains("humans only"), "{status:?}");
        let status = client
            .watch_activity(with_metadata(
                proto::ActivityRequest {
                    backlog: 10,
                    after_id: None,
                    agent: Some("Nobody".into()),
                },
                "bbs-human",
                "will",
            ))
            .await
            .unwrap_err();
        assert!(status.message().contains("no agent named"), "{status:?}");
    }

    /// A board where will's timer for Mateo was due an hour before `start`
    /// (as if the server was down), with another due 10 minutes after it.
    fn timer_board(start: DateTime<Utc>) -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        db::migrate(&mut conn).unwrap();
        let will = Caller {
            human: Some("will".into()),
            ..Default::default()
        };
        service::ensure_human(
            &mut conn,
            proto::EnsureHumanRequest {
                name: "will".into(),
            },
        )
        .unwrap();
        service::register(
            &mut conn,
            &will,
            proto::RegisterRequest {
                name: Some("Mateo".into()),
                ..Default::default()
            },
        )
        .unwrap();
        for (when, body) in [("in 1d", "missed"), ("in 1d", "later")] {
            let req = proto::TimerAddRequest {
                agent: "Mateo".into(),
                when: when.into(),
                body: body.into(),
            };
            service::timer_add(&mut conn, &will, req, TimerLimits::default()).unwrap();
        }
        let at = |minutes: i64| service::fmt_time(start + chrono::Duration::minutes(minutes));
        conn.execute(
            "UPDATE timers SET next_run = ?1 WHERE body = 'missed'",
            [at(-60)],
        )
        .unwrap();
        conn.execute(
            "UPDATE timers SET next_run = ?1 WHERE body = 'later'",
            [at(10)],
        )
        .unwrap();
        conn
    }

    /// The bodies of the messages timers have sent, oldest first.
    async fn fired(state: &Arc<State>) -> Vec<String> {
        state
            .call(|conn| {
                let mut stmt = conn
                    .prepare("SELECT body FROM messages WHERE timer_id IS NOT NULL ORDER BY id")?;
                let bodies = stmt
                    .query_map([], |r| r.get(0))?
                    .collect::<Result<_, _>>()?;
                Ok(bodies)
            })
            .await
            .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn coalesced_changes_wake_on_either_signal_at_most_once_per_interval() {
        let (notify, activity) = (watch::Sender::new(0u64), watch::Sender::new(0u64));
        let mut changes =
            Changes::coalesced(notify.subscribe(), activity.subscribe(), SUMMARY_INTERVAL);
        let start = tokio::time::Instant::now();
        changes.taken();
        // A burst on both signals is one wake, a full interval after the fetch.
        for _ in 0..5 {
            notify.send_modify(|v| *v += 1);
            activity.send_modify(|v| *v += 1);
        }
        changes.changed().await;
        assert_eq!(start.elapsed(), SUMMARY_INTERVAL);
        changes.taken();
        // The burst is covered: nothing wakes until the next change, on
        // either signal; one long after the last fetch wakes at once.
        let quiet = tokio::time::timeout(Duration::from_secs(60), changes.changed()).await;
        assert!(quiet.is_err());
        activity.send_modify(|v| *v += 1);
        let before = tokio::time::Instant::now();
        changes.changed().await;
        assert_eq!(before.elapsed(), Duration::ZERO);
    }

    #[tokio::test]
    async fn the_scheduler_fires_by_its_clock_and_catches_up_once_on_start() {
        let start = Utc::now();
        let conn = timer_board(start);
        let now = Arc::new(Mutex::new(start));
        let clock = now.clone();
        let state = Arc::new(State {
            conn: Mutex::new(conn),
            reader: Mutex::new(None),
            notify: watch::Sender::new(0),
            activity: watch::Sender::new(0),
            waiters: Mutex::new(HashSet::new()),
            mail: Default::default(),
            credentials: Default::default(),
            shutdown: watch::Sender::new(false),
            require_human_token: false,
            protocol: Policy::default(),
            auth_failures: Mutex::new(HashMap::new()),
            timer_limits: TimerLimits::default(),
            clock: Arc::new(move || *clock.lock().unwrap()),
            integrations: Default::default(),
            origins: Default::default(),
        });
        let mut changes = state.notify.subscribe();
        // Wait for the scheduler to commit what `done` checks for. It bumps
        // `notify` after firing, so a check that misses it still wakes.
        async fn until(changes: &mut watch::Receiver<u64>, mut done: impl AsyncFnMut() -> bool) {
            let wait = async {
                while !done().await {
                    changes.changed().await.unwrap();
                }
            };
            tokio::time::timeout(Duration::from_secs(10), wait)
                .await
                .expect("the scheduler to fire");
        }
        tokio::spawn(run_timers(state.clone()));
        // The timer missed while "down" fires once at once; the other waits.
        until(&mut changes, async || fired(&state).await == ["missed"]).await;

        // Its time comes when the clock says so, after any change wakes the
        // scheduler (as a new timer would) rather than a real ten minutes.
        *now.lock().unwrap() = start + chrono::Duration::minutes(10);
        state.changed();
        until(&mut changes, async || {
            fired(&state).await == ["missed", "later"]
        })
        .await;
        let left = state.call(|conn| db::next_timer(conn)).await.unwrap();
        assert_eq!(left, None);
        state.shutdown.send_replace(true);
    }
}
