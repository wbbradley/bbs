//! `bbs drain`: the restart barrier the web UI's Settings → Restart agents
//! drives. The server owns the barrier; `--wait` follows its watch stream.

use std::time::Duration;

use anyhow::{Result, bail};
use chrono::{DateTime, Utc};
use serde_json::json;

use crate::backend::Backend;
use crate::cli::DrainCommand;
use crate::proto;

/// How long after the deadline `--wait` asks the server directly, for a board
/// whose scheduler has not yet recorded the timeout (or has none, locally).
const PAST_DEADLINE: Duration = Duration::from_secs(70);

pub async fn run(backend: &mut Backend, command: DrainCommand, json: bool) -> Result<()> {
    let (action, wait) = match command {
        DrainCommand::Start { wait } => ("start", wait),
        DrainCommand::Status { wait } => ("", wait),
        DrainCommand::Resume => ("resume", false),
    };
    let mut state = backend
        .agent_drain(proto::AgentDrainRequest {
            action: action.into(),
        })
        .await?;
    if wait && state.status == "draining" {
        state = settled(backend).await?;
    }
    print!("{}", format(&state, json)?);
    // After --wait, success means only `ready`: a script restarts agents on it.
    match state.status.as_str() {
        _ if !wait => Ok(()),
        "ready" => Ok(()),
        "timed_out" => {
            bail!("the drain timed out; check the agents that have not finished before restarting")
        }
        "running" => bail!("no drain is in progress: it was resumed or never started"),
        other => bail!("the drain is {other}, not ready"),
    }
}

/// The barrier once it is no longer `draining`.
async fn settled(backend: &mut Backend) -> Result<proto::AgentDrainResponse> {
    loop {
        {
            let mut watch = backend.watch_agent_drain().await?;
            let mut state = watch.next_snapshot().await?;
            while state.status == "draining" {
                let left = until(&state.deadline) + PAST_DEADLINE;
                match tokio::time::timeout(left, watch.next_snapshot()).await {
                    Ok(next) => state = next?,
                    Err(_) => break,
                }
            }
            if state.status != "draining" {
                return Ok(state);
            }
        }
        // Past the deadline with no change seen. This query reconciles the
        // barrier to `timed_out`, which ends the loop; another round happens
        // only if this clock runs ahead of the server's.
        let state = backend
            .agent_drain(proto::AgentDrainRequest::default())
            .await?;
        if state.status != "draining" {
            return Ok(state);
        }
    }
}

/// Time left until an RFC 3339 deadline; zero once it has passed.
fn until(deadline: &str) -> Duration {
    DateTime::parse_from_rfc3339(deadline)
        .ok()
        .and_then(|d| (d.with_timezone(&Utc) - Utc::now()).to_std().ok())
        .unwrap_or_default()
}

fn format(state: &proto::AgentDrainResponse, json: bool) -> Result<String> {
    if json {
        let value = json!({
            "status": state.status,
            "frozen": state.frozen,
            "deadline": (!state.deadline.is_empty()).then_some(&state.deadline),
            "agents": state.agents.iter().map(|a| json!({
                "name": a.name,
                "agent_id": a.agent_id,
                "unread": a.unread,
                "completed": a.completed,
                "unconfirmed": a.unconfirmed,
            })).collect::<Vec<_>>(),
            "send_only": state.send_only,
            "interactive": state.interactive,
        });
        return Ok(format!("{}\n", serde_json::to_string(&value)?));
    }
    let mut out = match state.status.as_str() {
        "running" => "Delivery is running.\n".to_string(),
        "draining" => format!(
            "Draining: waiting for your agents to finish, until {}.\n",
            state.deadline
        ),
        "ready" => "Ready: every agent has finished. Restart them, then `bbs drain resume`.\n"
            .to_string(),
        "timed_out" => "Timed out: some agents have not finished. Delivery stays paused until `bbs drain resume`.\n".to_string(),
        other => format!("Status: {other}.\n"),
    };
    for a in &state.agents {
        let done = match (&a.unconfirmed, a.completed) {
            (_, true) => "finished".to_string(),
            (Some(why), false) => format!("can't confirm: {why}"),
            (None, false) => "working".to_string(),
        };
        out.push_str(&format!("  {}: {done}, {} unread\n", a.name, a.unread));
    }
    for name in &state.send_only {
        out.push_str(&format!("  {name}: send-only, not waited for\n"));
    }
    for name in &state.interactive {
        out.push_str(&format!(
            "  {name}: not run by a headless runner, not waited for\n"
        ));
    }
    Ok(out)
}
