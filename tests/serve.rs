//! Drive `bbs serve` over gRPC with the generated client.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use tokio::sync::mpsc::UnboundedReceiver;

use tonic::Request;
use tonic::transport::Channel;
use tonic_health::pb::{
    HealthCheckRequest, health_check_response::ServingStatus, health_client::HealthClient,
};

use bbs_core::proto;

use proto::bbs_client::BbsClient;

type Client = BbsClient<
    tonic::service::interceptor::InterceptedService<
        Channel,
        fn(Request<()>) -> Result<Request<()>, tonic::Status>,
    >,
>;

fn with_contract(mut req: Request<()>) -> Result<Request<()>, tonic::Status> {
    req.metadata_mut()
        .insert("bbs-protocol-epoch", "3".parse().unwrap());
    req.metadata_mut().insert(
        "bbs-client-version",
        env!("CARGO_PKG_VERSION").parse().unwrap(),
    );
    req.metadata_mut().insert(
        "bbs-required-capabilities",
        "named-agents.v1,owner-attribution.v1,human-token-sessions.v1"
            .parse()
            .unwrap(),
    );
    Ok(req)
}

struct Server {
    child: Child,
    home: PathBuf,
    addr: String,
}

impl Server {
    fn start(test: &str) -> Server {
        Self::start_mode(test, false)
    }

    fn start_mode(test: &str, protected: bool) -> Server {
        Self::start_options(test, protected, &[])
    }

    fn start_options(test: &str, protected: bool, args: &[&str]) -> Server {
        Self::launch(test, protected, args, None).0
    }

    /// Start with tracing for `filter` on stderr, whose lines arrive on the
    /// receiver.
    fn start_traced(test: &str, filter: &str) -> (Server, UnboundedReceiver<String>) {
        let (server, lines) = Self::launch(test, false, &[], Some(filter));
        (server, lines.unwrap())
    }

    fn launch(
        test: &str,
        protected: bool,
        args: &[&str],
        filter: Option<&str>,
    ) -> (Server, Option<UnboundedReceiver<String>>) {
        let home = std::env::temp_dir().join(format!("bbs-serve-{}-{test}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_bbs"));
        command
            .args(["serve", "--listen", "127.0.0.1:0"])
            .args(args);
        if protected {
            command.arg("--require-human-token");
        }
        if let Some(filter) = filter {
            command
                .env("BBS_LOG_STDERR", "1")
                .env("BBS_LOG", filter)
                .stderr(Stdio::piped());
        }
        let mut child = command
            .env("HOME", &home)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let lines = child.stderr.take().map(stderr_lines);
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let addr = line
            .trim()
            .rsplit(' ')
            .next()
            .expect("listening line")
            .to_string();
        (Server { child, home, addr }, lines)
    }

    async fn raw_client(&self) -> BbsClient<Channel> {
        BbsClient::connect(format!("http://{}", self.addr))
            .await
            .unwrap()
    }

    async fn client(&self) -> Client {
        let channel = Channel::from_shared(format!("http://{}", self.addr))
            .unwrap()
            .connect()
            .await
            .unwrap();
        BbsClient::with_interceptor(channel, with_contract as fn(_) -> _)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

/// The lines of a child's stderr, read on a thread.
fn stderr_lines(stderr: std::process::ChildStderr) -> UnboundedReceiver<String> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines() {
            let Ok(line) = line else { return };
            if tx.send(line).is_err() {
                return;
            }
        }
    });
    rx
}

/// Read `lines` into `seen` up to one containing `text`.
async fn line_with(lines: &mut UnboundedReceiver<String>, seen: &mut Vec<String>, text: &str) {
    let found = tokio::time::timeout(Duration::from_secs(20), async {
        while let Some(line) = lines.recv().await {
            let found = line.contains(text);
            seen.push(line);
            if found {
                return true;
            }
        }
        false
    });
    assert!(
        found.await.unwrap_or(false),
        "no {text:?} on stderr: {seen:#?}"
    );
}

fn as_agent<T>(token: &str, msg: T) -> Request<T> {
    let mut req = Request::new(msg);
    req.metadata_mut()
        .insert("bbs-token", token.parse().unwrap());
    req
}

fn as_human<T>(name: &str, msg: T) -> Request<T> {
    let mut req = Request::new(msg);
    req.metadata_mut()
        .insert("bbs-human", name.parse().unwrap());
    req
}

fn contract<T>(msg: T) -> Request<T> {
    let mut req = Request::new(msg);
    req.metadata_mut()
        .insert("bbs-protocol-epoch", "3".parse().unwrap());
    req.metadata_mut().insert(
        "bbs-client-version",
        env!("CARGO_PKG_VERSION").parse().unwrap(),
    );
    req
}

#[tokio::test]
async fn incompatible_requests_do_not_touch_state_or_claim_stream_slots() {
    let server = Server::start("protocol-effects");
    let mut client = server.client().await;
    let agent = register(&mut client).await;
    client
        .send(as_human(
            "will",
            proto::SendRequest {
                cc: Vec::new(),
                to: agent.name.clone(),
                body: "unread".into(),
                control: None,
                reply_to: None,
                not_to_owner: false,
                mailbox: None,
                new_mailbox: false,
                request_key: None,
            },
        ))
        .await
        .unwrap();
    let db = rusqlite::Connection::open(server.home.join(".local/state/bbs/bbs.db")).unwrap();
    db.execute(
        "UPDATE humans SET active_at = '2001-01-01T00:00:00.000000Z'",
        [],
    )
    .unwrap();
    let before: String = db
        .query_row(
            "SELECT active_at FROM humans WHERE name = 'will'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let mut raw = server.raw_client().await;
    let err = raw
        .ensure_human(proto::EnsureHumanRequest {
            name: "intruder".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::FailedPrecondition);
    assert_eq!(err.metadata().get("bbs-protocol-epoch").unwrap(), "3");
    let mut request = contract(proto::RegisterRequest {
        name: Some("MustNotExist".into()),
        ..Default::default()
    });
    request
        .metadata_mut()
        .insert("bbs-human", "will".parse().unwrap());
    request.metadata_mut().insert(
        "bbs-required-capabilities",
        "named-agents.v1,unknown.v1".parse().unwrap(),
    );
    assert!(
        raw.register(request)
            .await
            .unwrap_err()
            .message()
            .contains("unknown.v1")
    );
    assert!(
        raw.watch_feed(as_human(
            "will",
            proto::FeedRequest {
                backlog: 10,
                ..Default::default()
            }
        ))
        .await
        .is_err()
    );
    assert!(
        raw.wait_for_mail(as_agent(
            &agent.token,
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
        raw.read(as_agent(&agent.token, proto::ReadRequest::default()))
            .await
            .is_err()
    );
    assert!(
        raw.bind_session(proto::BindSessionRequest {
            harness: "test".into(),
            session_id: "rejected".into(),
            token: agent.token.clone()
        })
        .await
        .is_err()
    );
    let after: String = db
        .query_row(
            "SELECT active_at FROM humans WHERE name = 'will'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(before, after);
    for query in [
        "SELECT COUNT(*) FROM humans WHERE name = 'intruder'",
        "SELECT COUNT(*) FROM agents WHERE name = 'MustNotExist'",
        "SELECT COUNT(*) FROM sessions WHERE session_id = 'rejected'",
    ] {
        assert_eq!(db.query_row(query, [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    }
    let response = client
        .wait_for_mail(as_agent(
            &agent.token,
            proto::WaitRequest {
                limit: None,
                mailbox: None,
                skip_notices: false,
            },
        ))
        .await
        .unwrap();
    assert_eq!(
        response.metadata().get("bbs-server-version").unwrap(),
        env!("CARGO_PKG_VERSION")
    );
    let mut stream = response.into_inner();
    assert_eq!(stream.message().await.unwrap().unwrap().body, "unread");
    assert!(stream.message().await.unwrap().is_none());
    // The server sends hints as soon as an idle stream opens, without waiting for mail.
    let idle = client
        .wait_for_mail(as_agent(
            &agent.token,
            proto::WaitRequest {
                limit: None,
                mailbox: None,
                skip_notices: false,
            },
        ))
        .await
        .unwrap();
    assert_eq!(idle.metadata().get("bbs-protocol-epoch").unwrap(), "3");
}

#[tokio::test]
async fn minimum_policy_preserves_public_diagnostics_and_error_hints() {
    let server = Server::start_options(
        "protocol-minimum",
        false,
        &[
            "--minimum-client-version",
            "9999.0.0",
            "--recommended-client-version",
            "9999.1.0",
        ],
    );
    let mut raw = server.raw_client().await;
    let info = raw.server_info(proto::Empty {}).await.unwrap().into_inner();
    assert_eq!(info.protocol_epoch, Some(3));
    assert_eq!(info.release.unwrap().version, env!("CARGO_PKG_VERSION"));
    assert_eq!(info.minimum_client_version.as_deref(), Some("9999.0.0"));
    assert_eq!(info.recommended_client_version.as_deref(), Some("9999.1.0"));
    let mut client = server.client().await;
    let rejected = client
        .ensure_human(proto::EnsureHumanRequest { name: "old".into() })
        .await
        .unwrap_err();
    assert!(rejected.message().contains("upgrade the client"));
    assert_eq!(
        rejected
            .metadata()
            .get("bbs-minimum-client-version")
            .unwrap(),
        "9999.0.0"
    );
    let mut req = contract(proto::EnsureHumanRequest { name: "new".into() });
    req.metadata_mut()
        .insert("bbs-client-version", "9999.0.0".parse().unwrap());
    raw.ensure_human(req).await.unwrap();
    let mut health = HealthClient::new(
        Channel::from_shared(format!("http://{}", server.addr))
            .unwrap()
            .connect()
            .await
            .unwrap(),
    );
    assert_eq!(
        health
            .check(HealthCheckRequest {
                service: "bbs.v2.Bbs".into()
            })
            .await
            .unwrap()
            .into_inner()
            .status(),
        ServingStatus::Serving
    );
}

#[tokio::test]
async fn legacy_service_is_unimplemented_without_mutation() {
    let server = Server::start("legacy-protocol");
    let channel = Channel::from_shared(format!("http://{}", server.addr))
        .unwrap()
        .connect()
        .await
        .unwrap();
    let mut grpc = tonic::client::Grpc::new(channel);
    grpc.ready().await.unwrap();
    let response: Result<tonic::Response<proto::RegisterResponse>, _> = grpc
        .unary(
            as_human(
                "will",
                proto::RegisterRequest {
                    name: Some("Legacy".into()),
                    ..Default::default()
                },
            ),
            tonic::codegen::http::uri::PathAndQuery::from_static("/bbs.v1.Bbs/Register"),
            tonic_prost::ProstCodec::default(),
        )
        .await;
    assert_eq!(response.unwrap_err().code(), tonic::Code::Unimplemented);
    let db = rusqlite::Connection::open(server.home.join(".local/state/bbs/bbs.db")).unwrap();
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM agents", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
}

async fn register(client: &mut Client) -> proto::RegisterResponse {
    register_as(client, "will", None).await
}

async fn register_as(
    client: &mut Client,
    human: &str,
    name: Option<&str>,
) -> proto::RegisterResponse {
    client
        .ensure_human(proto::EnsureHumanRequest { name: human.into() })
        .await
        .unwrap();
    let req = proto::RegisterRequest {
        // Registration requires a name; default to a fresh one.
        name: Some(name.map(str::to_string).unwrap_or_else(|| {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            format!("Agent{n}")
        })),
        note: Some("testing".into()),
        pwd: "/tmp".into(),
        hostname: "test".into(),
    };
    client
        .register(as_human(human, req))
        .await
        .unwrap()
        .into_inner()
}

#[tokio::test]
async fn serve_round_trip_and_wait_for_mail() {
    let server = Server::start("round-trip");
    let mut client = server.client().await;

    let created = client
        .ensure_human(proto::EnsureHumanRequest {
            name: "will".into(),
        })
        .await
        .unwrap()
        .into_inner()
        .created;
    assert!(created);
    let group = proto::GroupRequest {
        group: "@acme".into(),
    };
    let register = proto::GroupRegisterRequest {
        group: "@acme".into(),
        description: Some("Acme work".into()),
    };
    client
        .group_register(as_human("will", register))
        .await
        .unwrap();

    // The server refuses a registration without a name, as old clients sent.
    for name in [None, Some(String::new())] {
        let req = proto::RegisterRequest {
            name,
            ..Default::default()
        };
        let status = client.register(as_human("will", req)).await.unwrap_err();
        assert_eq!(status.code(), tonic::Code::FailedPrecondition);
        assert!(
            status.message().starts_with("an agent name is required"),
            "{status:?}"
        );
    }

    let a = register_as(&mut client, "will", Some("Jeffrey")).await;
    let b = register_as(&mut client, "ada", None).await;
    assert_eq!(a.name, "Jeffrey");
    for agent in [&a, &b] {
        let joined = client
            .group_join(as_agent(&agent.token, group.clone()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!((joined.group.as_str(), joined.joined), ("acme", true));
    }
    let groups = client
        .group_list(as_agent(&b.token, proto::Empty {}))
        .await
        .unwrap()
        .into_inner()
        .groups;
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].description.as_deref(), Some("Acme work"));
    let me = client
        .whoami(as_agent(&b.token, proto::Empty {}))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(me.name, b.name);
    let agents = client
        .list_agents(as_agent(&b.token, proto::ListAgentsRequest { all: false }))
        .await
        .unwrap()
        .into_inner()
        .agents;
    let sender = agents.iter().find(|agent| agent.name == a.name).unwrap();
    assert_eq!(sender.name, "Jeffrey");
    assert_eq!(sender.owner.as_deref(), Some("will"));

    // Errors carry the service's message text.
    let err = client
        .send(as_agent(
            &a.token,
            proto::SendRequest {
                cc: Vec::new(),
                to: "nobody".into(),
                body: "hi".into(),
                control: None,
                reply_to: None,
                not_to_owner: false,
                mailbox: None,
                new_mailbox: false,
                request_key: None,
            },
        ))
        .await
        .unwrap_err();
    assert!(
        err.message().contains("no such agent or human: nobody"),
        "{err}"
    );

    // B waits; a second waiter on the same inbox is refused.
    let mut waiter = client
        .wait_for_mail(as_agent(
            &b.token,
            proto::WaitRequest {
                limit: None,
                mailbox: None,
                skip_notices: false,
            },
        ))
        .await
        .unwrap()
        .into_inner();
    let err = client
        .wait_for_mail(as_agent(
            &b.token,
            proto::WaitRequest {
                limit: None,
                mailbox: None,
                skip_notices: false,
            },
        ))
        .await
        .unwrap_err();
    assert!(err.message().contains("already running"), "{err}");
    let early = tokio::time::timeout(Duration::from_millis(300), waiter.message()).await;
    assert!(early.is_err(), "waiter returned before any mail was sent");

    let sent = client
        .send(as_agent(
            &a.token,
            proto::SendRequest {
                cc: Vec::new(),
                to: b.name.clone(),
                body: "wake up".into(),
                control: None,
                reply_to: None,
                not_to_owner: false,
                mailbox: None,
                new_mailbox: false,
                request_key: None,
            },
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(sent.to, b.name);

    let got = tokio::time::timeout(Duration::from_secs(5), waiter.message())
        .await
        .expect("waiter woke")
        .unwrap()
        .expect("one message");
    assert_eq!(got.body, "wake up");
    assert_eq!(got.from_name, a.name);
    assert_eq!(got.from_owner.as_deref(), Some("will"));
    assert_eq!(got.reader_owner.as_deref(), Some("ada"));
    assert_eq!(got.to_name.as_deref(), Some(b.name.as_str()));
    let end = tokio::time::timeout(Duration::from_secs(5), waiter.message())
        .await
        .expect("stream ends")
        .unwrap();
    assert!(end.is_none(), "stream should end after delivering");

    // The mail was taken; the slot is free again.
    let unread = client
        .read(as_agent(&b.token, proto::ReadRequest::default()))
        .await
        .unwrap()
        .into_inner();
    assert!(unread.messages.is_empty());
    client
        .wait_for_mail(as_agent(
            &b.token,
            proto::WaitRequest {
                limit: None,
                mailbox: None,
                skip_notices: false,
            },
        ))
        .await
        .unwrap();
}

#[tokio::test]
async fn waiter_slot_is_released_on_disconnect_and_retirement_ends_wait() {
    let (server, mut traced) = Server::start_traced("slot", "bbs_server::serve=debug");
    let mut client = server.client().await;
    let a = register(&mut client).await;

    let waiter = client
        .wait_for_mail(as_agent(
            &a.token,
            proto::WaitRequest {
                limit: None,
                mailbox: None,
                skip_notices: false,
            },
        ))
        .await
        .unwrap()
        .into_inner();
    drop(waiter);
    // The server notices the dropped stream and frees the slot.
    line_with(&mut traced, &mut Vec::new(), "released a mail wait").await;
    let mut waiter = client
        .wait_for_mail(as_agent(
            &a.token,
            proto::WaitRequest {
                limit: None,
                mailbox: None,
                skip_notices: false,
            },
        ))
        .await
        .expect("slot released after disconnect")
        .into_inner();

    client
        .bye(as_agent(&a.token, proto::Empty {}))
        .await
        .unwrap();
    let err = tokio::time::timeout(Duration::from_secs(5), waiter.message())
        .await
        .expect("waiter ended")
        .unwrap_err();
    // Retirement can be observed by the liveness check or by the
    // authenticated read after that check. Both must end the stream.
    assert!(
        (err.code() == tonic::Code::FailedPrecondition
            && err.message().contains("retired while waiting"))
            || (err.code() == tonic::Code::Unauthenticated
                && err.message() == "unknown or retired token; run `bbs register`"),
        "{err}"
    );
}

#[tokio::test]
async fn watch_feed_snapshots_on_change_for_humans_only() {
    let server = Server::start("feed");
    let mut client = server.client().await;
    client
        .ensure_human(proto::EnsureHumanRequest {
            name: "will".into(),
        })
        .await
        .unwrap();
    let a = register(&mut client).await;

    let err = client
        .watch_feed(as_agent(
            &a.token,
            proto::FeedRequest {
                backlog: 10,
                ..Default::default()
            },
        ))
        .await
        .unwrap_err();
    assert!(err.message().contains("humans only"), "{err}");

    let mut feed = client
        .watch_feed(as_human(
            "will",
            proto::FeedRequest {
                backlog: 10,
                ..Default::default()
            },
        ))
        .await
        .unwrap()
        .into_inner();
    let first = feed.message().await.unwrap().unwrap();
    assert!(first.messages.is_empty());

    client
        .send(as_human(
            "will",
            proto::SendRequest {
                cc: Vec::new(),
                to: a.name.clone(),
                body: "hello".into(),
                control: None,
                reply_to: None,
                not_to_owner: false,
                mailbox: None,
                new_mailbox: false,
                request_key: None,
            },
        ))
        .await
        .unwrap();
    let next = tokio::time::timeout(Duration::from_secs(5), feed.message())
        .await
        .expect("feed updated")
        .unwrap()
        .unwrap();
    assert_eq!(next.messages.len(), 1);
    assert_eq!(next.messages[0].to_name.as_deref(), Some(a.name.as_str()));
    assert_eq!(next.messages[0].read_at, None);
}

#[tokio::test]
async fn humans_mark_an_agents_mail_read_and_only_a_change_refreshes_feeds() {
    let server = Server::start("mark-read");
    let mut client = server.client().await;
    client
        .ensure_human(proto::EnsureHumanRequest {
            name: "will".into(),
        })
        .await
        .unwrap();
    let a = register(&mut client).await;
    let mut feed = client
        .watch_feed(as_human(
            "will",
            proto::FeedRequest {
                backlog: 10,
                with: Some(a.name.clone()),
                ..Default::default()
            },
        ))
        .await
        .unwrap()
        .into_inner();
    let mut next = async || {
        tokio::time::timeout(Duration::from_secs(5), feed.message())
            .await
            .expect("feed updated")
            .unwrap()
            .unwrap()
            .messages
    };
    assert!(next().await.is_empty());
    let send = |body: &str| {
        as_agent(
            &a.token,
            proto::SendRequest {
                cc: Vec::new(),
                to: "will".into(),
                body: body.into(),
                control: None,
                reply_to: None,
                not_to_owner: false,
                mailbox: None,
                new_mailbox: false,
                request_key: None,
            },
        )
    };
    client.send(send("first")).await.unwrap();
    let unread = next().await;
    assert_eq!(unread[0].to_name.as_deref(), Some("will"));
    assert_eq!(unread[0].read_at, None);

    let mark = || {
        as_human(
            "will",
            proto::MarkReadRequest {
                from: a.name.clone(),
                mailbox: None,
            },
        )
    };
    assert_eq!(
        client.mark_read(mark()).await.unwrap().into_inner().count,
        1
    );
    assert!(next().await[0].read_at.is_some());
    // Nothing left to mark: no refresh, so the next snapshot is the next send.
    assert_eq!(
        client.mark_read(mark()).await.unwrap().into_inner().count,
        0
    );
    client.send(send("second")).await.unwrap();
    let after = next().await;
    assert_eq!(after.len(), 2, "{after:?}");
    assert_eq!(after[1].body, "second");
}

#[tokio::test]
async fn agent_summaries_stream_what_a_human_has_yet_to_read_or_see() {
    let server = Server::start("summary");
    let mut client = server.client().await;
    client
        .ensure_human(proto::EnsureHumanRequest {
            name: "will".into(),
        })
        .await
        .unwrap();
    let a = register(&mut client).await;
    let refused = client
        .watch_agent_summary(as_agent(&a.token, proto::AgentSummaryRequest {}))
        .await
        .unwrap_err();
    assert!(refused.message().contains("humans only"), "{refused}");
    let mut summaries = client
        .watch_agent_summary(as_human("will", proto::AgentSummaryRequest {}))
        .await
        .unwrap()
        .into_inner();
    let mut next = async || {
        tokio::time::timeout(Duration::from_secs(10), summaries.message())
            .await
            .expect("a summary")
            .unwrap()
            .unwrap()
            .agents
    };
    // Every live agent is listed, with zeros when nothing is unread or unseen.
    let s = next().await;
    assert_eq!(s.len(), 1, "{s:?}");
    assert_eq!((s[0].unread_messages, s[0].unseen_stream), (0, 0), "{s:?}");
    assert_eq!(s[0].last_human_conversation_at, None, "{s:?}");

    let dm = proto::SendRequest {
        cc: Vec::new(),
        to: "will".into(),
        body: "a question".into(),
        control: None,
        reply_to: None,
        not_to_owner: false,
        mailbox: None,
        new_mailbox: false,
        request_key: None,
    };
    client.send(as_agent(&a.token, dm)).await.unwrap();
    let s = next().await;
    assert_eq!((s[0].unread_messages, s[0].unseen_stream), (1, 0), "{s:?}");
    let asked = s[0]
        .last_human_conversation_at
        .clone()
        .expect("a conversation");

    // A change that leaves the summary as it was sends nothing, so the next
    // summary is the activity's.
    let status = proto::SetStatusRequest {
        text: "busy".into(),
    };
    client.set_status(as_agent(&a.token, status)).await.unwrap();
    let events = tokio_stream::iter(vec![proto::ActivityEvent {
        record: r#"{"ts":"2026-10-16T12:00:00Z","event":"text"}"#.into(),
        output: None,
    }]);
    client
        .post_activity(as_agent(&a.token, events))
        .await
        .unwrap();
    let s = next().await;
    assert_eq!((s[0].unread_messages, s[0].unseen_stream), (1, 1), "{s:?}");

    let seen = proto::MarkSeenRequest {
        agent: a.name.clone(),
        through_id: i64::MAX,
    };
    let moved = client.mark_seen(as_human("will", seen)).await.unwrap();
    assert!(moved.into_inner().moved);
    let s = next().await;
    assert_eq!((s[0].unread_messages, s[0].unseen_stream), (1, 0), "{s:?}");

    // A human's reply is a newer conversation, and the summary says so live.
    let reply = proto::SendRequest {
        cc: Vec::new(),
        to: a.name.clone(),
        body: "an answer".into(),
        control: None,
        reply_to: None,
        not_to_owner: false,
        mailbox: None,
        new_mailbox: false,
        request_key: None,
    };
    client.send(as_human("will", reply)).await.unwrap();
    let s = next().await;
    let answered = s[0]
        .last_human_conversation_at
        .clone()
        .expect("a conversation");
    assert!(answered > asked, "{s:?}");
}

#[tokio::test]
async fn keyed_sends_are_advertised_and_sent_once() {
    let server = Server::start("send-key");
    let mut client = server.client().await;
    let info = client
        .server_info(proto::Empty {})
        .await
        .unwrap()
        .into_inner();
    assert!(info.capabilities.iter().any(|c| c == "send-request-key.v1"));
    let agent = register(&mut client).await;
    let send = |body: &str, key: &str| {
        let mut req = as_agent(
            &agent.token,
            proto::SendRequest {
                to: "will".into(),
                body: body.into(),
                request_key: Some(key.into()),
                ..Default::default()
            },
        );
        req.metadata_mut().insert(
            "bbs-required-capabilities",
            "send-request-key.v1".parse().unwrap(),
        );
        req
    };
    let first = client
        .send(send("notice", "n-1"))
        .await
        .unwrap()
        .into_inner();
    let again = client
        .send(send("notice", "n-1"))
        .await
        .unwrap()
        .into_inner();
    assert!(!first.replayed && again.replayed && again.id == first.id);
    let conflict = client.send(send("other", "n-1")).await.unwrap_err();
    // As AutoReply's: the key's request is a precondition.
    assert_eq!(conflict.code(), tonic::Code::FailedPrecondition);
    assert!(conflict.message().contains("different send"));

    // Two callers racing one key: both get the same message, sent once.
    let mut a = server.client().await;
    let mut b = server.client().await;
    let (x, y) = tokio::join!(a.send(send("raced", "race")), b.send(send("raced", "race")));
    let (x, y) = (x.unwrap().into_inner(), y.unwrap().into_inner());
    assert_eq!(x.id, y.id);
    assert!(x.replayed != y.replayed);
    let mail = client
        .read(as_human("will", proto::ReadRequest::default()))
        .await
        .unwrap()
        .into_inner();
    let bodies: Vec<_> = mail.messages.iter().map(|m| m.body.as_str()).collect();
    assert_eq!(bodies, ["notice", "raced"]);
}

#[tokio::test]
async fn auto_replies_are_advertised_deduped_and_owned() {
    let server = Server::start("auto-reply");
    let mut client = server.client().await;
    let info = client
        .server_info(proto::Empty {})
        .await
        .unwrap()
        .into_inner();
    assert!(info.capabilities.iter().any(|c| c == "auto-reply.v1"));
    let agent = register(&mut client).await;
    let req = proto::AutoReplyRequest {
        key: "run-7".into(),
        body: "turn finished".into(),
        reply_to: None,
    };
    let first = client
        .auto_reply(as_agent(&agent.token, req.clone()))
        .await
        .unwrap()
        .into_inner();
    assert!(!first.replayed);
    // The agent's own identity carries the server-resolved owner.
    let me = client
        .whoami(as_agent(&agent.token, proto::Empty {}))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(me.owner.as_deref(), Some("will"));
    // A retry after a lost reply returns the same message, unmarked as new.
    let again = client
        .auto_reply(as_agent(&agent.token, req))
        .await
        .unwrap()
        .into_inner();
    assert!(again.replayed && again.id == first.id);
    // A conflicting body under the same key is rejected.
    let conflict = client
        .auto_reply(as_agent(
            &agent.token,
            proto::AutoReplyRequest {
                key: "run-7".into(),
                body: "different".into(),
                reply_to: None,
            },
        ))
        .await
        .unwrap_err();
    assert_eq!(conflict.code(), tonic::Code::FailedPrecondition);
    // The owner got exactly one copy, marked as an auto-reply.
    let mail = client
        .read(as_human("will", proto::ReadRequest::default()))
        .await
        .unwrap()
        .into_inner();
    let auto: Vec<_> = mail
        .messages
        .iter()
        .filter(|m| m.auto_reply == Some(true))
        .collect();
    assert_eq!(auto.len(), 1);
    assert_eq!(auto[0].id, first.id);

    // Two callers racing one delivery key: both get the same message, and it
    // was delivered once.
    let req = proto::AutoReplyRequest {
        key: "race-1".into(),
        body: "raced".into(),
        reply_to: None,
    };
    let mut second = client.clone();
    let (a, b) = tokio::join!(
        client.auto_reply(as_agent(&agent.token, req.clone())),
        second.auto_reply(as_agent(&agent.token, req)),
    );
    let (a, b) = (a.unwrap().into_inner(), b.unwrap().into_inner());
    assert_eq!(a.id, b.id);
    assert_ne!(a.replayed, b.replayed);
    let mail = client
        .read(as_human("will", proto::ReadRequest::default()))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        mail.messages.iter().filter(|m| m.body == "raced").count(),
        1
    );
}

#[tokio::test]
async fn group_deliveries_opt_in_over_the_wire_and_follow_live() {
    let server = Server::start("conversation-group-feed");
    let mut client = server.client().await;
    let agent = register_as(&mut client, "will", Some("Mateo")).await;
    client
        .group_register(as_human(
            "will",
            proto::GroupRegisterRequest {
                group: "crew".into(),
                description: None,
            },
        ))
        .await
        .unwrap();
    client
        .group_join(as_agent(
            &agent.token,
            proto::GroupRequest {
                group: "crew".into(),
            },
        ))
        .await
        .unwrap();
    let req = proto::FeedRequest {
        backlog: 100,
        with: Some(agent.name.clone()),
        ..Default::default()
    };
    let mut old = client
        .watch_feed(as_human("will", req.clone()))
        .await
        .unwrap()
        .into_inner();
    let mut enriched = client
        .watch_feed(as_human(
            "will",
            proto::FeedRequest {
                include_group_deliveries: true,
                ..req.clone()
            },
        ))
        .await
        .unwrap()
        .into_inner();
    // A membership notice sent by the watched agent occurs in both branches
    // of the expanded union but still appears exactly once.
    let initial = enriched.message().await.unwrap().unwrap();
    assert_eq!(initial.messages.len(), 1);
    assert_eq!(old.message().await.unwrap().unwrap().messages.len(), 1);
    client
        .send(as_human(
            "will",
            proto::SendRequest {
                cc: Vec::new(),
                to: "@crew".into(),
                body: "received group text".into(),
                control: None,
                reply_to: None,
                not_to_owner: false,
                mailbox: None,
                new_mailbox: false,
                request_key: None,
            },
        ))
        .await
        .unwrap();
    let live = tokio::time::timeout(Duration::from_secs(5), enriched.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let message = live
        .messages
        .iter()
        .find(|m| m.body == "received group text")
        .unwrap();
    assert_eq!(message.to_group.as_deref(), Some("crew"));
    let old_snapshot = client
        .watch_feed(as_human("will", req.clone()))
        .await
        .unwrap()
        .into_inner()
        .message()
        .await
        .unwrap()
        .unwrap();
    assert!(!old_snapshot.messages.iter().any(|m| m.id == message.id));
    let cursor = client
        .watch_feed(as_human(
            "will",
            proto::FeedRequest {
                backlog: 1,
                after_id: Some(message.id - 1),
                include_group_deliveries: true,
                ..req
            },
        ))
        .await
        .unwrap()
        .into_inner()
        .message()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cursor.messages[0].id, message.id);
    // Reading the feed doesn't consume the runner's mail.
    let unread = client
        .read(as_agent(&agent.token, proto::ReadRequest::default()))
        .await
        .unwrap()
        .into_inner();
    assert!(unread.messages.iter().any(|m| m.id == message.id));
}

#[tokio::test]
async fn owner_input_is_advertised_and_answered_over_the_wire() {
    let server = Server::start("owner-input");
    let mut client = server.client().await;
    let info = client
        .server_info(proto::Empty {})
        .await
        .unwrap()
        .into_inner();
    assert!(
        info.capabilities
            .iter()
            .any(|c| c == "agent-interactions.v1")
    );
    let agent = register(&mut client).await;
    client
        .begin_side_session(as_agent(
            &agent.token,
            proto::BeginSideSessionRequest {
                generation: "proc-1".into(),
            },
        ))
        .await
        .unwrap();
    let request = client
        .request_owner_input(as_agent(
            &agent.token,
            proto::RequestOwnerInputRequest {
                generation: "proc-1".into(),
                request_seq: 1,
                message: None,
                is_blocking: false,
                questions: vec![proto::InputQuestion {
                    id: "q".into(),
                    header: "Deploy?".into(),
                    text: "Ship it?".into(),
                    options: vec![proto::InputOption {
                        value: "yes".into(),
                        label: None,
                        description: None,
                    }],
                    allow_free_text: true,
                    required: true,
                }],
            },
        ))
        .await
        .unwrap()
        .into_inner();
    client
        .answer_owner_input(as_human(
            "will",
            proto::AnswerOwnerInputRequest {
                request_id: request.request_id,
                action: proto::AnswerAction::Submit.into(),
                answers: vec![proto::InputAnswer {
                    question_id: "q".into(),
                    value: "yes".into(),
                }],
            },
        ))
        .await
        .unwrap();
    let report = client
        .side_report(as_agent(
            &agent.token,
            proto::SideReportRequest {
                agent: String::new(),
                generation: Some("proc-1".into()),
            },
        ))
        .await
        .unwrap()
        .into_inner();
    let input = report.pending_input.unwrap();
    assert_eq!(input.status(), proto::InputStatus::Answered);
    assert_eq!(input.answers[0].value, "yes");
}

#[tokio::test]
async fn feed_filters_are_advertised_and_applied_server_side() {
    let server = Server::start("feed-filter");
    let mut client = server.client().await;
    let info = client
        .server_info(proto::Empty {})
        .await
        .unwrap()
        .into_inner();
    assert!(info.capabilities.iter().any(|c| c == "feed-filter.v1"));
    client
        .ensure_human(proto::EnsureHumanRequest {
            name: "will".into(),
        })
        .await
        .unwrap();
    let a = register(&mut client).await;
    for body in ["one", "two", "three"] {
        client
            .send(as_human(
                "will",
                proto::SendRequest {
                    cc: Vec::new(),
                    to: a.name.clone(),
                    body: body.into(),
                    control: None,
                    reply_to: None,
                    not_to_owner: false,
                    mailbox: None,
                    new_mailbox: false,
                    request_key: None,
                },
            ))
            .await
            .unwrap();
    }
    let mut req = contract(proto::FeedRequest {
        backlog: 2,
        from_human: Some("will".into()),
        mine: true,
        ..Default::default()
    });
    req.metadata_mut()
        .insert("bbs-human", "will".parse().unwrap());
    req.metadata_mut().insert(
        "bbs-required-capabilities",
        "owner-attribution.v1,feed-filter.v1".parse().unwrap(),
    );
    let mut raw = server.raw_client().await;
    let first = raw
        .watch_feed(req)
        .await
        .unwrap()
        .into_inner()
        .message()
        .await
        .unwrap()
        .unwrap();
    let bodies: Vec<_> = first.messages.iter().map(|m| m.body.as_str()).collect();
    assert_eq!(bodies, ["two", "three"]);

    // The window is bounded on the server, whatever a client asks for.
    for backlog in [0, 1001, u32::MAX] {
        let err = client
            .watch_feed(as_human(
                "will",
                proto::FeedRequest {
                    backlog,
                    ..Default::default()
                },
            ))
            .await
            .unwrap_err();
        assert!(
            err.message().contains(&format!(
                "feed window must be 1 to 1000 messages, not {backlog}"
            )),
            "{err}"
        );
    }

    // Cursor mode: oldest first after the cursor, in batches, then live.
    let mut tail = client
        .watch_feed(as_human(
            "will",
            proto::FeedRequest {
                backlog: 2,
                after_id: Some(first.messages[0].id - 2),
                ..Default::default()
            },
        ))
        .await
        .unwrap()
        .into_inner();
    let mut bodies = Vec::new();
    while bodies.len() < 3 {
        let batch = tokio::time::timeout(Duration::from_secs(5), tail.message())
            .await
            .expect("cursor batch")
            .unwrap()
            .unwrap();
        assert!(!batch.messages.is_empty() && batch.messages.len() <= 2);
        bodies.extend(batch.messages.into_iter().map(|m| m.body));
    }
    assert_eq!(bodies, ["one", "two", "three"]);
    client
        .send(as_human(
            "will",
            proto::SendRequest {
                cc: Vec::new(),
                to: a.name.clone(),
                body: "four".into(),
                control: None,
                reply_to: None,
                not_to_owner: false,
                mailbox: None,
                new_mailbox: false,
                request_key: None,
            },
        ))
        .await
        .unwrap();
    let batch = tokio::time::timeout(Duration::from_secs(5), tail.message())
        .await
        .expect("live batch")
        .unwrap()
        .unwrap();
    assert_eq!(batch.messages.len(), 1);
    assert_eq!(batch.messages[0].body, "four");
}

/// A server from before `feed-filter.v1`: it enforces required capabilities
/// against its own list, as every bbs.v2 server must, and records what it saw.
#[derive(Clone, Default)]
struct LegacyServer(std::sync::Arc<std::sync::Mutex<Vec<Option<String>>>>);

impl tonic::server::NamedService for LegacyServer {
    const NAME: &'static str = "bbs.v2.Bbs";
}

impl tonic::codegen::Service<tonic::codegen::http::Request<tonic::body::Body>> for LegacyServer {
    type Response = tonic::codegen::http::Response<tonic::body::Body>;
    type Error = std::convert::Infallible;
    type Future = tonic::codegen::BoxFuture<Self::Response, Self::Error>;

    fn poll_ready(
        &mut self,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: tonic::codegen::http::Request<tonic::body::Body>) -> Self::Future {
        const LEGACY: &[&str] = &[
            "named-agents.v1",
            "owner-attribution.v1",
            "human-token-sessions.v1",
            "group-archive.v1",
            "group-description.v1",
        ];
        let required = req
            .headers()
            .get("bbs-required-capabilities")
            .map(|v| v.to_str().unwrap().to_string());
        self.0.lock().unwrap().push(required.clone());
        let missing = required
            .iter()
            .flat_map(|r| r.split(','))
            .find(|c| !LEGACY.contains(c))
            .map(str::to_string);
        Box::pin(async move {
            Ok(match missing {
                Some(c) => tonic::Status::failed_precondition(format!(
                    "incompatible BBS server: required capability {c} is unavailable; upgrade the server or use a compatible client"
                )),
                None => tonic::Status::unavailable("legacy server accepted the request"),
            }
            .into_http())
        })
    }
}

#[tokio::test]
async fn filtered_view_refuses_a_server_without_feed_filter() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let legacy = LegacyServer::default();
    let seen = legacy.0.clone();
    let server = tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(legacy)
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
    );
    let home = std::env::temp_dir().join(format!("bbs-serve-{}-legacy", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let view = |args: &'static [&'static str]| {
        let (home, addr) = (home.clone(), addr.clone());
        tokio::task::spawn_blocking(move || {
            Command::new(env!("CARGO_BIN_EXE_bbs"))
                .arg("view")
                .args(args)
                .env("HOME", &home)
                .env("USER", "will")
                .env("BBS_SERVER", &addr)
                .stdin(Stdio::null())
                .output()
                .unwrap()
        })
    };
    for args in [
        // Following JSON reads by cursor, which an older server would ignore.
        &["--json"][..],
        &["--json", "--group", "acme"],
        &["--no-follow", "--from", "@will"],
        &["--json", "--mine"],
        &["--json", "--since", "2h"],
        &["--no-follow", "--until", "2026-01-01T00:00:00Z"],
    ] {
        let out = view(args).await.unwrap();
        assert!(!out.status.success(), "{args:?}");
        assert!(out.stdout.is_empty(), "no unfiltered fallback for {args:?}");
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(
            stderr.contains("required capability feed-filter.v1 is unavailable"),
            "{args:?}: {stderr}"
        );
    }
    // --limit maps onto the backlog every server honours, so it needs nothing new.
    let out = view(&["--json", "--no-follow", "--limit", "5"])
        .await
        .unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("legacy server accepted"), "{stderr}");
    server.abort();
    let _ = std::fs::remove_dir_all(&home);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 7, "one request per run, no retry or fallback");
    assert!(
        seen[..6]
            .iter()
            .all(|r| r.as_deref() == Some("owner-attribution.v1,feed-filter.v1"))
    );
    assert_eq!(seen[6].as_deref(), Some("owner-attribution.v1"));
}

#[tokio::test]
async fn health_reports_initialized_services_without_a_human() {
    let server = Server::start("health");
    let mut health = HealthClient::new(
        Channel::from_shared(format!("http://{}", server.addr))
            .unwrap()
            .connect()
            .await
            .unwrap(),
    );
    for service in ["", "bbs.v2.Bbs"] {
        let result = health
            .check(HealthCheckRequest {
                service: service.into(),
            })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(result.status(), ServingStatus::Serving);
    }
    let error = health
        .check(HealthCheckRequest {
            service: "missing".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::NotFound);
}

#[cfg(unix)]
fn signal(server: &Server, name: &str) {
    assert!(
        Command::new("kill")
            .args([name, &server.child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
}

#[cfg(unix)]
async fn expect_clean_exit(server: &mut Server, timeout: Duration) {
    let pid = server.child.id();
    // Block until it exits, leaving it for try_wait to reap.
    let exited = tokio::task::spawn_blocking(move || {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let flags = libc::WEXITED | libc::WNOWAIT;
        unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, flags) }
    });
    let waited = tokio::time::timeout(timeout, exited)
        .await
        .expect("server finished shutdown within its grace period")
        .unwrap();
    assert_eq!(waited, 0, "{}", std::io::Error::last_os_error());
    let status = server.child.try_wait().unwrap().unwrap();
    assert!(status.success(), "server exited with {status}");
}

#[cfg(unix)]
#[tokio::test]
async fn termination_closes_mail_and_feed_streams() {
    for name in ["-TERM", "-INT"] {
        let mut server = Server::start(name);
        let mut client = server.client().await;
        client
            .ensure_human(proto::EnsureHumanRequest {
                name: "will".into(),
            })
            .await
            .unwrap();
        let agent = register(&mut client).await;
        let mut mail = client
            .wait_for_mail(as_agent(
                &agent.token,
                proto::WaitRequest {
                    limit: None,
                    mailbox: None,
                    skip_notices: false,
                },
            ))
            .await
            .unwrap()
            .into_inner();
        let mut feed = client
            .watch_feed(as_human(
                "will",
                proto::FeedRequest {
                    backlog: 10,
                    ..Default::default()
                },
            ))
            .await
            .unwrap()
            .into_inner();
        feed.message().await.unwrap().unwrap();
        signal(&server, name);
        expect_clean_exit(&mut server, Duration::from_secs(3)).await;
        assert_eq!(
            mail.message().await.unwrap_err().code(),
            tonic::Code::Unavailable
        );
        assert_eq!(
            feed.message().await.unwrap_err().code(),
            tonic::Code::Unavailable
        );
        let db = rusqlite::Connection::open(server.home.join(".local/state/bbs/bbs.db")).unwrap();
        let integrity: String = db
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn health_watchers_cannot_prevent_shutdown() {
    let mut server = Server::start("health-watch-shutdown");
    let mut health = HealthClient::new(
        Channel::from_shared(format!("http://{}", server.addr))
            .unwrap()
            .connect()
            .await
            .unwrap(),
    );
    let mut watch = health
        .watch(HealthCheckRequest {
            service: "bbs.v2.Bbs".into(),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        watch.message().await.unwrap().unwrap().status(),
        ServingStatus::Serving
    );
    signal(&server, "-TERM");
    let last = tokio::time::timeout(Duration::from_secs(2), watch.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(last.status(), ServingStatus::NotServing);
    // Keep the health stream alive: the server must enforce its drain deadline.
    expect_clean_exit(&mut server, Duration::from_secs(10)).await;
    drop(watch);
}

fn credential<T>(token: &str, msg: T) -> Request<T> {
    let mut req = Request::new(msg);
    req.metadata_mut()
        .insert("bbs-human-token", token.parse().unwrap());
    req
}

impl Server {
    fn admin(&self, action: &str, name: &str) -> String {
        let output = Command::new(env!("CARGO_BIN_EXE_bbs"))
            .args(["admin", "human", action, name, "--state-dir"])
            .arg(self.home.join(".local/state/bbs"))
            .env_remove("HOME")
            .env("BBS_SERVER", "invalid:1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }
}

async fn protected_register(
    client: &mut Client,
    token: &str,
    name: &str,
) -> proto::RegisterResponse {
    client
        .register(credential(
            token,
            proto::RegisterRequest {
                name: Some(name.into()),
                note: None,
                pwd: "/tmp".into(),
                hostname: "test".into(),
            },
        ))
        .await
        .unwrap()
        .into_inner()
}

#[tokio::test]
async fn protected_identity_and_session_ownership() {
    let server = Server::start_mode("protected-ownership", true);
    let mut client = server.client().await;
    assert!(
        client
            .server_info(proto::Empty {})
            .await
            .unwrap()
            .into_inner()
            .require_human_token
    );
    assert_eq!(
        client
            .ensure_human(proto::EnsureHumanRequest {
                name: "outsider".into()
            })
            .await
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        client
            .whoami(as_human("Ada", proto::Empty {}))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::Unauthenticated
    );
    let ada = server.admin("add", "Ada");
    let bob = server.admin("add", "Bob");
    assert_eq!(ada.len(), 26);
    assert_eq!(
        client
            .whoami(credential(&ada, proto::Empty {}))
            .await
            .unwrap()
            .into_inner()
            .name,
        "Ada"
    );
    let mut forged = credential(&ada, proto::Empty {});
    forged
        .metadata_mut()
        .insert("bbs-human", "Bob".parse().unwrap());
    assert_eq!(
        client.whoami(forged).await.unwrap_err().code(),
        tonic::Code::Unauthenticated
    );
    let a = protected_register(&mut client, &ada, "Alpha").await;
    let b = protected_register(&mut client, &bob, "Bravo").await;
    assert_eq!(a.token.len(), 26);
    let bind = |token: &str| proto::BindSessionRequest {
        harness: "test".into(),
        session_id: "shared".into(),
        token: token.into(),
    };
    let lookup = || proto::SessionAgentRequest {
        harness: "test".into(),
        session_id: "shared".into(),
    };
    client
        .bind_session(credential(&ada, bind(&a.token)))
        .await
        .unwrap();
    assert_eq!(
        client
            .session_agent(credential(&ada, lookup()))
            .await
            .unwrap()
            .into_inner()
            .token,
        a.token
    );
    assert_eq!(
        client.session_agent(lookup()).await.unwrap_err().code(),
        tonic::Code::Unauthenticated
    );
    let foreign = client
        .session_agent(credential(&bob, lookup()))
        .await
        .unwrap()
        .into_inner();
    assert!(foreign.agent.is_none() && foreign.token.is_empty());
    assert!(
        client
            .bind_session(credential(&bob, bind(&a.token)))
            .await
            .is_err()
    );
    assert!(
        client
            .bind_session(credential(&bob, bind(&b.token)))
            .await
            .is_err()
    );
    assert_eq!(
        client
            .whoami(as_agent(&a.token, proto::Empty {}))
            .await
            .unwrap()
            .into_inner()
            .name,
        "Alpha"
    );
    let db = rusqlite::Connection::open(server.home.join(".local/state/bbs/bbs.db")).unwrap();
    let hash: String = db.query_row("SELECT token_hash FROM human_tokens JOIN humans ON humans.id = human_tokens.human_id WHERE humans.name = 'Ada'", [], |r| r.get(0)).unwrap();
    assert_eq!(hash.len(), 64);
    assert!(!hash.contains(&ada));
    // Required mode rejects both old short tokens and agents with no owner.
    db.execute(
        "UPDATE agents SET token = 'abcdefg' WHERE name = 'Alpha'",
        [],
    )
    .unwrap();
    assert_eq!(
        client
            .whoami(as_agent("abcdefg", proto::Empty {}))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::Unauthenticated
    );
    assert!(
        client
            .session_agent(credential(&ada, lookup()))
            .await
            .unwrap()
            .into_inner()
            .token
            .is_empty()
    );
    db.execute(
        "DELETE FROM agent_owners WHERE agent_id = (SELECT id FROM agents WHERE name = 'Bravo')",
        [],
    )
    .unwrap();
    assert_eq!(
        client
            .whoami(as_agent(&b.token, proto::Empty {}))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::Unauthenticated
    );
}

#[tokio::test]
async fn live_rotation_and_revocation_end_idle_streams() {
    let server = Server::start_mode("protected-revoke", true);
    let mut client = server.client().await;
    let old = server.admin("add", "Ada");
    let agent = protected_register(&mut client, &old, "Alpha").await;
    let mut old_feed = client
        .watch_feed(credential(
            &old,
            proto::FeedRequest {
                backlog: 10,
                ..Default::default()
            },
        ))
        .await
        .unwrap()
        .into_inner();
    old_feed.message().await.unwrap().unwrap();
    let new = server.admin("rotate", "Ada");
    assert_ne!(old, new);
    assert_eq!(
        client
            .whoami(credential(&old, proto::Empty {}))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::Unauthenticated
    );
    client
        .whoami(credential(&new, proto::Empty {}))
        .await
        .unwrap();
    client
        .whoami(as_agent(&agent.token, proto::Empty {}))
        .await
        .unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(7), old_feed.message())
            .await
            .unwrap()
            .unwrap_err()
            .code(),
        tonic::Code::Unauthenticated
    );
    let mut mail = client
        .wait_for_mail(as_agent(
            &agent.token,
            proto::WaitRequest {
                limit: None,
                mailbox: None,
                skip_notices: false,
            },
        ))
        .await
        .unwrap()
        .into_inner();
    let mut feed = client
        .watch_feed(credential(
            &new,
            proto::FeedRequest {
                backlog: 10,
                ..Default::default()
            },
        ))
        .await
        .unwrap()
        .into_inner();
    feed.message().await.unwrap().unwrap();
    server.admin("revoke", "Ada");
    assert_eq!(
        client
            .whoami(credential(&new, proto::Empty {}))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::Unauthenticated
    );
    assert_eq!(
        client
            .whoami(as_agent(&agent.token, proto::Empty {}))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::Unauthenticated
    );
    let (mail_end, feed_end) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(7), mail.message()),
        tokio::time::timeout(Duration::from_secs(7), feed.message())
    );
    assert_eq!(
        mail_end.unwrap().unwrap_err().code(),
        tonic::Code::Unauthenticated
    );
    assert_eq!(
        feed_end.unwrap().unwrap_err().code(),
        tonic::Code::Unauthenticated
    );
    let restored = server.admin("rotate", "Ada");
    client
        .whoami(credential(&restored, proto::Empty {}))
        .await
        .unwrap();
    client
        .whoami(as_agent(&agent.token, proto::Empty {}))
        .await
        .unwrap();
}

#[tokio::test]
async fn authentication_failure_budget_preserves_valid_callers_and_health() {
    let server = Server::start_mode("auth-rate", true);
    let mut client = server.client().await;
    for _ in 0..20 {
        assert_eq!(
            client
                .whoami(credential("incorrect", proto::Empty {}))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::Unauthenticated
        );
    }
    assert_eq!(
        client
            .whoami(credential("incorrect", proto::Empty {}))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::ResourceExhausted
    );
    let valid = server.admin("add", "Ada");
    client
        .whoami(credential(&valid, proto::Empty {}))
        .await
        .unwrap();
    client.server_info(proto::Empty {}).await.unwrap();
    let mut health = HealthClient::new(
        Channel::from_shared(format!("http://{}", server.addr))
            .unwrap()
            .connect()
            .await
            .unwrap(),
    );
    assert_eq!(
        health
            .check(HealthCheckRequest {
                service: "bbs.v2.Bbs".into()
            })
            .await
            .unwrap()
            .into_inner()
            .status(),
        ServingStatus::Serving
    );
}

#[tokio::test]
async fn enrollment_validates_before_saving_and_binds_credentials_to_server() {
    use std::io::Write;
    let server = Server::start_mode("auth-enrollment", true);
    let other = Server::start_mode("auth-other", true);
    let token = server.admin("add", "Ada");
    let home = tempfile::tempdir().unwrap();
    let enroll = |token: &str, extra: &[&str]| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_bbs"))
            .args(["init", "--server", &server.addr, "--human-token-stdin"])
            .args(extra)
            .env("HOME", home.path())
            .env("USER", "unrelated")
            .env_remove("BBS_SERVER")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.take().unwrap(), "{token}").unwrap();
        child.wait_with_output().unwrap()
    };
    let failed = enroll("invalid-secret", &[]);
    assert!(!failed.status.success());
    assert!(!String::from_utf8_lossy(&failed.stderr).contains("invalid-secret"));
    let path = home.path().join(".config/bbs/config.toml");
    assert!(!path.exists());
    let ok = enroll(&token, &[]);
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(saved.contains("human = \"Ada\""));
    assert!(saved.contains(&token));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert!(!enroll(&token, &["--human", "Bob"]).status.success());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);
    // Even when the alternate server recognizes the same credential, it must
    // not receive a token cached for the first server.
    let db = rusqlite::Connection::open(server.home.join(".local/state/bbs/bbs.db")).unwrap();
    let hash: String = db
        .query_row("SELECT token_hash FROM human_tokens", [], |r| r.get(0))
        .unwrap();
    other.admin("add", "Ada");
    let other_db = rusqlite::Connection::open(other.home.join(".local/state/bbs/bbs.db")).unwrap();
    other_db
        .execute("UPDATE human_tokens SET token_hash = ?1", [hash])
        .unwrap();
    let overridden = Command::new(env!("CARGO_BIN_EXE_bbs"))
        .arg("whoami")
        .env("HOME", home.path())
        .env("BBS_SERVER", &other.addr)
        .env_remove("BBS_HEADLESS_TOKEN")
        .output()
        .unwrap();
    assert!(!overridden.status.success());
    assert!(String::from_utf8_lossy(&overridden.stderr).contains("human token required"));
}

#[tokio::test]
async fn re_enrolling_after_a_rotation_asks_for_the_new_token() {
    use std::io::Write;
    let server = Server::start_mode("auth-reenroll", true);
    let token = server.admin("add", "Ada");
    let home = tempfile::tempdir().unwrap();
    let init = |stdin: Option<&str>| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_bbs"));
        cmd.args(["init", "--server", &server.addr])
            .env("HOME", home.path())
            .env_remove("BBS_SERVER")
            .env_remove("BBS_HEADLESS_TOKEN")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if stdin.is_some() {
            cmd.arg("--human-token-stdin");
        }
        let mut child = cmd.spawn().unwrap();
        let mut input = child.stdin.take().unwrap();
        if let Some(token) = stdin {
            writeln!(input, "{token}").unwrap();
        }
        drop(input);
        child.wait_with_output().unwrap()
    };
    assert!(init(Some(&token)).status.success());
    let rotated = server.admin("rotate", "Ada");
    // The saved token is revoked. Without a terminal to prompt on, init says
    // so and how to pass the new one, rather than only that it was refused.
    let refused = init(None);
    assert!(!refused.status.success());
    let err = String::from_utf8_lossy(&refused.stderr);
    assert!(
        err.contains("the saved human token was rejected") && err.contains("--human-token-stdin"),
        "{err}"
    );
    let ok = init(Some(&rotated));
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let saved = std::fs::read_to_string(home.path().join(".config/bbs/config.toml")).unwrap();
    assert!(saved.contains(&rotated) && !saved.contains(&token));
}

#[tokio::test]
async fn rotation_is_owner_only_and_unbinds_sessions() {
    let server = Server::start_mode("protected-rotation", true);
    let mut client = server.client().await;
    let ada = server.admin("add", "Ada");
    let bob = server.admin("add", "Bob");
    let a = protected_register(&mut client, &ada, "Zed").await;
    let lookup = || proto::SessionAgentRequest {
        harness: "test".into(),
        session_id: "s1".into(),
    };
    client
        .bind_session(credential(
            &ada,
            proto::BindSessionRequest {
                harness: "test".into(),
                session_id: "s1".into(),
                token: a.token.clone(),
            },
        ))
        .await
        .unwrap();
    let rotate = |token: &str| {
        credential(
            token,
            proto::RetireRequest {
                agent: "zed".into(),
            },
        )
    };
    let err = client.rotate_agent_token(rotate(&bob)).await.unwrap_err();
    assert!(err.message().contains("not your agent"), "{err:?}");
    // A mail wait opened with the old token ends once the token is rotated.
    let mut mail = client
        .wait_for_mail(as_agent(
            &a.token,
            proto::WaitRequest {
                limit: None,
                mailbox: None,
                skip_notices: false,
            },
        ))
        .await
        .unwrap()
        .into_inner();

    let r = client
        .rotate_agent_token(rotate(&ada))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(r.name, "Zed");
    assert_ne!(r.token, a.token);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(7), mail.message())
            .await
            .unwrap()
            .unwrap_err()
            .code(),
        tonic::Code::Unauthenticated
    );
    assert!(
        client
            .whoami(as_agent(&a.token, proto::Empty {}))
            .await
            .is_err()
    );
    assert_eq!(
        client
            .whoami(as_agent(&r.token, proto::Empty {}))
            .await
            .unwrap()
            .into_inner()
            .name,
        "Zed"
    );
    // A session bound before the rotation must not recover the new token.
    let bound = client
        .session_agent(credential(&ada, lookup()))
        .await
        .unwrap()
        .into_inner();
    assert!(bound.agent.is_none() && bound.token.is_empty(), "{bound:?}");
}

#[tokio::test]
async fn trust_mode_servers_refuse_rotation() {
    let server = Server::start("trust-rotation");
    let mut client = server.client().await;
    client
        .ensure_human(proto::EnsureHumanRequest {
            name: "will".into(),
        })
        .await
        .unwrap();
    let a = register(&mut client).await;
    let err = client
        .rotate_agent_token(as_human("will", proto::RetireRequest { agent: a.name }))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::FailedPrecondition);
    assert!(err.message().contains("--require-human-token"), "{err:?}");
}

#[tokio::test]
async fn search_is_advertised_and_returns_bounded_hits_over_the_wire() {
    let server = Server::start("search-wire");
    let mut client = server.client().await;
    let reader = register_as(&mut client, "will", Some("Reader")).await;
    let recipient = register_as(&mut client, "ada", Some("Recipient")).await;
    let info = client
        .server_info(proto::Empty {})
        .await
        .unwrap()
        .into_inner();
    assert!(info.capabilities.iter().any(|c| c == "message-search.v1"));
    let body = format!("{} ÉQUIPE", "界".repeat(21000));
    let id = client
        .send(as_human(
            "ada",
            proto::SendRequest {
                cc: Vec::new(),
                to: "Recipient".into(),
                body: body.clone(),
                control: None,
                reply_to: None,
                not_to_owner: false,
                mailbox: None,
                new_mailbox: false,
                request_key: None,
            },
        ))
        .await
        .unwrap()
        .into_inner()
        .id
        .unwrap();
    let req = proto::SearchRequest {
        query: "équipe".into(),
        ..Default::default()
    };
    assert!(
        client.search(req.clone()).await.is_err(),
        "anonymous calls fail"
    );
    let mut request = as_agent(&reader.token, req);
    request.metadata_mut().insert(
        "bbs-required-capabilities",
        "message-search.v1".parse().unwrap(),
    );
    let response = client.search(request).await.unwrap().into_inner();
    assert_eq!(response.hits.len(), 1);
    let hit = &response.hits[0];
    let message = hit.message.as_ref().unwrap();
    assert_eq!(message.id, id);
    assert_eq!(message.to_name.as_deref(), Some("Recipient"));
    assert!(hit.truncated && message.body.len() <= 32 * 1024 && message.body.contains("ÉQUIPE"));
    assert_eq!(
        &body[hit.body_offset_bytes as usize..hit.body_offset_bytes as usize + message.body.len()],
        message.body
    );
    let unread = client
        .read(as_agent(&recipient.token, proto::ReadRequest::default()))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(unread.messages.len(), 1);
    assert_eq!(unread.messages[0].body, body);
}

/// An epoch-2 client (before the Hub model) stops at its first request.
#[tokio::test]
async fn epoch_two_clients_are_refused() {
    let server = Server::start("epoch-two");
    let mut raw = server.raw_client().await;
    let mut request = contract(proto::EnsureHumanRequest { name: "old".into() });
    request
        .metadata_mut()
        .insert("bbs-protocol-epoch", "2".parse().unwrap());
    let err = raw.ensure_human(request).await.unwrap_err();
    assert_eq!(err.code(), tonic::Code::FailedPrecondition);
    assert!(err.message().contains("requires epoch 3"), "{err}");
    assert_eq!(err.metadata().get("bbs-protocol-epoch").unwrap(), "3");
}

/// `bbs serve` with `args` in `home`, expected to exit at once; its stderr.
fn serve_fails(home: &std::path::Path, args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_bbs"))
        .args(["serve", "--listen", "127.0.0.1:0"])
        .args(args)
        .env("HOME", home)
        .output()
        .unwrap();
    assert!(!output.status.success());
    String::from_utf8(output.stderr).unwrap()
}

#[test]
fn a_new_database_takes_the_namespace_and_a_legacy_one_is_refused() {
    let server = Server::start_options("namespace", false, &["--namespace", "acme"]);
    let path = server.home.join(".local/state/bbs/bbs.db");
    let namespace: String = rusqlite::Connection::open(&path)
        .unwrap()
        .query_row("SELECT namespace FROM bbs_installation", [], |r| r.get(0))
        .unwrap();
    assert_eq!(namespace, "acme");
    let err = serve_fails(&server.home, &["--namespace", "other"]);
    assert!(err.contains(r#"namespace is "acme", not "other""#), "{err}");

    // A schema-26 board is never migrated on start.
    let home = server.home.join("legacy");
    let state = home.join(".local/state/bbs");
    std::fs::create_dir_all(&state).unwrap();
    let mut db = bbs_core::db::open(&state.join("bbs.db")).unwrap();
    bbs_core::db::migrate_legacy(&mut db).unwrap();
    db.execute(
        "INSERT INTO humans (name, created_at, active_at) VALUES ('will', 't', 't')",
        [],
    )
    .unwrap();
    drop(db);
    let err = serve_fails(&home, &[]);
    assert!(
        err.contains("schema v26, before the Hub model") && err.contains("migrate-hub-model"),
        "{err}"
    );
    let version: i64 = rusqlite::Connection::open(state.join("bbs.db"))
        .unwrap()
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(version, 26);
}

/// `bbs serve --integration-listen` with an adapter stream, administered by a
/// separate `bbs admin integration` process as an operator would.
#[tokio::test]
async fn the_integration_stream_follows_local_administration() {
    use bbs_core::hub_proto::integration as pb;
    use pb::adapter_frame::Payload as In;
    use pb::bbs_frame::Payload as Out;

    let home = std::env::temp_dir().join(format!("bbs-serve-{}-integration", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let state = home.join(".local/state/bbs");
    let mut child = Command::new(env!("CARGO_BIN_EXE_bbs"))
        .args(["serve", "--listen", "127.0.0.1:0"])
        .args(["--integration-listen", "127.0.0.1:0"])
        .env("HOME", &home)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // Keep reading stdout open: the server prints after its first line.
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    out.read_line(&mut line).unwrap();
    line.clear();
    out.read_line(&mut line).unwrap();
    assert!(
        line.starts_with("bbs serve integration stream on "),
        "{line}"
    );
    let addr = line.trim().rsplit(' ').next().unwrap().to_string();
    let admin = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_bbs"))
            .arg("admin")
            .args(args)
            .arg("--state-dir")
            .arg(&state)
            .env_remove("HOME")
            .env("BBS_SERVER", "invalid:1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    };
    let token = admin(&["integration", "add", "hub"]);
    admin(&["human", "add", "will"]);

    let channel = Channel::from_shared(format!("http://{addr}"))
        .unwrap()
        .connect()
        .await
        .unwrap();
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    tx.send(pb::AdapterFrame {
        payload: Some(In::Hello(pb::AdapterHello {
            capabilities: Vec::new(),
            integration_id: "hub".into(),
            protocol_major: 1,
            build: "test".into(),
        })),
    })
    .await
    .unwrap();
    let mut req = Request::new(tokio_stream::wrappers::ReceiverStream::new(rx));
    req.metadata_mut()
        .insert("bbs-integration-token", token.parse().unwrap());
    let mut stream = pb::integration_client::IntegrationClient::new(channel)
        .connect(req)
        .await
        .unwrap()
        .into_inner();
    let mut next = async || {
        tokio::time::timeout(Duration::from_secs(10), stream.message())
            .await
            .unwrap()
            .map(|f| f.unwrap().payload.unwrap())
    };
    assert!(matches!(next().await.unwrap(), Out::Hello(_)));
    let Out::Published(off) = next().await.unwrap() else {
        panic!("expected the catalog");
    };
    assert!(off.entities.is_empty());

    // The server notices the switch at its next recheck.
    assert_eq!(
        admin(&["integration", "publish", "hub", "on"]),
        "Integration hub publishes every active human and agent."
    );
    let Out::Published(on) = next().await.unwrap() else {
        panic!("expected a new catalog");
    };
    assert_eq!(on.revision, off.revision + 1);
    assert_eq!(on.entities.len(), 1);
    assert_eq!(
        admin(&["integration", "list"]),
        format!(
            "hub: enabled, publication on (revision {}), find off, credential issued; \
             handoffs: none; namespaces: none",
            on.revision
        )
    );
    assert_eq!(
        admin(&["integration", "revoke", "hub"]),
        "Revoked the credential for integration hub; it is disabled until \
         `bbs admin integration rotate hub` issues a new one."
    );
    let err = next().await.unwrap_err();
    assert_eq!(err.code(), tonic::Code::Unauthenticated, "{err:?}");
    assert_eq!(
        admin(&["integration", "list"]),
        format!(
            "hub: disabled, publication on (revision {}), find off, credential none; \
             handoffs: none; namespaces: none",
            on.revision
        )
    );
    assert_eq!(
        admin(&["integration", "unbind", "acme"]),
        "Namespace acme is not bound to an integration."
    );

    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&home);
}

/// Start `bbs serve` on `port` with `home`'s state, kept across restarts.
#[cfg(unix)]
fn serve_at(home: &std::path::Path, port: u16) -> Child {
    let mut child = Command::new(env!("CARGO_BIN_EXE_bbs"))
        .args(["serve", "--listen", &format!("127.0.0.1:{port}")])
        .env("HOME", home)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert!(line.contains("listening"), "{line}");
    child
}

#[cfg(unix)]
#[tokio::test]
async fn read_wait_reconnects_after_the_server_goes_away() {
    let home = std::env::temp_dir().join(format!("bbs-serve-{}-reconnect", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(home.join("client")).unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let addr = format!("127.0.0.1:{port}");
    let mut server = serve_at(&home, port);
    let connect = || async {
        let channel = Channel::from_shared(format!("http://{addr}"))
            .unwrap()
            .connect()
            .await
            .unwrap();
        BbsClient::with_interceptor(channel, with_contract as fn(_) -> _)
    };
    let mut client: Client = connect().await;
    let agent = register(&mut client).await;
    drop(client);

    let mut reader = Command::new(env!("CARGO_BIN_EXE_bbs"))
        .args(["--token", &agent.token, "read", "--wait"])
        .env("HOME", home.join("client"))
        .env("BBS_SERVER", &addr)
        .env("BBS_LOG_STDERR", "1")
        .env("BBS_LOG", "bbs_core::backend=debug")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = stderr_lines(reader.stderr.take().unwrap());
    let mut stderr = Vec::new();
    line_with(&mut lines, &mut stderr, "waiting for mail").await;

    // The server goes away under the open wait, and stays away until the
    // reader has noticed.
    Command::new("kill")
        .args(["-TERM", &server.id().to_string()])
        .status()
        .unwrap();
    server.wait().unwrap();
    line_with(&mut lines, &mut stderr, "lost the connection").await;
    let mut server = serve_at(&home, port);

    let mut client: Client = connect().await;
    client
        .send(as_human(
            "will",
            proto::SendRequest {
                cc: Vec::new(),
                to: agent.name.clone(),
                body: "still there?".into(),
                control: None,
                reply_to: None,
                not_to_owner: false,
                mailbox: None,
                new_mailbox: false,
                request_key: None,
            },
        ))
        .await
        .unwrap();

    let output = tokio::time::timeout(
        Duration::from_secs(30),
        tokio::task::spawn_blocking(move || reader.wait_with_output().unwrap()),
    )
    .await
    .expect("the wait came back with the mail")
    .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    while let Some(line) = lines.recv().await {
        stderr.push(line);
    }
    let stderr = stderr.join("\n");
    assert!(output.status.success(), "{stderr}");
    assert!(stdout.contains("still there?"), "{stdout}");
    assert!(stderr.contains("lost the connection"), "{stderr}");
    assert!(stderr.contains("reconnected"), "{stderr}");

    let _ = server.kill();
    let _ = server.wait();
    let _ = std::fs::remove_dir_all(&home);
}
