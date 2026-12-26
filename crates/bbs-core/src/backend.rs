//! Where commands run: in-process against the local SQLite file, or over gRPC
//! against a `bbs serve` process. Both take and return the protobuf types, so
//! the CLI formats the same responses either way.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use rusqlite::Connection;
use tonic::metadata::MetadataValue;
use tonic::transport::{Channel, Endpoint};

use crate::db;
use crate::proto::{self, bbs_client::BbsClient};
use crate::protocol;
use crate::service::{self, Caller, TimerLimits, Watched};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);
const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(10);
const WAIT_POLL_INTERVAL: Duration = Duration::from_secs(1);
const FEED_POLL_INTERVAL: Duration = Duration::from_secs(1);
const WAIT_TOUCH_INTERVAL: Duration = Duration::from_secs(60 * 60);
const GROUP_DESCRIPTION: &str = "group-description.v1";
const GROUP_WRITERS: &str = "group-writers.v1";
const GROUP_ADD: &str = "group-add.v1";
const AGENT_CONTROL: &str = "agent-control.v1";
pub const AGENT_ACTIVITY: &str = "agent-activity.v1";
pub const TIMERS: &str = "timers.v1";
const HUMAN_MESSAGES: &str = "human-messages.v1";
pub const AGENT_SUMMARY: &str = "agent-summary.v1";
pub const AGENT_EFFORT: &str = "agent-effort.v1";
pub const AUTO_REPLY: &str = "auto-reply.v1";
pub const AGENT_INTERACTIONS: &str = "agent-interactions.v1";
pub const MESSAGE_SEARCH: &str = "message-search.v1";
pub const BLOCKERS: &str = "blockers.v1";
pub const BLOCKERS_MINE: &str = "blockers-mine.v1";
/// Closed-only blocker lists ordered by when each closed.
pub const BLOCKERS_CLOSED_ORDER: &str = "blockers-closed-order.v1";
/// Open blocker lists newest first or by latest version.
pub const BLOCKERS_ORDER: &str = "blockers-order.v1";
/// Threads: a human's messages answered by a blocker chain.
pub const THREADS: &str = "threads.v1";
/// Structured blocker options and answers selecting them.
pub const BLOCKER_CHOICES: &str = "blocker-choices.v1";
/// Goal proposals: blockers whose approval sets the agent's goal.
pub const BLOCKER_GOALS: &str = "blocker-goals.v1";
pub const ORIGINS: &str = "origins.v1";
pub const AGENT_NOTES: &str = "agent-notes.v1";
pub const SEND_REQUEST_KEY: &str = "send-request-key.v1";
/// D138: a send with cc; an older server would drop the cc.
pub const CC: &str = "cc.v1";
/// Replicating the caller's whole personal history with `FeedRequest.sync`.
pub const FEED_SYNC: &str = "feed-sync.v1";
pub const AGENT_FOCUS: &str = "agent-focus.v1";
/// Marking agents send-only with `SetSendOnly`.
pub const AGENT_SEND_ONLY: &str = "agent-send-only.v1";
pub const AGENT_DRAIN: &str = "agent-drain.v1";
/// Streaming the caller's restart barrier with `WatchAgentDrain`.
pub const AGENT_DRAIN_WATCH: &str = "agent-drain-watch.v1";
pub const AGENT_GOAL: &str = "agent-goal.v1";
pub const TIMERS_EDIT: &str = "timers-edit.v1";
/// Listing and looking up another namespace's entities through Hub.
pub const REMOTE_DIRECTORY: &str = "remote-directory.v1";
/// Find (D130): searching stored records here and in other namespaces.
pub const FIND: &str = "find.v1";
/// Hub groups read from their homes (D134).
pub const HUB_GROUPS: &str = crate::groupread::CAPABILITY;
/// A human's reply mailboxes: `mailbox` on send, read, mark-read and wait,
/// and `reply_to` on an automatic reply.
pub const MAILBOXES: &str = "reply-mailboxes.v1";
/// `WaitRequest.skip_notices`; an older server would wake for notices.
pub const SKIP_NOTICES: &str = "skip-notices.v1";
pub const BLOCKER_SEARCH: &str = "blocker-search.v1";
const AGENT_TOKEN_ROTATE: &str = "agent-token-rotate.v1";
/// With 64 KiB bodies, a full window of `service::MAX_FEED_WINDOW` messages
/// stays below this (tonic's 4 MiB default would reject a large window).
const FEED_DECODE_LIMIT: usize = 80 * 1024 * 1024;

pub enum Backend {
    Local(Local),
    Remote(Remote),
}

pub struct Local {
    conn: Connection,
    dir: PathBuf,
    caller: Caller,
}

pub struct Remote {
    client: BbsClient<Channel>,
    caller: Caller,
}

impl Local {
    /// Open (creating if needed) and migrate the database in `dir`.
    pub fn open(dir: &Path, caller: Caller) -> Result<Local> {
        let mut conn = db::open(&dir.join("bbs.db"))?;
        db::migrate(&mut conn)?;
        fire_local_timers(&mut conn);
        Ok(Local {
            conn,
            dir: dir.to_path_buf(),
            caller: local_caller(caller),
        })
    }
}

/// A local call reaches the service directly, so it carries what a remote
/// one sends as metadata: this process's client kind and version.
fn local_caller(caller: Caller) -> Caller {
    Caller {
        client_kind: crate::protocol::client_kind().map(str::to_string),
        client_version: Some(crate::release::VERSION.to_string()),
        ..caller
    }
}

/// Fire due timers on a local board, which has no server to do it: on every
/// open, and while `read --wait` polls. A failure leaves them for next time.
fn fire_local_timers(conn: &mut rusqlite::Connection) -> usize {
    match service::fire_timers(conn, chrono::Utc::now()) {
        Ok((fired, _)) => fired,
        Err(err) => {
            tracing::warn!("firing timers: {err:#}");
            0
        }
    }
}

impl Remote {
    /// Connect to `bbs serve` at `addr` (host:port), failing fast if it is down.
    pub async fn connect(addr: &str, caller: Caller) -> Result<Remote> {
        let channel = Endpoint::from_shared(format!("http://{addr}"))
            .with_context(|| format!("invalid server address {addr:?}"))?
            .connect_timeout(CONNECT_TIMEOUT)
            .http2_keep_alive_interval(KEEPALIVE_INTERVAL)
            .keep_alive_timeout(KEEPALIVE_TIMEOUT)
            .keep_alive_while_idle(true)
            .connect()
            .await
            .with_context(|| format!("connecting to bbs server at {addr}"))?;
        Ok(Remote {
            client: BbsClient::new(channel).max_decoding_message_size(FEED_DECODE_LIMIT),
            caller,
        })
    }

    /// Wrap `msg` in a request carrying the caller's identity.
    fn request<T>(&self, msg: T, capabilities: &[&str]) -> Result<tonic::Request<T>> {
        let mut req = tonic::Request::new(msg);
        protocol::client_metadata(req.metadata_mut(), capabilities);
        if self.caller.token.is_none()
            && let Some(token) = &self.caller.human_token
        {
            req.metadata_mut().insert(
                "bbs-human-token",
                MetadataValue::try_from(token.as_str()).context("invalid human token metadata")?,
            );
        }
        let (key, value) = match (&self.caller.token, &self.caller.human) {
            (Some(token), _) => ("bbs-token", token),
            (None, Some(human)) => ("bbs-human", human),
            (None, None) => return Ok(req),
        };
        let value = MetadataValue::try_from(value.as_str())
            .with_context(|| format!("invalid {key} metadata"))?;
        req.metadata_mut().insert(key, value);
        Ok(req)
    }
}

/// The server sends the service's error text as the status message. A
/// compatibility refusal also names the version to upgrade to, from the
/// server's hints.
fn status_error(status: tonic::Status) -> anyhow::Error {
    let mut message = if status.code() == tonic::Code::Unimplemented {
        "BBS v2 service is unavailable; coordinate a client/server upgrade".to_string()
    } else {
        status.message().to_string()
    };
    if status.code() == tonic::Code::FailedPrecondition && message.starts_with("incompatible BBS") {
        let version = |key| {
            status
                .metadata()
                .get(key)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| semver::Version::parse(v).ok())
        };
        if let Some(target) = version("bbs-recommended-client-version") {
            message.push_str(&format!(
                "; the server recommends bbs {target}: cargo install --locked bbs-cli --version '~{target}'"
            ));
        } else if let Some(server) = version("bbs-server-version") {
            message.push_str(&format!("; the server runs bbs {server}"));
        }
    }
    anyhow::Error::new(status).context(message)
}

/// Explain a reply's refusal by a server that predates replies: it ignores
/// `reply_to` and refuses the empty recipient as unknown. Public so the
/// server's tests can check this against what such a server says.
pub fn replies_unsupported(e: anyhow::Error) -> anyhow::Error {
    match e.downcast_ref::<tonic::Status>() {
        Some(s) if s.message().trim_end() == "no such agent or human:" => {
            e.context("incompatible BBS server: it does not support replies; upgrade the server")
        }
        _ => e,
    }
}

const NO_HUB_GROUPS: &str = "Hub groups are read through a server's Hub integration; this board has no server \
     (configure one with `bbs init --server`)";

/// A v2 server older than an RPC answers UNIMPLEMENTED before it checks the
/// required capability; report the capability as the server itself would.
fn missing_rpc(error: anyhow::Error, capability: &str) -> anyhow::Error {
    match error.downcast_ref::<tonic::Status>() {
        Some(status) if status.code() == tonic::Code::Unimplemented => {
            anyhow::Error::new(status.clone()).context(format!(
                "incompatible BBS server: required capability {capability} is unavailable; upgrade the server or use a compatible client"
            ))
        }
        _ => error,
    }
}

/// One unary RPC: `rpc!(remote, method, request)`.
macro_rules! rpc {
    ($remote:expr, $method:ident, $msg:expr) => {
        rpc!($remote, $method, $msg, &[])
    };
    ($remote:expr, $method:ident, $msg:expr, $caps:expr) => {{
        let req = $remote.request($msg, $caps)?;
        $remote
            .client
            .$method(req)
            .await
            .map(|response| {
                crate::protocol::note_recommended(response.metadata());
                response.into_inner()
            })
            .map_err(status_error)
    }};
}

/// Where a client's configuration points it: a server, with the human's
/// token for it, or none for the local database.
pub trait Settings {
    fn server(&self) -> Option<&str>;
    fn human_token(&self) -> Option<String>;
}

impl Backend {
    /// The configured server, else the local database `bbs init` created in `dir`.
    pub async fn open(config: &impl Settings, dir: &Path, mut caller: Caller) -> Result<Backend> {
        if let Some(addr) = config.server() {
            caller.human_token = config.human_token();
            return Ok(Backend::Remote(Remote::connect(addr, caller).await?));
        }
        if !dir.join("bbs.db").exists() {
            bail!("BBS is not initialized; run `bbs init`");
        }
        Ok(Backend::Local(Local::open(dir, caller)?))
    }

    pub fn set_caller(&mut self, caller: Caller) {
        match self {
            Backend::Local(l) => l.caller = local_caller(caller),
            Backend::Remote(r) => r.caller = caller,
        }
    }

    pub async fn ensure_human(
        &mut self,
        req: proto::EnsureHumanRequest,
    ) -> Result<proto::EnsureHumanResponse> {
        match self {
            Backend::Local(l) => service::ensure_human(&mut l.conn, req),
            Backend::Remote(r) => rpc!(r, ensure_human, req),
        }
    }

    pub async fn add_human(&mut self, req: proto::AddHumanRequest) -> Result<proto::Empty> {
        match self {
            Backend::Local(l) => service::add_human(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => rpc!(r, add_human, req),
        }
    }

    pub async fn register(
        &mut self,
        req: proto::RegisterRequest,
    ) -> Result<proto::RegisterResponse> {
        match self {
            Backend::Local(l) => service::register(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => {
                let capabilities: &[&str] = if req.name.is_some() {
                    &["named-agents.v1"]
                } else {
                    &[]
                };
                rpc!(r, register, req, capabilities)
            }
        }
    }

    pub async fn whoami(&mut self) -> Result<proto::Principal> {
        match self {
            Backend::Local(l) => service::whoami(&mut l.conn, &l.caller),
            Backend::Remote(r) => rpc!(r, whoami, proto::Empty {}),
        }
    }

    pub async fn server_info(&mut self) -> Result<proto::ServerInfoResponse> {
        match self {
            Backend::Remote(r) => {
                let mut req = r.request(proto::Empty {}, &[])?;
                req.set_timeout(CONNECT_TIMEOUT);
                let response = tokio::time::timeout(CONNECT_TIMEOUT, r.client.server_info(req))
                    .await
                    .map_err(|_| {
                        status_error(tonic::Status::deadline_exceeded("BBS ServerInfo timed out"))
                    })?
                    .map_err(status_error)?;
                let info = response.into_inner();
                protocol::validate_info(&info)?;
                Ok(info)
            }
            Backend::Local(_) => Ok(protocol::Policy::default().info(false)),
        }
    }

    pub async fn set_status(&mut self, req: proto::SetStatusRequest) -> Result<proto::Empty> {
        match self {
            Backend::Local(l) => service::set_status(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => rpc!(r, set_status, req),
        }
    }

    pub async fn bye(&mut self) -> Result<proto::ByeResponse> {
        match self {
            Backend::Local(l) => service::bye(&mut l.conn, &l.caller),
            Backend::Remote(r) => rpc!(r, bye, proto::Empty {}),
        }
    }

    pub async fn retire(&mut self, req: proto::RetireRequest) -> Result<proto::ByeResponse> {
        match self {
            Backend::Local(l) => service::retire_agent(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => rpc!(r, retire, req),
        }
    }

    pub async fn group_register(
        &mut self,
        req: proto::GroupRegisterRequest,
    ) -> Result<proto::GroupResponse> {
        match self {
            Backend::Local(l) => service::group_register(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => {
                // Older servers would silently drop an unknown description field.
                let capabilities: &[&str] = if req.description.is_some() {
                    &[GROUP_DESCRIPTION]
                } else {
                    &[]
                };
                rpc!(r, group_register, req, capabilities)
            }
        }
    }

    pub async fn group_describe(
        &mut self,
        req: proto::GroupDescribeRequest,
    ) -> Result<proto::GroupResponse> {
        match self {
            Backend::Local(l) => service::group_describe(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => rpc!(r, group_describe, req, &[GROUP_DESCRIPTION])
                .map_err(|e| missing_rpc(e, GROUP_DESCRIPTION)),
        }
    }

    pub async fn group_delete(&mut self, req: proto::GroupRequest) -> Result<proto::GroupResponse> {
        match self {
            Backend::Local(l) => service::group_delete(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => rpc!(r, group_delete, req, &["group-archive.v1"]),
        }
    }

    pub async fn group_join(
        &mut self,
        req: proto::GroupRequest,
    ) -> Result<proto::GroupJoinResponse> {
        match self {
            Backend::Local(l) => service::group_join(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => rpc!(r, group_join, req),
        }
    }

    pub async fn group_leave(&mut self, req: proto::GroupRequest) -> Result<proto::GroupResponse> {
        match self {
            Backend::Local(l) => service::group_leave(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => rpc!(r, group_leave, req),
        }
    }

    pub async fn group_remove(
        &mut self,
        req: proto::GroupRemoveRequest,
    ) -> Result<proto::GroupRemoveResponse> {
        match self {
            Backend::Local(l) => service::group_remove(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => rpc!(r, group_remove, req),
        }
    }

    pub async fn group_add(
        &mut self,
        req: proto::GroupAddRequest,
    ) -> Result<proto::GroupAddResponse> {
        match self {
            Backend::Local(l) => service::group_add(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => {
                rpc!(r, group_add, req, &[GROUP_ADD]).map_err(|e| missing_rpc(e, GROUP_ADD))
            }
        }
    }

    pub async fn set_group_writer(
        &mut self,
        req: proto::SetGroupWriterRequest,
    ) -> Result<proto::SetGroupWriterResponse> {
        match self {
            Backend::Local(l) => service::set_group_writer(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => rpc!(r, set_group_writer, req, &[GROUP_WRITERS])
                .map_err(|e| missing_rpc(e, GROUP_WRITERS)),
        }
    }

    pub async fn group_list(&mut self) -> Result<proto::GroupListResponse> {
        match self {
            Backend::Local(l) => service::group_list(&mut l.conn, &l.caller),
            Backend::Remote(r) => rpc!(r, group_list, proto::Empty {}),
        }
    }

    /// The caller's private agent notes changed after a revision; requires
    /// agent-notes.v1 and a human caller.
    pub async fn list_agent_notes(
        &mut self,
        req: proto::ListAgentNotesRequest,
    ) -> Result<proto::ListAgentNotesResponse> {
        match self {
            Backend::Local(l) => service::list_agent_notes(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => rpc!(r, list_agent_notes, req, &[AGENT_NOTES])
                .map_err(|e| missing_rpc(e, AGENT_NOTES)),
        }
    }

    /// Where the caller and their agents have called from; requires origins.v1
    /// and a human caller.
    pub async fn list_origins(
        &mut self,
        req: proto::ListOriginsRequest,
    ) -> Result<proto::ListOriginsResponse> {
        match self {
            Backend::Local(l) => service::list_origins(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => {
                rpc!(r, list_origins, req, &[ORIGINS]).map_err(|e| missing_rpc(e, ORIGINS))
            }
        }
    }

    /// Replace the caller's note on one live agent (last write wins);
    /// requires agent-notes.v1 and a human caller.
    pub async fn put_agent_note(
        &mut self,
        req: proto::PutAgentNoteRequest,
    ) -> Result<proto::PutAgentNoteResponse> {
        match self {
            Backend::Local(l) => service::put_agent_note(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => rpc!(r, put_agent_note, req, &[AGENT_NOTES])
                .map_err(|e| missing_rpc(e, AGENT_NOTES)),
        }
    }

    pub async fn list_blockers(
        &mut self,
        req: proto::ListBlockersRequest,
    ) -> Result<proto::ListBlockersResponse> {
        match self {
            Backend::Local(l) => service::list_blockers(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => {
                let capability = if req.closed_only || req.before_closed_id.is_some() {
                    BLOCKERS_CLOSED_ORDER
                } else if req.order != proto::BlockerOrder::Queue as i32 || req.before_id.is_some()
                {
                    BLOCKERS_ORDER
                } else if req.mine {
                    BLOCKERS_MINE
                } else {
                    BLOCKERS
                };
                rpc!(r, list_blockers, req, &[capability]).map_err(|e| missing_rpc(e, capability))
            }
        }
    }

    pub async fn get_blocker(
        &mut self,
        req: proto::GetBlockerRequest,
    ) -> Result<proto::GetBlockerResponse> {
        match self {
            Backend::Local(l) => service::get_blocker(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => {
                rpc!(r, get_blocker, req, &[BLOCKERS]).map_err(|e| missing_rpc(e, BLOCKERS))
            }
        }
    }

    pub async fn put_blocker(
        &mut self,
        req: proto::PutBlockerRequest,
    ) -> Result<proto::BlockerMutationResponse> {
        match self {
            Backend::Local(l) => service::put_blocker(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => {
                if req.thread_id.is_some() || req.informational {
                    let mut caps = vec![BLOCKERS, THREADS];
                    if req.choices.is_some() {
                        caps.push(BLOCKER_CHOICES);
                    }
                    return rpc!(r, put_blocker, req, &caps).map_err(|e| missing_rpc(e, THREADS));
                }
                let capability = if req.goal.is_some() {
                    BLOCKER_GOALS
                } else if req.choices.is_some() {
                    BLOCKER_CHOICES
                } else {
                    BLOCKERS
                };
                rpc!(r, put_blocker, req, &[capability]).map_err(|e| missing_rpc(e, capability))
            }
        }
    }

    pub async fn answer_blocker(
        &mut self,
        req: proto::AnswerBlockerRequest,
    ) -> Result<proto::BlockerMutationResponse> {
        match self {
            Backend::Local(l) => service::answer_blocker(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => {
                let capability = if req.selected.is_empty() {
                    BLOCKERS
                } else {
                    BLOCKER_CHOICES
                };
                if !req.cc.is_empty() {
                    return rpc!(r, answer_blocker, req, &[capability, CC])
                        .map_err(|e| missing_rpc(e, CC));
                }
                rpc!(r, answer_blocker, req, &[capability]).map_err(|e| missing_rpc(e, capability))
            }
        }
    }

    pub async fn cancel_blocker(
        &mut self,
        req: proto::CancelBlockerRequest,
    ) -> Result<proto::BlockerMutationResponse> {
        match self {
            Backend::Local(l) => service::cancel_blocker(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => {
                rpc!(r, cancel_blocker, req, &[BLOCKERS]).map_err(|e| missing_rpc(e, BLOCKERS))
            }
        }
    }

    pub async fn send_thread(
        &mut self,
        req: proto::SendThreadRequest,
    ) -> Result<proto::SendThreadResponse> {
        match self {
            Backend::Local(l) => service::send_thread(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => {
                rpc!(r, send_thread, req, &[THREADS]).map_err(|e| missing_rpc(e, THREADS))
            }
        }
    }

    pub async fn list_threads(
        &mut self,
        req: proto::ListThreadsRequest,
    ) -> Result<proto::ListThreadsResponse> {
        match self {
            Backend::Local(l) => service::list_threads(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => {
                rpc!(r, list_threads, req, &[THREADS]).map_err(|e| missing_rpc(e, THREADS))
            }
        }
    }

    pub async fn get_thread(&mut self, req: proto::GetThreadRequest) -> Result<proto::Thread> {
        match self {
            Backend::Local(l) => service::get_thread(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => {
                rpc!(r, get_thread, req, &[THREADS]).map_err(|e| missing_rpc(e, THREADS))
            }
        }
    }

    pub async fn dismiss_thread(
        &mut self,
        req: proto::DismissThreadRequest,
    ) -> Result<proto::Thread> {
        match self {
            Backend::Local(l) => service::dismiss_thread(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => {
                rpc!(r, dismiss_thread, req, &[THREADS]).map_err(|e| missing_rpc(e, THREADS))
            }
        }
    }

    pub async fn read_blocker(&mut self, req: proto::ReadBlockerRequest) -> Result<proto::Blocker> {
        match self {
            Backend::Local(l) => service::read_blocker(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => {
                rpc!(r, read_blocker, req, &[THREADS]).map_err(|e| missing_rpc(e, THREADS))
            }
        }
    }

    pub async fn send(&mut self, req: proto::SendRequest) -> Result<proto::SendResponse> {
        let effort = req.control == Some(proto::Control::SetEffort as i32);
        let goal = req.control.is_some_and(|c| {
            matches!(
                proto::Control::try_from(c),
                Ok(proto::Control::GoalSet
                    | proto::Control::GoalPause
                    | proto::Control::GoalResume
                    | proto::Control::GoalClear
                    | proto::Control::GoalDeadline)
            )
        });
        // A keyed send also needs the server to keep the key, or a retry
        // would send again: an older server refuses it rather than ignore it.
        let keyed = req.request_key.is_some();
        let cc = !req.cc.is_empty();
        let caps = |base: &[&'static str]| -> Vec<&'static str> {
            let mut caps = base.to_vec();
            if keyed {
                caps.push(SEND_REQUEST_KEY);
            }
            if cc {
                caps.push(CC);
            }
            caps
        };
        match self {
            Backend::Local(l) => service::send(&mut l.conn, &l.caller, req),
            Backend::Remote(r) if effort => {
                rpc!(r, send, req, &caps(&[AGENT_CONTROL, AGENT_EFFORT]))
                    .map_err(|e| missing_rpc(e, AGENT_EFFORT))
            }
            Backend::Remote(r) if goal => rpc!(r, send, req, &caps(&[AGENT_CONTROL, AGENT_GOAL]))
                .map_err(|e| missing_rpc(e, AGENT_GOAL)),
            Backend::Remote(r) if req.control.is_some() => {
                rpc!(r, send, req, &caps(&[AGENT_CONTROL]))
                    .map_err(|e| missing_rpc(e, AGENT_CONTROL))
            }
            Backend::Remote(r) if req.new_mailbox || req.mailbox.is_some() => {
                rpc!(r, send, req, &caps(&[MAILBOXES])).map_err(|e| missing_rpc(e, MAILBOXES))
            }
            Backend::Remote(r) if req.reply_to.is_some() && !cc => {
                rpc!(r, send, req, &caps(&[])).map_err(replies_unsupported)
            }
            Backend::Remote(r) if cc => {
                rpc!(r, send, req, &caps(&[])).map_err(|e| missing_rpc(e, CC))
            }
            Backend::Remote(r) => rpc!(r, send, req, &caps(&[])),
        }
    }

    /// Send the owning human an automatic reply, deduplicated by the
    /// request's delivery key. A server needs `auto-reply.v1`.
    pub async fn auto_reply(
        &mut self,
        req: proto::AutoReplyRequest,
    ) -> Result<proto::AutoReplyResponse> {
        match self {
            Backend::Local(l) => service::auto_reply(&mut l.conn, &l.caller, req),
            Backend::Remote(r) if req.reply_to.is_some() => {
                rpc!(r, auto_reply, req, &[AUTO_REPLY, MAILBOXES])
                    .map_err(|e| missing_rpc(e, MAILBOXES))
            }
            Backend::Remote(r) => {
                rpc!(r, auto_reply, req, &[AUTO_REPLY]).map_err(|e| missing_rpc(e, AUTO_REPLY))
            }
        }
    }

    /// Begin the calling agent's side interaction session. A server needs
    /// `agent-interactions.v1`.
    pub async fn begin_side_session(
        &mut self,
        req: proto::BeginSideSessionRequest,
    ) -> Result<proto::BeginSideSessionResponse> {
        match self {
            Backend::Local(l) => service::begin_side_session(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => rpc!(r, begin_side_session, req, &[AGENT_INTERACTIONS])
                .map_err(|e| missing_rpc(e, AGENT_INTERACTIONS)),
        }
    }

    /// Report context usage. A server needs
    /// `agent-interactions.v1`.
    pub async fn report_context(
        &mut self,
        req: proto::ReportContextRequest,
    ) -> Result<proto::Empty> {
        match self {
            Backend::Local(l) => service::report_context(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => rpc!(r, report_context, req, &[AGENT_INTERACTIONS])
                .map_err(|e| missing_rpc(e, AGENT_INTERACTIONS)),
        }
    }

    /// Ask the owning human structured questions. A server needs
    /// `agent-interactions.v1`.
    pub async fn request_owner_input(
        &mut self,
        req: proto::RequestOwnerInputRequest,
    ) -> Result<proto::RequestOwnerInputResponse> {
        match self {
            Backend::Local(l) => service::request_owner_input(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => rpc!(r, request_owner_input, req, &[AGENT_INTERACTIONS])
                .map_err(|e| missing_rpc(e, AGENT_INTERACTIONS)),
        }
    }

    /// Answer, decline or cancel an input request as its agent's owner. A
    /// server needs `agent-interactions.v1`.
    pub async fn answer_owner_input(
        &mut self,
        req: proto::AnswerOwnerInputRequest,
    ) -> Result<proto::Empty> {
        match self {
            Backend::Local(l) => service::answer_owner_input(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => rpc!(r, answer_owner_input, req, &[AGENT_INTERACTIONS])
                .map_err(|e| missing_rpc(e, AGENT_INTERACTIONS)),
        }
    }

    /// Close the calling agent's own pending input request. A server needs
    /// `agent-interactions.v1`.
    pub async fn close_owner_input(
        &mut self,
        req: proto::CloseOwnerInputRequest,
    ) -> Result<proto::Empty> {
        match self {
            Backend::Local(l) => service::close_owner_input(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => rpc!(r, close_owner_input, req, &[AGENT_INTERACTIONS])
                .map_err(|e| missing_rpc(e, AGENT_INTERACTIONS)),
        }
    }

    /// One agent's side state: its owner, or the driver with its generation.
    /// A server needs `agent-interactions.v1`.
    pub async fn side_report(
        &mut self,
        req: proto::SideReportRequest,
    ) -> Result<proto::SideReportResponse> {
        match self {
            Backend::Local(l) => service::side_report(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => rpc!(r, side_report, req, &[AGENT_INTERACTIONS])
                .map_err(|e| missing_rpc(e, AGENT_INTERACTIONS)),
        }
    }

    /// Report the calling agent's own goal, or that it has none. A server
    /// needs `agent-goal.v1`.
    pub async fn report_goal(
        &mut self,
        req: proto::ReportGoalRequest,
    ) -> Result<proto::ReportGoalResponse> {
        match self {
            Backend::Local(l) => service::report_goal(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => {
                rpc!(r, report_goal, req, &[AGENT_GOAL]).map_err(|e| missing_rpc(e, AGENT_GOAL))
            }
        }
    }

    /// Report the calling agent's own effort state. A server needs
    /// `agent-effort.v1`.
    pub async fn report_effort(
        &mut self,
        req: proto::ReportEffortRequest,
    ) -> Result<proto::ReportEffortResponse> {
        match self {
            Backend::Local(l) => service::report_effort(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => rpc!(r, report_effort, req, &[AGENT_EFFORT])
                .map_err(|e| missing_rpc(e, AGENT_EFFORT)),
        }
    }

    /// Post the calling agent's activity as it comes, until `events` ends;
    /// how many the server stored. A server needs `agent-activity.v1`.
    pub async fn post_activity<S>(&mut self, events: S) -> Result<u32>
    where
        S: tokio_stream::Stream<Item = proto::ActivityEvent> + Send + 'static,
    {
        use tokio_stream::StreamExt;
        match self {
            Backend::Local(l) => {
                tokio::pin!(events);
                let mut stored = 0;
                while let Some(event) = events.next().await {
                    stored += service::post_activity(&mut l.conn, &l.caller, vec![event])?;
                }
                Ok(stored)
            }
            Backend::Remote(r) => rpc!(r, post_activity, events, &[AGENT_ACTIVITY])
                .map(|r| r.accepted)
                .map_err(|e| missing_rpc(e, AGENT_ACTIVITY)),
        }
    }

    pub async fn set_focus(
        &mut self,
        req: proto::SetFocusRequest,
    ) -> Result<proto::SetFocusResponse> {
        match self {
            Backend::Local(l) => service::set_focus(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => {
                rpc!(r, set_focus, req, &[AGENT_FOCUS]).map_err(|e| missing_rpc(e, AGENT_FOCUS))
            }
        }
    }

    pub async fn set_send_only(
        &mut self,
        req: proto::SetSendOnlyRequest,
    ) -> Result<proto::SetSendOnlyResponse> {
        match self {
            Backend::Local(l) => service::set_send_only(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => rpc!(r, set_send_only, req, &[AGENT_SEND_ONLY])
                .map_err(|e| missing_rpc(e, AGENT_SEND_ONLY)),
        }
    }

    pub async fn report_drain(&mut self, req: proto::ReportDrainRequest) -> Result<proto::Empty> {
        match self {
            Backend::Local(l) => service::report_drain(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => rpc!(r, report_drain, req, &[AGENT_DRAIN]),
        }
    }

    /// Query the caller's restart barrier (empty action), or `start` or
    /// `resume` it (humans only).
    pub async fn agent_drain(
        &mut self,
        req: proto::AgentDrainRequest,
    ) -> Result<proto::AgentDrainResponse> {
        match self {
            Backend::Local(l) => service::agent_drain(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => {
                rpc!(r, agent_drain, req, &[AGENT_DRAIN]).map_err(|e| missing_rpc(e, AGENT_DRAIN))
            }
        }
    }

    pub async fn mark_read(
        &mut self,
        req: proto::MarkReadRequest,
    ) -> Result<proto::MarkReadResponse> {
        match self {
            Backend::Local(l) => service::mark_read(&mut l.conn, &l.caller, req),
            Backend::Remote(r) if req.mailbox.is_some() => {
                rpc!(r, mark_read, req, &[HUMAN_MESSAGES, MAILBOXES])
                    .map_err(|e| missing_rpc(e, MAILBOXES))
            }
            Backend::Remote(r) => rpc!(r, mark_read, req, &[HUMAN_MESSAGES])
                .map_err(|e| missing_rpc(e, HUMAN_MESSAGES)),
        }
    }

    pub async fn timer_add(&mut self, req: proto::TimerAddRequest) -> Result<proto::Timer> {
        match self {
            Backend::Local(l) => {
                service::timer_add(&mut l.conn, &l.caller, req, TimerLimits::default())
            }
            Backend::Remote(r) => {
                rpc!(r, timer_add, req, &[TIMERS]).map_err(|e| missing_rpc(e, TIMERS))
            }
        }
    }

    pub async fn timer_list(
        &mut self,
        req: proto::TimerListRequest,
    ) -> Result<proto::TimerListResponse> {
        match self {
            Backend::Local(l) => service::timer_list(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => {
                rpc!(r, timer_list, req, &[TIMERS]).map_err(|e| missing_rpc(e, TIMERS))
            }
        }
    }

    pub async fn timer_remove(&mut self, req: proto::TimerRemoveRequest) -> Result<proto::Timer> {
        match self {
            Backend::Local(l) => service::timer_remove(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => {
                rpc!(r, timer_remove, req, &[TIMERS]).map_err(|e| missing_rpc(e, TIMERS))
            }
        }
    }

    pub async fn timer_update(&mut self, req: proto::TimerUpdateRequest) -> Result<proto::Timer> {
        match self {
            Backend::Local(l) => {
                service::timer_update(&mut l.conn, &l.caller, req, TimerLimits::default())
            }
            Backend::Remote(r) => rpc!(r, timer_update, req, &[TIMERS, TIMERS_EDIT])
                .map_err(|e| missing_rpc(e, TIMERS_EDIT)),
        }
    }

    /// List or look up another namespace's entities through the server's
    /// Hub integration; only a server has one.
    pub async fn remote_directory(
        &mut self,
        req: proto::RemoteDirectoryRequest,
    ) -> Result<proto::RemoteDirectoryResponse> {
        match self {
            Backend::Local(_) => bail!(
                "remote directories need a BBS server with a Hub integration; a local board \
                 has none (configure one with `bbs init --server`)"
            ),
            Backend::Remote(r) => rpc!(r, remote_directory, req, &[REMOTE_DIRECTORY])
                .map_err(|e| missing_rpc(e, REMOTE_DIRECTORY)),
        }
    }

    /// Hub groups (D134), read through the server's Hub integration; a local
    /// board has none.
    pub async fn hub_groups(
        &mut self,
        req: proto::HubGroupsRequest,
    ) -> Result<proto::HubGroupsResponse> {
        match self {
            Backend::Local(_) => bail!(NO_HUB_GROUPS),
            Backend::Remote(r) => {
                rpc!(r, hub_groups, req, &[HUB_GROUPS]).map_err(|e| missing_rpc(e, HUB_GROUPS))
            }
        }
    }

    pub async fn hub_group(
        &mut self,
        req: proto::HubGroupRequest,
    ) -> Result<proto::HubGroupResponse> {
        match self {
            Backend::Local(_) => bail!(NO_HUB_GROUPS),
            Backend::Remote(r) => {
                rpc!(r, hub_group, req, &[HUB_GROUPS]).map_err(|e| missing_rpc(e, HUB_GROUPS))
            }
        }
    }

    pub async fn hub_group_history(
        &mut self,
        req: proto::HubGroupHistoryRequest,
    ) -> Result<proto::HubGroupHistoryResponse> {
        match self {
            Backend::Local(_) => bail!(NO_HUB_GROUPS),
            Backend::Remote(r) => rpc!(r, hub_group_history, req, &[HUB_GROUPS])
                .map_err(|e| missing_rpc(e, HUB_GROUPS)),
        }
    }

    /// What a reply or reply-all to a message would send (D138), without
    /// sending it. A local board has no Hub integration, so a reply-all
    /// whose group is elsewhere offers the plain reply.
    pub async fn plan_reply(
        &mut self,
        req: proto::PlanReplyRequest,
    ) -> Result<proto::PlanReplyResponse> {
        match self {
            Backend::Local(l) => service::replies::plan_here(&mut l.conn, &l.caller, &req),
            Backend::Remote(r) => rpc!(r, plan_reply, req, &[CC]).map_err(|e| missing_rpc(e, CC)),
        }
    }

    pub async fn hub_group_post(
        &mut self,
        req: proto::HubGroupPostRequest,
    ) -> Result<proto::HubGroupPostResponse> {
        match self {
            Backend::Local(_) => bail!(NO_HUB_GROUPS),
            Backend::Remote(r) => {
                // An older server would drop the cc and post anyway.
                let (caps, missing): (&[&str], _) = if req.cc.is_empty() {
                    (&[HUB_GROUPS], HUB_GROUPS)
                } else {
                    (&[HUB_GROUPS, CC], CC)
                };
                rpc!(r, hub_group_post, req, caps).map_err(|e| missing_rpc(e, missing))
            }
        }
    }

    /// Find (D130): this installation's namespace, and others through the
    /// server's Hub integration; a local board searches only its own.
    pub async fn find(&mut self, req: proto::FindRequest) -> Result<proto::FindResponse> {
        match self {
            Backend::Local(l) => service::find::find_here(&mut l.conn, &l.caller, &req),
            Backend::Remote(r) => rpc!(r, find, req, &[FIND]).map_err(|e| missing_rpc(e, FIND)),
        }
    }

    /// Read around a find hit's cursor in the namespace that returned it.
    pub async fn find_context(
        &mut self,
        req: proto::FindContextRequest,
    ) -> Result<proto::FindContextResponse> {
        match self {
            Backend::Local(l) => service::find::find_context_here(&mut l.conn, &l.caller, &req),
            Backend::Remote(r) => {
                rpc!(r, find_context, req, &[FIND]).map_err(|e| missing_rpc(e, FIND))
            }
        }
    }

    pub async fn rotate_agent_token(
        &mut self,
        req: proto::RetireRequest,
    ) -> Result<proto::RegisterResponse> {
        match self {
            Backend::Local(l) => service::rotate_agent_token(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => rpc!(r, rotate_agent_token, req, &[AGENT_TOKEN_ROTATE])
                .map_err(|e| missing_rpc(e, AGENT_TOKEN_ROTATE)),
        }
    }

    pub async fn read(&mut self, req: proto::ReadRequest) -> Result<proto::ReadResponse> {
        match self {
            Backend::Local(l) => service::read(&mut l.conn, &l.caller, req),
            Backend::Remote(r) if req.mailbox.is_some() => {
                rpc!(r, read, req, &["owner-attribution.v1", MAILBOXES])
                    .map_err(|e| missing_rpc(e, MAILBOXES))
            }
            Backend::Remote(r) => rpc!(r, read, req, &["owner-attribution.v1"]),
        }
    }

    pub async fn list_agents(
        &mut self,
        req: proto::ListAgentsRequest,
    ) -> Result<proto::ListAgentsResponse> {
        match self {
            Backend::Local(l) => service::list_agents(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => rpc!(r, list_agents, req),
        }
    }

    pub async fn bind_session(
        &mut self,
        req: proto::BindSessionRequest,
    ) -> Result<proto::BindSessionResponse> {
        match self {
            Backend::Local(l) => service::bind_session(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => rpc!(r, bind_session, req, &["human-token-sessions.v1"]),
        }
    }

    pub async fn session_agent(
        &mut self,
        req: proto::SessionAgentRequest,
    ) -> Result<proto::SessionAgentResponse> {
        match self {
            Backend::Local(l) => service::session_agent(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => rpc!(r, session_agent, req, &["human-token-sessions.v1"]),
        }
    }

    /// Watch the most recent `req.backlog` matching messages (humans only): the
    /// first snapshot comes at once, then one after every change. With
    /// `after_id`, each snapshot is instead the next batch after the cursor.
    /// Filters and the cursor require `feed-filter.v1`, and `with` also
    /// `feed-with.v1`, since an older server would ignore them; `require_filter` also requires it for a request that
    /// sets neither, so a caller about to follow by cursor fails up front.
    pub async fn watch_feed(
        &mut self,
        req: proto::FeedRequest,
        require_filter: bool,
    ) -> Result<FeedWatch<'_>> {
        Ok(match self {
            Backend::Local(local) => Watch::local(local, req),
            Backend::Remote(r) => {
                let capabilities: &[&str] = if req.sync {
                    &["owner-attribution.v1", "feed-filter.v1", FEED_SYNC]
                } else if req.with.is_some() {
                    &["owner-attribution.v1", "feed-filter.v1", "feed-with.v1"]
                } else if require_filter || feed_filtered(&req) {
                    &["owner-attribution.v1", "feed-filter.v1"]
                } else {
                    &["owner-attribution.v1"]
                };
                Watch::Remote(rpc!(r, watch_feed, req, capabilities)?)
            }
        })
    }

    /// Watch agent activity (humans only), as `watch_feed` watches messages.
    /// A server needs `agent-activity.v1`.
    pub async fn watch_activity(
        &mut self,
        req: proto::ActivityRequest,
    ) -> Result<ActivityWatch<'_>> {
        Ok(match self {
            Backend::Local(local) => Watch::local(local, req),
            Backend::Remote(r) => Watch::Remote(
                rpc!(r, watch_activity, req, &[AGENT_ACTIVITY])
                    .map_err(|e| missing_rpc(e, AGENT_ACTIVITY))?,
            ),
        })
    }

    pub async fn watch_agent_summary(&mut self) -> Result<SummaryWatch<'_>> {
        let req = proto::AgentSummaryRequest {};
        Ok(match self {
            Backend::Local(local) => Watch::local(local, req),
            Backend::Remote(r) => Watch::Remote(
                rpc!(r, watch_agent_summary, req, &[AGENT_SUMMARY])
                    .map_err(|e| missing_rpc(e, AGENT_SUMMARY))?,
            ),
        })
    }

    /// Watch the caller's restart barrier (humans only).
    pub async fn watch_agent_drain(&mut self) -> Result<DrainWatch<'_>> {
        let req = proto::AgentDrainWatchRequest {};
        Ok(match self {
            Backend::Local(local) => Watch::local(local, req),
            Backend::Remote(r) => Watch::Remote(
                rpc!(r, watch_agent_drain, req, &[AGENT_DRAIN_WATCH])
                    .map_err(|e| missing_rpc(e, AGENT_DRAIN_WATCH))?,
            ),
        })
    }

    pub async fn mark_seen(
        &mut self,
        req: proto::MarkSeenRequest,
    ) -> Result<proto::MarkSeenResponse> {
        match self {
            Backend::Local(l) => service::mark_seen(&mut l.conn, &l.caller, req),
            Backend::Remote(r) => {
                rpc!(r, mark_seen, req, &[AGENT_SUMMARY]).map_err(|e| missing_rpc(e, AGENT_SUMMARY))
            }
        }
    }

    /// Block until the caller has unread mail, in reply mailbox `mailbox` if
    /// set, then take it as `read` would. With `skip_notices`, notices are
    /// taken but neither returned nor waited for. One waiter per inbox or
    /// mailbox; a second fails immediately.
    pub async fn wait_for_mail(&mut self, req: proto::WaitRequest) -> Result<Vec<proto::Message>> {
        match self {
            Backend::Local(l) => l.wait_for_mail(req).await,
            Backend::Remote(r) => {
                let mut caps = vec!["owner-attribution.v1"];
                if req.mailbox.is_some() {
                    caps.push(MAILBOXES);
                }
                if req.skip_notices {
                    caps.push(SKIP_NOTICES);
                }
                let mut stream =
                    rpc!(r, wait_for_mail, req, &caps).map_err(|e| missing_rpc(e, MAILBOXES))?;
                // The server holds the inbox's wait from here on.
                tracing::debug!("waiting for mail");
                let mut msgs = Vec::new();
                while let Some(m) = stream.message().await.map_err(status_error)? {
                    msgs.push(m);
                }
                Ok(msgs)
            }
        }
    }
}

/// Whether the request sets any field a server without `feed-filter.v1` ignores.
fn feed_filtered(req: &proto::FeedRequest) -> bool {
    req.group.is_some()
        || req.from.is_some()
        || req.from_human.is_some()
        || req.since.is_some()
        || req.until.is_some()
        || req.mine
        || req.after_id.is_some()
}

pub type FeedWatch<'a> = Watch<'a, proto::FeedRequest>;
pub type ActivityWatch<'a> = Watch<'a, proto::ActivityRequest>;
pub type SummaryWatch<'a> = Watch<'a, proto::AgentSummaryRequest>;
pub type DrainWatch<'a> = Watch<'a, proto::AgentDrainWatchRequest>;

/// A watched query's snapshots: the feed's, or agent activity's.
pub enum Watch<'a, R: Watched> {
    /// Polls `data_version`, which changes only when another connection
    /// commits, and re-fetches after a change. In cursor mode it behaves like
    /// the server: it fetches again at once after a full batch and skips empty
    /// batches after the first.
    Local {
        local: &'a mut Local,
        req: R,
        seen: Option<i64>,
        /// Kept across calls, so a cancelled `next` does not poll early.
        next_poll: tokio::time::Instant,
        /// The last cursor batch was full: fetch again without waiting.
        drain: bool,
        /// A snapshot has been returned.
        sent: bool,
    },
    /// The server pushes a snapshot after every change (or cursor batch).
    Remote(tonic::Streaming<R::Snapshot>),
}

impl<'a, R: Watched> Watch<'a, R> {
    fn local(local: &'a mut Local, req: R) -> Watch<'a, R> {
        Watch::Local {
            local,
            req,
            seen: None,
            next_poll: tokio::time::Instant::now(),
            drain: false,
            sent: false,
        }
    }

    /// The next snapshot. Cancel-safe: dropping the future loses nothing.
    async fn snapshot(&mut self) -> Result<R::Snapshot>
    where
        R::Snapshot: prost::Message + Default,
    {
        match self {
            Watch::Local {
                local,
                req,
                seen,
                next_poll,
                drain,
                sent,
            } => loop {
                if !*drain {
                    tokio::time::sleep_until(*next_poll).await;
                    *next_poll = tokio::time::Instant::now() + FEED_POLL_INTERVAL;
                    let version = db::data_version(&local.conn)?;
                    if *seen == Some(version) {
                        continue;
                    }
                    *seen = Some(version);
                }
                let snapshot = R::fetch(&mut local.conn, &local.caller, req.clone())?;
                *drain = req.advance(&snapshot);
                if req.has_cursor() && R::is_empty(&snapshot) && *sent {
                    continue;
                }
                *sent = true;
                return Ok(snapshot);
            },
            Watch::Remote(stream) => match stream.message().await.map_err(status_error)? {
                Some(snapshot) => Ok(snapshot),
                None => Err(status_error(tonic::Status::unavailable(
                    "the server closed the stream",
                ))),
            },
        }
    }
}

impl FeedWatch<'_> {
    pub async fn next(&mut self) -> Result<Vec<proto::Message>> {
        Ok(self.next_snapshot().await?.messages)
    }

    /// The whole snapshot: in sync mode, with whether it is caught up and
    /// each message's agents.
    pub async fn next_snapshot(&mut self) -> Result<proto::FeedSnapshot> {
        self.snapshot().await
    }
}

impl ActivityWatch<'_> {
    pub async fn next(&mut self) -> Result<Vec<proto::Activity>> {
        Ok(self.snapshot().await?.events)
    }
}

impl SummaryWatch<'_> {
    /// The whole snapshot, with its private notes revision.
    pub async fn next_snapshot(&mut self) -> Result<proto::AgentSummarySnapshot> {
        self.snapshot().await
    }
}

impl DrainWatch<'_> {
    pub async fn next_snapshot(&mut self) -> Result<proto::AgentDrainResponse> {
        self.snapshot().await
    }
}

impl Local {
    async fn wait_for_mail(
        &mut self,
        proto::WaitRequest {
            limit,
            mailbox,
            skip_notices,
        }: proto::WaitRequest,
    ) -> Result<Vec<proto::Message>> {
        let me = service::whoami(&mut self.conn, &self.caller)?;
        let me = db::Principal {
            kind: match me.kind() {
                proto::Kind::Agent => db::Kind::Agent,
                _ => db::Kind::Human,
            },
            id: me.id,
            name: me.name,
        };
        if mailbox
            .as_deref()
            .is_some_and(|m| !service::is_mailbox_id(m))
        {
            bail!("invalid mailbox {mailbox:?}: use 1-128 letters, digits, '_' or '-'");
        }
        let _lock = lock_waiter(&me, mailbox.as_deref(), &self.dir)?;
        loop {
            let req = proto::ReadRequest {
                limit,
                mailbox: mailbox.clone(),
                ..Default::default()
            };
            let mut msgs = service::read(&mut self.conn, &self.caller, req)?.messages;
            if skip_notices && !msgs.is_empty() {
                msgs.retain(|m| !m.is_notice());
                if msgs.is_empty() {
                    // More mail may wait past the limit.
                    continue;
                }
            }
            if !msgs.is_empty() {
                return Ok(msgs);
            }
            // Another reader of the same inbox may win the race; keep waiting until we get mail.
            self.wait_for_unread(&me, mailbox.as_deref().unwrap_or(""))
                .await?;
        }
    }

    /// Block until the caller has unread mail. Never holds a transaction while idle:
    /// `PRAGMA data_version` changes only when another connection commits, so we
    /// poll it once a second and run the unread query only after a change.
    async fn wait_for_unread(&mut self, me: &db::Principal, run: &str) -> Result<()> {
        tracing::info!(reader = me.name, "waiting for mail");
        let mut seen_version = None;
        let mut last_touch = Instant::now();
        loop {
            // Our own writes leave data_version alone, so look again after one.
            if fire_local_timers(&mut self.conn) > 0 {
                seen_version = None;
            }
            let version = db::data_version(&self.conn)?;
            if seen_version != Some(version) {
                seen_version = Some(version);
                if me.kind == db::Kind::Agent && !db::agent_is_live(&self.conn, me.id)? {
                    bail!("{} was retired while waiting", me.name);
                }
                if db::has_unread(&self.conn, (me, run))? {
                    return Ok(());
                }
            }
            // A waiting agent is alive; keep it clear of stale-agent retirement.
            if last_touch.elapsed() >= WAIT_TOUCH_INTERVAL {
                service::whoami(&mut self.conn, &self.caller)?;
                last_touch = Instant::now();
            }
            tokio::time::sleep(WAIT_POLL_INTERVAL).await;
        }
    }
}

/// Allow one `read --wait` per inbox or reply mailbox, so waiters never race
/// for the same mail. The advisory lock lives beside the database; the OS
/// releases it when the process exits, so a leftover lock file is harmless.
/// `mailbox` must be a checked mailbox ID, which is safe in a file name.
fn lock_waiter(me: &db::Principal, mailbox: Option<&str>, dir: &Path) -> Result<std::fs::File> {
    let locks = dir.join("locks");
    std::fs::create_dir_all(&locks).with_context(|| format!("creating {}", locks.display()))?;
    let path = match mailbox {
        Some(mailbox) => locks.join(format!("{}-{}#{mailbox}.lock", me.kind.as_str(), me.id)),
        None => locks.join(format!("{}-{}.lock", me.kind.as_str(), me.id)),
    };
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => {
            bail!(
                "another `bbs read --wait` is already running for {}",
                me.name
            )
        }
        Err(std::fs::TryLockError::Error(err)) => {
            Err(err).with_context(|| format!("locking {}", path.display()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::convert::Infallible;
    use std::pin::Pin;
    use std::task::{Context as TaskContext, Poll};
    use tonic::body::Body;
    use tonic::codegen::{BoxFuture, Bytes, Service, http};

    #[test]
    fn status_conversion_retains_code_and_metadata() {
        for code in [
            tonic::Code::Unimplemented,
            tonic::Code::Unauthenticated,
            tonic::Code::Unavailable,
            tonic::Code::FailedPrecondition,
        ] {
            let mut original = tonic::Status::new(code, "test failure");
            original
                .metadata_mut()
                .insert("bbs-protocol-epoch", "3".parse().unwrap());
            let error = status_error(original);
            let status = error.downcast_ref::<tonic::Status>().unwrap();
            assert_eq!(status.code(), code);
            assert_eq!(status.metadata().get("bbs-protocol-epoch").unwrap(), "3");
            if code == tonic::Code::Unimplemented {
                assert!(
                    error
                        .to_string()
                        .contains("coordinate a client/server upgrade")
                );
            }
        }
        // A compatibility refusal names the version to upgrade to.
        let refusal = |hints: &[(&'static str, &str)]| {
            let mut status = tonic::Status::failed_precondition(
                "incompatible BBS protocol: this server requires epoch 3 (bbs.v2); upgrade the client and server together",
            );
            for (key, value) in hints {
                status.metadata_mut().insert(*key, value.parse().unwrap());
            }
            status_error(status).to_string()
        };
        let text = refusal(&[
            ("bbs-server-version", "0.25.0"),
            ("bbs-recommended-client-version", "0.25.1"),
        ]);
        assert!(
            text.ends_with("; the server recommends bbs 0.25.1: cargo install --locked bbs-cli --version '~0.25.1'"),
            "{text}"
        );
        let text = refusal(&[("bbs-server-version", "0.25.0")]);
        assert!(text.ends_with("; the server runs bbs 0.25.0"), "{text}");
        assert!(refusal(&[("bbs-server-version", "not semver")]).ends_with("together"));
    }

    struct PendingBody;
    impl http_body::Body for PendingBody {
        type Data = Bytes;
        type Error = Infallible;
        fn poll_frame(
            self: Pin<&mut Self>,
            _: &mut TaskContext<'_>,
        ) -> Poll<Option<Result<http_body::Frame<Bytes>, Infallible>>> {
            Poll::Pending
        }
    }

    #[derive(Clone, Default)]
    struct RecordingService(std::sync::Arc<std::sync::Mutex<Vec<(String, http::HeaderMap)>>>);
    impl tonic::server::NamedService for RecordingService {
        const NAME: &'static str = "bbs.v2.Bbs";
    }
    impl Service<http::Request<Body>> for RecordingService {
        type Response = http::Response<Body>;
        type Error = Infallible;
        type Future = BoxFuture<Self::Response, Self::Error>;
        fn poll_ready(&mut self, _: &mut TaskContext<'_>) -> Poll<Result<(), Infallible>> {
            Poll::Ready(Ok(()))
        }
        fn call(&mut self, req: http::Request<Body>) -> Self::Future {
            self.0
                .lock()
                .unwrap()
                .push((req.uri().path().to_owned(), req.headers().clone()));
            Box::pin(async { Ok(tonic::Status::failed_precondition("recorded").into_http()) })
        }
    }

    #[tokio::test]
    async fn backend_sends_required_capabilities_without_discovery_or_retries() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let recording = RecordingService::default();
        let observations = recording.0.clone();
        let server = tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(recording)
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
        );
        let remote = Remote::connect(&address.to_string(), Caller::default())
            .await
            .unwrap();
        let mut backend = Backend::Remote(remote);
        assert!(
            backend
                .ensure_human(proto::EnsureHumanRequest {
                    name: "test".into()
                })
                .await
                .is_err()
        );
        assert!(
            backend
                .register(proto::RegisterRequest {
                    name: Some("Named".into()),
                    ..Default::default()
                })
                .await
                .is_err()
        );
        assert!(
            backend
                .register(proto::RegisterRequest::default())
                .await
                .is_err()
        );
        assert!(backend.read(proto::ReadRequest::default()).await.is_err());
        assert!(
            backend
                .wait_for_mail(proto::WaitRequest::default())
                .await
                .is_err()
        );
        assert!(
            backend
                .wait_for_mail(proto::WaitRequest {
                    skip_notices: true,
                    ..Default::default()
                })
                .await
                .is_err()
        );
        let unfiltered = proto::FeedRequest {
            backlog: 10,
            ..Default::default()
        };
        assert!(backend.watch_feed(unfiltered, false).await.is_err());
        let filtered = proto::FeedRequest {
            backlog: 10,
            mine: true,
            ..Default::default()
        };
        assert!(backend.watch_feed(filtered, false).await.is_err());
        let with = proto::FeedRequest {
            backlog: 10,
            with: Some("Zed".into()),
            ..Default::default()
        };
        assert!(backend.watch_feed(with, false).await.is_err());
        let sync = proto::FeedRequest {
            backlog: 10,
            mine: true,
            after_id: Some(0),
            sync: true,
            ..Default::default()
        };
        assert!(backend.watch_feed(sync, false).await.is_err());
        assert!(
            backend
                .bind_session(proto::BindSessionRequest::default())
                .await
                .is_err()
        );
        assert!(
            backend
                .session_agent(proto::SessionAgentRequest::default())
                .await
                .is_err()
        );
        assert!(
            backend
                .group_delete(proto::GroupRequest::default())
                .await
                .is_err()
        );
        assert!(
            backend
                .group_register(proto::GroupRegisterRequest {
                    group: "acme".into(),
                    description: Some("Infra".into()),
                })
                .await
                .is_err()
        );
        assert!(
            backend
                .group_register(proto::GroupRegisterRequest::default())
                .await
                .is_err()
        );
        assert!(
            backend
                .group_describe(proto::GroupDescribeRequest::default())
                .await
                .is_err()
        );
        assert!(
            backend
                .list_blockers(proto::ListBlockersRequest::default())
                .await
                .is_err()
        );
        assert!(
            backend
                .list_blockers(proto::ListBlockersRequest {
                    mine: true,
                    ..Default::default()
                })
                .await
                .is_err()
        );
        for req in [
            proto::ListBlockersRequest {
                mine: true,
                closed_only: true,
                ..Default::default()
            },
            proto::ListBlockersRequest {
                before_closed_id: Some(9),
                ..Default::default()
            },
            proto::ListBlockersRequest {
                mine: true,
                order: proto::BlockerOrder::Newest as i32,
                ..Default::default()
            },
            proto::ListBlockersRequest {
                before_id: Some(9),
                ..Default::default()
            },
        ] {
            assert!(backend.list_blockers(req).await.is_err());
        }
        assert!(
            backend
                .get_blocker(proto::GetBlockerRequest::default())
                .await
                .is_err()
        );
        assert!(
            backend
                .put_blocker(proto::PutBlockerRequest::default())
                .await
                .is_err()
        );
        assert!(
            backend
                .answer_blocker(proto::AnswerBlockerRequest::default())
                .await
                .is_err()
        );
        assert!(
            backend
                .cancel_blocker(proto::CancelBlockerRequest::default())
                .await
                .is_err()
        );
        server.abort();
        assert!(
            backend
                .list_agent_notes(proto::ListAgentNotesRequest::default())
                .await
                .is_err()
        );
        assert!(
            backend
                .put_agent_note(proto::PutAgentNoteRequest {
                    agent_id: 1,
                    body: "x".into(),
                })
                .await
                .is_err()
        );
        for cc in [vec![], vec!["scout".to_string()]] {
            assert!(
                backend
                    .hub_group_post(proto::HubGroupPostRequest {
                        cc,
                        ..Default::default()
                    })
                    .await
                    .is_err()
            );
        }
        let expected = [
            ("EnsureHuman", None),
            ("Register", Some("named-agents.v1")),
            ("Register", None),
            ("Read", Some("owner-attribution.v1")),
            ("WaitForMail", Some("owner-attribution.v1")),
            ("WaitForMail", Some("owner-attribution.v1,skip-notices.v1")),
            ("WatchFeed", Some("owner-attribution.v1")),
            ("WatchFeed", Some("owner-attribution.v1,feed-filter.v1")),
            (
                "WatchFeed",
                Some("owner-attribution.v1,feed-filter.v1,feed-with.v1"),
            ),
            (
                "WatchFeed",
                Some("owner-attribution.v1,feed-filter.v1,feed-sync.v1"),
            ),
            ("BindSession", Some("human-token-sessions.v1")),
            ("SessionAgent", Some("human-token-sessions.v1")),
            ("GroupDelete", Some("group-archive.v1")),
            ("GroupRegister", Some("group-description.v1")),
            ("GroupRegister", None),
            ("GroupDescribe", Some("group-description.v1")),
            ("ListBlockers", Some("blockers.v1")),
            ("ListBlockers", Some("blockers-mine.v1")),
            ("ListBlockers", Some("blockers-closed-order.v1")),
            ("ListBlockers", Some("blockers-closed-order.v1")),
            ("ListBlockers", Some("blockers-order.v1")),
            ("ListBlockers", Some("blockers-order.v1")),
            ("GetBlocker", Some("blockers.v1")),
            ("PutBlocker", Some("blockers.v1")),
            ("AnswerBlocker", Some("blockers.v1")),
            ("CancelBlocker", Some("blockers.v1")),
            ("ListAgentNotes", Some("agent-notes.v1")),
            ("PutAgentNote", Some("agent-notes.v1")),
            ("HubGroupPost", Some("group-read.v1")),
            ("HubGroupPost", Some("group-read.v1,cc.v1")),
        ];
        let observed = observations.lock().unwrap();
        assert_eq!(
            observed.len(),
            expected.len(),
            "no preflight or automatic retry"
        );
        for ((path, headers), (method, capabilities)) in observed.iter().zip(expected) {
            assert_eq!(path, &format!("/bbs.v2.Bbs/{method}"));
            assert_eq!(headers["bbs-protocol-epoch"], "3");
            assert_eq!(headers["bbs-client-version"], crate::release::VERSION);
            assert_eq!(
                headers
                    .get("bbs-required-capabilities")
                    .map(|v| v.to_str().unwrap()),
                capabilities
            );
        }
    }

    #[derive(Clone)]
    struct UnimplementedService;
    impl tonic::server::NamedService for UnimplementedService {
        const NAME: &'static str = "bbs.v2.Bbs";
    }
    impl Service<http::Request<Body>> for UnimplementedService {
        type Response = http::Response<Body>;
        type Error = Infallible;
        type Future = BoxFuture<Self::Response, Self::Error>;
        fn poll_ready(&mut self, _: &mut TaskContext<'_>) -> Poll<Result<(), Infallible>> {
            Poll::Ready(Ok(()))
        }
        fn call(&mut self, _: http::Request<Body>) -> Self::Future {
            Box::pin(async { Ok(tonic::Status::unimplemented("").into_http()) })
        }
    }

    /// A v2 server that predates GroupDescribe answers UNIMPLEMENTED; the client
    /// must name the missing capability rather than blame the protocol epoch.
    #[tokio::test]
    async fn describe_against_older_server_names_the_missing_capability() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(UnimplementedService)
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
        );
        let remote = Remote::connect(&address.to_string(), Caller::default())
            .await
            .unwrap();
        let mut backend = Backend::Remote(remote);
        let error = backend
            .group_describe(proto::GroupDescribeRequest {
                group: "acme".into(),
                description: Some("Infra".into()),
            })
            .await
            .unwrap_err();
        let add_error = backend
            .group_add(proto::GroupAddRequest {
                group: "acme".into(),
                agents: vec!["Kai".into()],
            })
            .await
            .unwrap_err();
        let acl_error = backend
            .set_group_writer(proto::SetGroupWriterRequest {
                group: "acme".into(),
                agent: "Kai".into(),
                grant: true,
            })
            .await
            .unwrap_err();
        server.abort();
        assert_eq!(
            error.to_string(),
            "incompatible BBS server: required capability group-description.v1 is unavailable; upgrade the server or use a compatible client"
        );
        assert_eq!(
            error.downcast_ref::<tonic::Status>().unwrap().code(),
            tonic::Code::Unimplemented
        );
        assert_eq!(
            add_error.to_string(),
            "incompatible BBS server: required capability group-add.v1 is unavailable; upgrade the server or use a compatible client"
        );
        assert_eq!(
            acl_error.to_string(),
            "incompatible BBS server: required capability group-writers.v1 is unavailable; upgrade the server or use a compatible client"
        );
    }
    #[derive(Clone)]
    struct StalledInfo {
        send_headers: bool,
    }
    impl tonic::server::NamedService for StalledInfo {
        const NAME: &'static str = "bbs.v2.Bbs";
    }
    impl Service<http::Request<Body>> for StalledInfo {
        type Response = http::Response<Body>;
        type Error = Infallible;
        type Future = BoxFuture<Self::Response, Self::Error>;
        fn poll_ready(&mut self, _: &mut TaskContext<'_>) -> Poll<Result<(), Infallible>> {
            Poll::Ready(Ok(()))
        }
        fn call(&mut self, req: http::Request<Body>) -> Self::Future {
            assert_eq!(req.uri().path(), "/bbs.v2.Bbs/ServerInfo");
            let send_headers = self.send_headers;
            Box::pin(async move {
                if !send_headers {
                    return std::future::pending().await;
                }
                Ok(http::Response::builder()
                    .header("content-type", "application/grpc")
                    .body(Body::new(PendingBody))
                    .unwrap())
            })
        }
    }

    #[tokio::test]
    async fn discovery_deadline_includes_headers_and_body() {
        for send_headers in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(
                tonic::transport::Server::builder()
                    .add_service(StalledInfo { send_headers })
                    .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
            );
            let remote = Remote::connect(&address.to_string(), Caller::default())
                .await
                .unwrap();
            let mut backend = Backend::Remote(remote);
            let result = tokio::time::timeout(Duration::from_secs(4), backend.server_info()).await;
            server.abort();
            let error = result
                .expect("discovery deadline must include a stalled response body")
                .unwrap_err();
            let code = error.downcast_ref::<tonic::Status>().unwrap().code();
            // Tonic may expire the transmitted grpc-timeout first while waiting for headers.
            assert!(
                matches!(code, tonic::Code::DeadlineExceeded | tonic::Code::Cancelled),
                "{error:#}"
            );
        }
    }
}
