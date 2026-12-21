//! Loopback board + fake providers; no external accounts or model calls.
mod common;

use bbs_core::proto;
use common::Feed;
use proto::{EffortReport, bbs_client::BbsClient};
use serde_json::Value;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use tonic::{Request, transport::Channel};

/// The fake provider's wire, in the feed.
const WIRE: &str = "effort-wire.jsonl";

struct Rig {
    home: PathBuf,
    server: Child,
    runner: Option<Child>,
    addr: String,
    feed: Feed,
}
impl Rig {
    async fn new(kind: &str, test: &str) -> Self {
        let home =
            std::env::temp_dir().join(format!("bbs-effort-{}-{kind}-{test}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".config/bbs")).unwrap();
        let mut server = Command::new(env!("CARGO_BIN_EXE_bbs"))
            .args(["serve", "--listen", "127.0.0.1:0", "--state-dir"])
            .arg(home.join("board"))
            .env("HOME", &home)
            .env_remove("BBS_SERVER")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(server.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let addr = line.split_whitespace().last().unwrap().to_string();
        let fake = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake_effort.py");
        let harness_type = if kind == "acp" {
            "acp"
        } else {
            "codex-app-server"
        };
        let drain_settings = if test == "drain" {
            "mid_turn = \"queue\"\n"
        } else {
            ""
        };
        std::fs::write(home.join(".config/bbs/config.toml"), format!(
            "human = \"tester\"\n[headless]\nmin_turn_interval = \"0s\"\n{drain_settings}[headless.harness.fake]\ntype = {harness_type:?}\nshare_activity = false\ncommand = [\"python3\", {fake:?}, {kind:?}, {test:?}]\n"
        )).unwrap();
        let feed = Feed::default();
        feed.fifo(&home.join(WIRE));
        // The fake waits on these until the test writes to them.
        for release in ["release-drain-turn", "release-low"] {
            assert!(
                Command::new("mkfifo")
                    .arg(home.join(release))
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let mut rig = Self {
            home,
            server,
            runner: None,
            addr,
            feed,
        };
        rig.client()
            .await
            .ensure_human(Self::request(proto::EnsureHumanRequest {
                name: "tester".into(),
            }))
            .await
            .unwrap();
        rig.start();
        rig.report(|r| {
            r.state
                .as_ref()
                .is_some_and(|s| s.current.as_deref() == Some("low"))
        })
        .await;
        rig
    }
    fn start(&mut self) {
        self.runner = Some(
            Command::new(env!("CARGO_BIN_EXE_bbs"))
                .args([
                    "headless",
                    "run",
                    "EffortTest",
                    "--harness",
                    "fake",
                    "--cwd",
                ])
                .arg(&self.home)
                .env("HOME", &self.home)
                .env("BBS_SERVER", &self.addr)
                .env("BBS_LOG_STDERR", "1")
                .env("BBS_LOG", common::TRACE)
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let runner = self.runner.as_mut().unwrap();
        self.feed.runner(runner.stderr.take().unwrap());
    }
    fn stop(&mut self) {
        if let Some(mut child) = self.runner.take() {
            if child.try_wait().unwrap().is_some() {
                return;
            }
            let _ = Command::new("kill")
                .args(["-TERM", &child.id().to_string()])
                .status();
            child.wait().unwrap();
        }
    }
    async fn client(&self) -> BbsClient<Channel> {
        BbsClient::connect(format!("http://{}", self.addr))
            .await
            .unwrap()
    }
    fn request<T>(msg: T) -> Request<T> {
        let mut r = Request::new(msg);
        for (key, value) in [
            ("bbs-protocol-epoch", "3"),
            ("bbs-human", "tester"),
            ("bbs-client-version", env!("CARGO_PKG_VERSION")),
        ] {
            r.metadata_mut().insert(key, value.parse().unwrap());
        }
        r
    }
    async fn send(&self, body: &str, control: Option<proto::Control>) -> i64 {
        self.client()
            .await
            .send(Self::request(proto::SendRequest {
                cc: Vec::new(),
                to: "EffortTest".into(),
                body: body.into(),
                control: control.map(Into::into),
                reply_to: None,
                not_to_owner: false,
                mailbox: None,
                new_mailbox: false,
                request_key: None,
            }))
            .await
            .unwrap()
            .into_inner()
            .id
            .unwrap()
    }
    /// The agent's effort report once `predicate` holds, checked again
    /// after each report the runner makes.
    async fn report(&self, predicate: impl Fn(&EffortReport) -> bool) -> EffortReport {
        let client = self.client().await;
        self.feed
            .until("the effort report", || {
                let mut client = client.clone();
                let predicate = &predicate;
                async move {
                    client
                        .list_agents(Self::request(proto::ListAgentsRequest { all: true }))
                        .await
                        .unwrap()
                        .into_inner()
                        .agents
                        .into_iter()
                        .find(|a| a.name == "EffortTest")
                        .and_then(|a| a.effort)
                        .filter(predicate)
                }
            })
            .await
    }
    fn wire(&self) -> Vec<Value> {
        self.feed.rows(WIRE)
    }
    async fn wait_wire(&self, predicate: impl Fn(&[Value]) -> bool) {
        self.feed.wait(WIRE, predicate).await;
    }
    /// The drain the human with `client` watches, once `done` holds; `each`
    /// checks every state before then.
    async fn drain(
        client: &mut BbsClient<Channel>,
        mut each: impl FnMut(&proto::AgentDrainResponse),
        done: impl Fn(&proto::AgentDrainResponse) -> bool,
    ) -> proto::AgentDrainResponse {
        let mut states = client
            .watch_agent_drain(Self::request(proto::AgentDrainWatchRequest {}))
            .await
            .unwrap()
            .into_inner();
        tokio::time::timeout(common::WAIT, async {
            loop {
                let state = states
                    .message()
                    .await
                    .unwrap()
                    .expect("the drain watch ended");
                if done(&state) {
                    return state;
                }
                each(&state);
            }
        })
        .await
        .expect("the drain did not reach the expected state")
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        self.stop();
        let _ = self.server.kill();
        let _ = self.server.wait();
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

async fn lifecycle(kind: &str, scenario: &str) {
    let mut r = Rig::new(kind, scenario).await;
    let id = r.send("high", Some(proto::Control::SetEffort)).await;
    r.report(|s| s.pending.as_ref().is_some_and(|p| p.request_id == id))
        .await;
    assert!(
        !r.wire().iter().any(|v| v["kind"] == "attempt"),
        "control must not create a prompt"
    );
    r.send("FIRST", None).await;
    let report = r
        .report(|s| s.answered.as_ref().is_some_and(|a| a.request_id == id))
        .await;
    assert_eq!(report.state.unwrap().current.as_deref(), Some("high"));
    assert_eq!(
        report.answered.unwrap().result,
        proto::effort_outcome::Result::Applied as i32
    );
    r.wait_wire(|v| {
        v.iter()
            .any(|v| v["kind"] == "delivered" && v["text"].as_str().unwrap().contains("FIRST"))
    })
    .await;
    r.send("HOLD", None).await;
    r.wait_wire(|v| v.iter().any(|v| v["kind"] == "held")).await;
    let id2 = r.send("low", Some(proto::Control::SetEffort)).await;
    let queued = r
        .report(|s| s.pending.as_ref().is_some_and(|p| p.request_id == id2))
        .await;
    assert_eq!(queued.state.unwrap().current.as_deref(), Some("high"));
    r.send("AFTER_HOLD", None).await; // No steering across a pending effort change.
    r.send("cancel", Some(proto::Control::Cancel)).await;
    let applied = r
        .report(|s| s.answered.as_ref().is_some_and(|a| a.request_id == id2))
        .await;
    assert_eq!(applied.state.unwrap().current.as_deref(), Some("low"));
    // Release the second prompt, whose body contains HOLD too.
    r.wait_wire(|v| v.iter().filter(|v| v["kind"] == "held").count() == 2)
        .await;
    r.send("cancel", Some(proto::Control::Cancel)).await;
    r.wait_wire(|v| {
        v.iter()
            .any(|v| v["kind"] == "delivered" && v["text"].as_str().unwrap().contains("AFTER_HOLD"))
    })
    .await;
    r.stop();
    r.start();
    let resumed = r
        .report(|s| {
            s.state
                .as_ref()
                .is_some_and(|e| e.current.as_deref() == Some("medium"))
        })
        .await;
    assert!(resumed.pending.is_none());
    assert!(resumed.answered.is_none());
    r.send("METADATA", None).await;
    r.wait_wire(|v| {
        v.iter()
            .any(|v| v["kind"] == "delivered" && v["text"].as_str().unwrap().contains("METADATA"))
    })
    .await;
    let metadata = r
        .report(|s| {
            s.state
                .as_ref()
                .is_some_and(|s| s.current.as_deref() == Some("high"))
        })
        .await;
    assert!(metadata.state.unwrap().supported);
    assert!(
        metadata.answered.is_none(),
        "provider metadata is not a control ACK"
    );
    let log = std::fs::read_to_string(
        r.home
            .join(".local/state/bbs/headless/efforttest/log.jsonl"),
    )
    .unwrap();
    assert!(!log.contains("OLD REPLAY"));
}

#[tokio::test]
async fn codex_next_turn_and_resume() {
    lifecycle("codex", "lifecycle").await;
}
#[tokio::test]
async fn acp_next_turn_and_replay_metadata() {
    lifecycle("acp", "lifecycle").await;
}

async fn send_peer_mail(r: &Rig) {
    let registration = r
        .client()
        .await
        .register(Rig::request(proto::RegisterRequest {
            name: Some("Peer".into()),
            ..Default::default()
        }))
        .await
        .unwrap()
        .into_inner();
    let mut client = r.client().await;
    client
        .group_register(Rig::request(proto::GroupRegisterRequest {
            group: "shared".into(),
            description: None,
        }))
        .await
        .unwrap();
    client
        .group_add(Rig::request(proto::GroupAddRequest {
            group: "shared".into(),
            agents: vec!["EffortTest".into(), "Peer".into()],
        }))
        .await
        .unwrap();
    let mut request = Rig::request(proto::SendRequest {
        to: "EffortTest".into(),
        body: "PEER_FIRST".into(),
        ..Default::default()
    });
    request.metadata_mut().remove("bbs-human");
    request
        .metadata_mut()
        .insert("bbs-token", registration.token.parse().unwrap());
    client.send(request).await.unwrap();
}

async fn owner_inputs(kind: &str) {
    let mut r = Rig::new(kind, "owner-inputs").await;
    r.send("BOOT", None).await;
    r.wait_wire(|w| w.iter().any(|v| v["kind"] == "delivered"))
        .await;
    let first = r
        .wire()
        .into_iter()
        .find(|v| v["kind"] == "attempt")
        .unwrap();
    let text = first["text"].as_str().unwrap();
    assert!(text.starts_with("You are EffortTest"));
    assert!(text.ends_with("BOOT"));
    assert!(!text.contains("New BBS mail"));
    r.stop();
    r.send("max", Some(proto::Control::SetEffort)).await;
    send_peer_mail(&r).await;
    let body = "\n  OWNER_FIRST\nkeep this whitespace\n\n";
    let first_owner = r.send(body, None).await;
    let second_owner = r.send("OWNER_SECOND", None).await;
    r.start();
    r.wait_wire(|w| w.iter().filter(|v| v["kind"] == "delivered").count() == 4)
        .await;
    let wire = r.wire();
    let inputs: Vec<_> = wire
        .iter()
        .filter(|v| v["kind"] == "delivered")
        .map(|v| v["text"].as_str().unwrap())
        .collect();
    assert_eq!(inputs.len(), 4, "{wire:?}");
    assert!(inputs[1].starts_with("New BBS mail ("));
    assert!(
        inputs[1].contains("from Peer to EffortTest (id "),
        "{}",
        inputs[1]
    );
    assert_eq!(inputs[2], body);
    assert_eq!(inputs[3], "OWNER_SECOND");
    let log = std::fs::read_to_string(
        r.home
            .join(".local/state/bbs/headless/efforttest/log.jsonl"),
    )
    .unwrap();
    let events: Vec<Value> = log
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    for (id, body) in [(first_owner, body), (second_owner, "OWNER_SECOND")] {
        let prompts: Vec<_> = events
            .iter()
            .filter(|v| v["event"] == "prompt" && v["mail_ids"] == serde_json::json!([id]))
            .collect();
        assert_eq!(prompts.len(), 1, "{log}");
        assert_eq!(prompts[0]["text"], body);
        assert!(
            prompts[0]["mail_text"]
                .as_str()
                .unwrap()
                .contains("from tester (human) to EffortTest (id ")
        );
    }
    assert!(
        events
            .iter()
            .any(|v| (v["event"] == "turn_error" || v["event"] == "warning")
                && v["message"]
                    .as_str()
                    .unwrap()
                    .contains("effort deliberately rejected")),
        "{log}"
    );
}

#[tokio::test]
async fn codex_owner_inputs_are_plain_and_separate_from_queued_agent_mail() {
    owner_inputs("codex").await;
}

#[tokio::test]
async fn acp_owner_inputs_are_plain_and_separate_from_queued_agent_mail() {
    owner_inputs("acp").await;
}

#[tokio::test]
async fn owner_steering_is_plain_and_a_failed_steer_stays_ahead_of_later_mail() {
    let r = Rig::new("codex", "owner-steer").await;
    r.send("HOLD", None).await;
    r.wait_wire(|w| w.iter().any(|v| v["kind"] == "held")).await;
    let accepted = r.send("STEER_ACCEPT\n", None).await;
    r.wait_wire(|w| {
        w.iter()
            .any(|v| v["kind"] == "steer" && v["text"] == "STEER_ACCEPT\n")
    })
    .await;
    r.send("REJECT_ONCE", None).await;
    r.wait_wire(|w| {
        w.iter()
            .any(|v| v["kind"] == "steer" && v["text"] == "REJECT_ONCE")
    })
    .await;
    send_peer_mail(&r).await;
    r.send("cancel", Some(proto::Control::Cancel)).await;
    r.wait_wire(|w| {
        w.iter()
            .any(|v| v["kind"] == "delivered" && v["text"].as_str().unwrap().contains("PEER_FIRST"))
    })
    .await;
    let wire = r.wire();
    let inputs: Vec<_> = wire
        .iter()
        .filter(|v| v["kind"] == "attempt")
        .map(|v| v["text"].as_str().unwrap())
        .collect();
    assert_eq!(inputs.len(), 3, "{wire:?}");
    assert_eq!(inputs[1], "REJECT_ONCE");
    assert!(inputs[2].starts_with("New BBS mail ("));
    assert!(inputs[2].contains("PEER_FIRST"));
    assert_eq!(
        wire.iter().filter(|v| v["kind"] == "steer").count(),
        2,
        "{wire:?}"
    );
    let log = std::fs::read_to_string(
        r.home
            .join(".local/state/bbs/headless/efforttest/log.jsonl"),
    )
    .unwrap();
    let events: Vec<Value> = log
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let steered: Vec<_> = events
        .iter()
        .filter(|v| v["event"] == "steer" && v["mail_ids"] == serde_json::json!([accepted]))
        .collect();
    assert_eq!(steered.len(), 1, "{log}");
    assert_eq!(steered[0]["text"], "STEER_ACCEPT\n");
}

async fn rejection(kind: &str) {
    let r = Rig::new(kind, "rejection").await;
    let id = r.send("max", Some(proto::Control::SetEffort)).await;
    r.report(|s| s.pending.is_some()).await;
    r.send("PRESERVE THIS MAIL", None).await;
    let rejected = r
        .report(|s| s.answered.as_ref().is_some_and(|a| a.request_id == id))
        .await;
    assert_eq!(
        rejected.answered.unwrap().result,
        proto::effort_outcome::Result::Failed as i32
    );
    assert_eq!(rejected.state.unwrap().current.as_deref(), Some("low"));
    r.wait_wire(|v| {
        v.iter().any(|v| {
            v["kind"] == "delivered" && v["text"].as_str().unwrap().contains("PRESERVE THIS MAIL")
        })
    })
    .await;
    assert_eq!(
        r.wire().iter().filter(|v| v["kind"] == "delivered").count(),
        1
    );
    let invalid = r
        .send("not-advertised", Some(proto::Control::SetEffort))
        .await;
    let failed = r
        .report(|s| s.answered.as_ref().is_some_and(|a| a.request_id == invalid))
        .await;
    assert_eq!(
        failed.answered.unwrap().result,
        proto::effort_outcome::Result::Failed as i32
    );
}
#[tokio::test]
async fn codex_rejected_override_preserves_mail() {
    rejection("codex").await;
}
#[tokio::test]
async fn acp_rejected_setter_preserves_mail() {
    rejection("acp").await;
}

#[tokio::test]
async fn acp_clamp_is_not_acknowledgment_of_requested_value() {
    let r = Rig::new("acp", "clamp").await;
    let id = r.send("xhigh", Some(proto::Control::SetEffort)).await;
    r.report(|s| s.pending.is_some()).await;
    r.send("CLAMP", None).await;
    let report = r
        .report(|s| s.answered.as_ref().is_some_and(|a| a.request_id == id))
        .await;
    assert_eq!(report.state.unwrap().current.as_deref(), Some("high"));
    let outcome = report.answered.unwrap();
    assert_eq!(outcome.result, proto::effort_outcome::Result::Failed as i32);
    assert!(outcome.detail.contains("provider returned"));
}

#[tokio::test]
async fn delayed_acp_ack_does_not_clear_new_pending() {
    let r = Rig::new("acp", "supersede").await;
    let first = r.send("low", Some(proto::Control::SetEffort)).await;
    r.report(|s| s.pending.as_ref().is_some_and(|p| p.request_id == first))
        .await;
    r.send("DELAY", None).await;
    r.wait_wire(|v| {
        v.iter()
            .any(|v| v["kind"] == "setting" && v["value"] == "low")
    })
    .await;
    let second = r.send("high", Some(proto::Control::SetEffort)).await;
    r.report(|s| s.pending.as_ref().is_some_and(|p| p.request_id == second))
        .await;
    // Only now does the first setting's acknowledgment arrive.
    common::release(&r.home.join("release-low"));
    r.wait_wire(|v| v.iter().any(|v| v["kind"] == "delivered"))
        .await;
    let still_pending = r
        .report(|s| s.pending.as_ref().is_some_and(|p| p.request_id == second))
        .await;
    assert!(
        !still_pending
            .answered
            .is_some_and(|a| a.request_id == second)
    );
    r.send("NEXT", None).await;
    let done = r
        .report(|s| s.answered.as_ref().is_some_and(|a| a.request_id == second))
        .await;
    assert_eq!(done.state.unwrap().current.as_deref(), Some("high"));
}

#[tokio::test]
async fn codex_disconnected_start_does_not_retry_mail_or_confirm_effort() {
    let r = Rig::new("codex", "disconnect").await;
    let id = r.send("xhigh", Some(proto::Control::SetEffort)).await;
    r.report(|s| s.pending.is_some()).await;
    r.send("MAYBE ACCEPTED", None).await;
    let report = r
        .report(|s| s.answered.as_ref().is_some_and(|a| a.request_id == id))
        .await;
    assert_eq!(
        report.answered.unwrap().result,
        proto::effort_outcome::Result::Unknown as i32
    );
    assert!(report.state.unwrap().current.is_none());
    assert_eq!(
        r.wire().iter().filter(|v| v["kind"] == "attempt").count(),
        1
    );
    let log = std::fs::read_to_string(
        r.home
            .join(".local/state/bbs/headless/efforttest/log.jsonl"),
    )
    .unwrap();
    assert!(
        log.lines()
            .any(|s| s.contains("delivery_uncertain") && s.contains("MAYBE ACCEPTED"))
    );
}

async fn timeout_boundary(kind: &str) {
    let mut r = Rig::new(kind, "timeout").await;
    let id = r.send("high", Some(proto::Control::SetEffort)).await;
    r.report(|s| s.pending.is_some()).await;
    r.send("FIRST TIMEOUT MAIL", None).await;
    r.wait_wire(|v| {
        v.iter()
            .any(|v| v["kind"] == if kind == "acp" { "setting" } else { "attempt" })
    })
    .await;
    r.send("QUEUED NEVER SUBMITTED", None).await;
    let report = r
        .report(|s| s.answered.as_ref().is_some_and(|a| a.request_id == id))
        .await;
    assert_eq!(
        report.answered.unwrap().result,
        proto::effort_outcome::Result::Unknown as i32
    );
    assert!(report.state.unwrap().current.is_none());
    // The runner stops by itself.
    let mut runner = r.runner.take().unwrap();
    let pid = runner.id().to_string();
    let exited = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::task::spawn_blocking(move || runner.wait()),
    )
    .await;
    if exited.is_err() {
        let _ = Command::new("kill").args(["-TERM", &pid]).status();
        panic!("the runner did not stop");
    }
    let attempts = r.wire().iter().filter(|v| v["kind"] == "attempt").count();
    assert_eq!(attempts, if kind == "acp" { 0 } else { 1 });
    assert!(!r.wire().iter().any(|v| v["kind"] == "delivered"));
    let log = std::fs::read_to_string(
        r.home
            .join(".local/state/bbs/headless/efforttest/log.jsonl"),
    )
    .unwrap();
    assert!(
        log.lines()
            .any(|l| l.contains("unprocessed") && l.contains("QUEUED NEVER SUBMITTED"))
    );
    let event = if kind == "acp" {
        "unprocessed"
    } else {
        "delivery_uncertain"
    };
    assert!(
        log.lines()
            .any(|l| l.contains(event) && l.contains("FIRST TIMEOUT MAIL"))
    );
}
#[tokio::test]
async fn acp_timeout_preserves_unsent_mail_and_stops() {
    timeout_boundary("acp").await;
}
#[tokio::test]
async fn codex_timeout_records_uncertain_delivery_without_resend() {
    timeout_boundary("codex").await;
}

#[tokio::test]
async fn acp_load_replay_accepts_only_parent_effort_metadata() {
    lifecycle("acp", "load").await;
}

async fn restart_drain(kind: &str) {
    let rig = Rig::new(kind, "drain").await;
    rig.send("DRAIN_ACTIVE", None).await;
    rig.wait_wire(|v| v.iter().any(|e| e["kind"] == "drain_held"))
        .await;
    let mut client = rig.client().await;
    let started = client
        .agent_drain(Rig::request(proto::AgentDrainRequest {
            action: "start".into(),
        }))
        .await
        .unwrap()
        .into_inner();
    assert!(started.frozen);
    let held_id = rig.send("AFTER_RESTART", None).await;
    // Wait until the notice has been fetched while the provider turn is held.
    let draining = |status: &proto::AgentDrainResponse| {
        assert_eq!(status.status, "draining");
        assert!(!status.agents[0].completed);
    };
    let fetched = Rig::drain(&mut client, draining, |s| s.agents[0].unread == 0).await;
    draining(&fetched);
    common::release(&rig.home.join("release-drain-turn"));
    // The runner acknowledges the completed turns.
    Rig::drain(&mut client, |_| {}, |s| s.status == "ready").await;
    assert!(rig.wire().iter().any(|v| {
        v["kind"] == "delivered"
            && v["text"]
                .as_str()
                .unwrap()
                .contains("BBS restart preparation")
    }));
    assert!(
        !rig.wire().iter().any(
            |v| v["kind"] == "attempt" && v["text"].as_str().unwrap().contains("AFTER_RESTART")
        )
    );
    assert!(held_id > started.watermark);
    client
        .agent_drain(Rig::request(proto::AgentDrainRequest {
            action: "resume".into(),
        }))
        .await
        .unwrap();
    rig.wait_wire(|v| {
        v.iter().any(|v| {
            v["kind"] == "delivered" && v["text"].as_str().unwrap().contains("AFTER_RESTART")
        })
    })
    .await;
}

#[tokio::test]
async fn acp_restart_drain_waits_for_turns_and_holds_new_mail() {
    restart_drain("acp").await;
}

#[tokio::test]
async fn codex_restart_drain_waits_for_turns_and_holds_new_mail() {
    restart_drain("codex").await;
}

#[tokio::test]
async fn restart_drain_does_not_acknowledge_a_failed_turn() {
    let rig = Rig::new("acp", "drain-error").await;
    let mut client = rig.client().await;
    client
        .agent_drain(Rig::request(proto::AgentDrainRequest {
            action: "start".into(),
        }))
        .await
        .unwrap();
    rig.wait_wire(|v| v.iter().any(|e| e["kind"] == "drain_error"))
        .await;
    // Every state, up to the report of the failure, is unconfirmed. The
    // runner reports again only when what it would report changes.
    let unconfirmed = |status: &proto::AgentDrainResponse| {
        assert_eq!(status.status, "draining");
        assert_eq!(status.agents[0].unread, 0);
        assert!(!status.agents[0].completed);
    };
    let status = Rig::drain(&mut client, unconfirmed, |s| {
        s.agents[0].unconfirmed.is_some()
    })
    .await;
    unconfirmed(&status);
    // The barrier says why the agent cannot confirm.
    let why = status.agents[0].unconfirmed.clone().unwrap_or_default();
    assert!(why.starts_with("a turn failed at "), "{why:?}");
}

#[tokio::test]
async fn restart_drain_confirms_after_a_turn_fails_before_the_notice() {
    let rig = Rig::new("acp", "drain-recover").await;
    rig.send("FAIL_BEFORE_DRAIN", None).await;
    rig.wait_wire(|v| v.iter().any(|e| e["kind"] == "drain_error"))
        .await;
    let mut client = rig.client().await;
    client
        .agent_drain(Rig::request(proto::AgentDrainRequest {
            action: "start".into(),
        }))
        .await
        .unwrap();
    // The notice's own turn succeeds, so the earlier failure no longer stops
    // the runner from confirming.
    let ready = Rig::drain(&mut client, |_| {}, |s| s.status == "ready").await;
    assert_eq!(ready.agents[0].unconfirmed, None);
}
