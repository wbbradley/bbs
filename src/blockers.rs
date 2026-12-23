//! Shared blocker formatting and CLI dispatch. The server owns permissions,
//! immutable lifecycle transitions and idempotent writes.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::backend::Backend;
use crate::cli::{BlockerCommand, ThreadCommand};
use crate::proto;

pub fn row(blocker: &proto::Blocker) -> Value {
    let identity = |p: &proto::Principal| {
        json!({
            "id": p.id, "kind": if p.kind() == proto::Kind::Human { "human" } else { "agent" },
            "name": p.name, "owner": p.owner,
        })
    };
    let status = match blocker.status() {
        proto::BlockerStatus::BlockerAnswered => "answered",
        proto::BlockerStatus::BlockerCancelled => "cancelled",
        proto::BlockerStatus::BlockerSuperseded => "superseded",
        proto::BlockerStatus::BlockerOpen => "open",
        proto::BlockerStatus::BlockerRead => "read",
        _ => "unknown",
    };
    let mut row = json!({
        "id": blocker.id, "root_id": blocker.root_id,
        "creator": blocker.creator.as_ref().map(identity),
        "body": blocker.body, "created_at": blocker.created_at,
        "replaces": blocker.replaces, "replaced_by": blocker.replaced_by,
        "status": status, "can_answer": blocker.can_answer, "can_cancel": blocker.can_cancel,
        "choices": blocker.choices.as_ref().map(|c| json!({
            "mode": if c.mode() == proto::BlockerChoiceMode::BlockerSelectMany { "select_many" } else { "select_one" },
            "options": c.options.iter().map(|o| json!({ "id": o.id, "label": o.label, "detail": o.detail })).collect::<Vec<_>>(),
            "min": c.min, "max": c.max,
        })),
        "goal": blocker.goal.as_ref().map(|g| json!({
            "objective": g.objective, "duration_s": g.duration_s,
        })),
        "outcome": blocker.outcome.as_ref().map(|o| json!({
            "actor": o.actor.as_ref().map(identity), "created_at": o.created_at,
            "answer": o.answer, "message_id": o.message_id, "selected": o.selected,
        })),
        "needs_answer": !blocker.informational,
    });
    if let Some(thread) = blocker.thread_id {
        row["thread"] = json!({
            "id": thread, "waiting": blocker.waiting,
            "follow_ups": written(&blocker.follow_ups),
        });
    }
    if blocker.plain_text {
        row["plain_text"] = json!(true);
    }
    row
}

fn written(messages: &[proto::ThreadMessage]) -> Vec<Value> {
    messages
        .iter()
        .map(|m| {
            json!({
                "message_id": m.message_id, "from": m.sender.as_ref().map(|s| &s.name),
                "body": m.body, "created_at": m.created_at,
            })
        })
        .collect()
}

pub fn thread(thread: &proto::Thread) -> Value {
    json!({
        "id": thread.id, "agent": thread.agent.as_ref().map(|a| &a.name),
        "created_at": thread.created_at, "opening": written(&thread.opening),
        "current": thread.current.as_ref().map(row), "waiting": thread.waiting,
    })
}

pub fn list(response: &proto::ListBlockersResponse) -> Value {
    json!({
        "blockers": response.blockers.iter().map(row).collect::<Vec<_>>(),
        "active_count": response.active_count, "has_more": response.has_more,
        "next_after_root_id": response.next_after_root_id,
    })
}

pub fn get(response: &proto::GetBlockerResponse) -> Value {
    json!({
        "blocker": response.blocker.as_ref().map(row),
        "current": response.current.as_ref().map(row),
        "history": response.history.iter().map(row).collect::<Vec<_>>(),
        "has_more": response.has_more, "next_before_id": response.next_before_id,
    })
}

pub fn mutation(response: &proto::BlockerMutationResponse, key: &str) -> Value {
    json!({ "blocker": response.blocker.as_ref().map(row), "message_id": response.message_id,
        "replayed": response.replayed, "request_key": key })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListArgs {
    agent: Option<String>,
    #[serde(default)]
    include_closed: bool,
    limit: Option<u32>,
    after_root_id: Option<i64>,
}

pub fn list_request(args: &Value) -> Result<proto::ListBlockersRequest> {
    let args: ListArgs =
        serde_json::from_value(args.clone()).context("invalid blocker list arguments")?;
    Ok(proto::ListBlockersRequest {
        agent: args.agent,
        include_closed: args.include_closed,
        limit: args.limit,
        after_root_id: args.after_root_id,
        mine: false,
        ..Default::default()
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetArgs {
    id: i64,
    limit: Option<u32>,
    before_id: Option<i64>,
}

pub fn get_request(args: &Value) -> Result<proto::GetBlockerRequest> {
    let args: GetArgs =
        serde_json::from_value(args.clone()).context("invalid blocker get arguments")?;
    Ok(proto::GetBlockerRequest {
        id: args.id,
        limit: args.limit,
        before_id: args.before_id,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PutArgs {
    /// Ignored: blockers have no groups. Accepted so older prompts work.
    #[serde(default, rename = "group")]
    _group: Option<serde::de::IgnoredAny>,
    body: String,
    replaces: Option<i64>,
    request_key: String,
    choices: Option<ChoicesArgs>,
    thread: Option<i64>,
    #[serde(default = "yes")]
    needs_answer: bool,
}

fn yes() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
enum Mode {
    SelectOne,
    SelectMany,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChoicesArgs {
    mode: Mode,
    options: Vec<OptionArgs>,
    min: Option<u32>,
    max: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OptionArgs {
    id: String,
    label: String,
    detail: Option<String>,
}

/// Choices are validated here, before the RPC, with the server's own rules.
pub fn put_request(args: &Value) -> Result<proto::PutBlockerRequest> {
    let args: PutArgs =
        serde_json::from_value(args.clone()).context("invalid blocker put arguments")?;
    match args.thread {
        Some(_) => bbs_core::blocker_limits::validate_thread_body(&args.body)?,
        None => bbs_core::blocker_limits::validate_body(&args.body)?,
    }
    if args.thread.is_some() && args.replaces.is_some() {
        bail!(
            "name a thread or a version to replace, not both: a reply follows the thread's current version"
        );
    }
    if !args.needs_answer && args.choices.is_some() {
        bail!("choices need an answer: leave out needs_answer or the choices");
    }
    let choices = args
        .choices
        .map(|c| {
            bbs_core::blocker_choices::validate(&proto::BlockerChoices {
                mode: match c.mode {
                    Mode::SelectOne => proto::BlockerChoiceMode::BlockerSelectOne,
                    Mode::SelectMany => proto::BlockerChoiceMode::BlockerSelectMany,
                }
                .into(),
                options: c
                    .options
                    .into_iter()
                    .map(|o| proto::BlockerOption {
                        id: o.id,
                        label: o.label,
                        detail: o.detail,
                    })
                    .collect(),
                min: c.min,
                max: c.max,
            })
            .context("invalid blocker choices")
        })
        .transpose()?;
    Ok(proto::PutBlockerRequest {
        body: args.body,
        replaces: args.replaces,
        request_key: args.request_key,
        choices,
        thread_id: args.thread,
        informational: !args.needs_answer,
        ..Default::default()
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GoalArgs {
    /// Ignored: blockers have no groups. Accepted so older prompts work.
    #[serde(default, rename = "group")]
    _group: Option<serde::de::IgnoredAny>,
    objective: String,
    body: String,
    #[serde(rename = "for")]
    for_: Option<String>,
    replaces: Option<i64>,
    request_key: String,
}

/// A goal proposal, validated here before the RPC with the server's rules.
pub fn goal_request(args: &Value) -> Result<proto::PutBlockerRequest> {
    let args: GoalArgs =
        serde_json::from_value(args.clone()).context("invalid goal proposal arguments")?;
    bbs_core::blocker_limits::validate_body(&args.body)?;
    let duration_s = args
        .for_
        .map(|span| {
            humantime::parse_duration(span.trim())
                .with_context(|| format!("{span:?} is not a duration such as 8h"))
                .map(|d| d.as_secs())
        })
        .transpose()?;
    let goal = proto::BlockerGoal {
        objective: args.objective,
        duration_s,
    };
    bbs_core::blocker_choices::validate_goal(&goal)?;
    Ok(proto::PutBlockerRequest {
        body: args.body,
        replaces: args.replaces,
        request_key: args.request_key,
        goal: Some(goal),
        ..Default::default()
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelArgs {
    id: i64,
    request_key: String,
}

pub fn cancel_request(args: &Value) -> Result<proto::CancelBlockerRequest> {
    let args: CancelArgs =
        serde_json::from_value(args.clone()).context("invalid blocker cancel arguments")?;
    Ok(proto::CancelBlockerRequest {
        id: args.id,
        request_key: args.request_key,
    })
}

fn request_key(key: Option<String>) -> String {
    key.unwrap_or_else(|| data_encoding::HEXLOWER.encode(&rand::random::<[u8; 16]>()))
}

/// `bbs blocker put --option ID=LABEL ...`, validated before the RPC with the
/// server's own rules. No options means a free-text blocker.
fn cli_choices(
    options: Vec<String>,
    select_many: bool,
    min: Option<u32>,
    max: Option<u32>,
) -> Result<Option<proto::BlockerChoices>> {
    if options.is_empty() {
        return Ok(None);
    }
    let options = options
        .into_iter()
        .map(|option| {
            let (id, label) = option
                .split_once('=')
                .with_context(|| format!("--option {option:?} must be ID=LABEL"))?;
            Ok(proto::BlockerOption {
                id: id.to_owned(),
                label: label.to_owned(),
                detail: None,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let mode = if select_many {
        proto::BlockerChoiceMode::BlockerSelectMany
    } else {
        proto::BlockerChoiceMode::BlockerSelectOne
    };
    bbs_core::blocker_choices::validate(&proto::BlockerChoices {
        mode: mode.into(),
        options,
        min,
        max,
    })
    .context("invalid blocker choices")
    .map(Some)
}

fn human_written(messages: &Value) -> String {
    let messages = messages.as_array().into_iter().flatten();
    messages
        .map(|m| {
            format!(
                "> {}: {}\n",
                m["from"].as_str().unwrap_or_default(),
                m["body"].as_str().unwrap_or_default()
            )
        })
        .collect()
}

fn human_thread(value: &Value) -> String {
    let mut text = format!(
        "Thread {} with {}{}\n",
        value["id"],
        value["agent"].as_str().unwrap_or_default(),
        if value["waiting"] == true {
            " (waiting for its reply)"
        } else {
            ""
        }
    );
    text.push_str(&human_written(&value["opening"]));
    if !value["current"].is_null() {
        text.push_str(&human_row(&value["current"]));
    }
    text
}

pub async fn run_thread(
    backend: &mut Backend,
    command: ThreadCommand,
    json_output: bool,
) -> Result<String> {
    let (value, text) = match command {
        ThreadCommand::Open {
            agent,
            request_key,
            body,
        } => {
            let request = proto::SendThreadRequest {
                agent: Some(agent),
                body: crate::app::read_body(body)?,
                ..Default::default()
            };
            send_thread(backend, request, request_key).await?
        }
        ThreadCommand::Send {
            to,
            request_key,
            body,
        } => {
            let request = proto::SendThreadRequest {
                thread_id: to.thread,
                blocker_id: to.blocker,
                body: crate::app::read_body(body)?,
                ..Default::default()
            };
            send_thread(backend, request, request_key).await?
        }
        ThreadCommand::List { limit, after_id } => {
            let found = backend
                .list_threads(proto::ListThreadsRequest { limit, after_id })
                .await?;
            let rows: Vec<Value> = found.threads.iter().map(thread).collect();
            let mut text = format!("{} waiting threads\n", rows.len());
            text.extend(rows.iter().map(human_thread));
            if let Some(last) = found.threads.last().filter(|_| found.has_more) {
                text.push_str(&format!("More: --after-id {}\n", last.id));
            }
            (json!({ "threads": rows, "has_more": found.has_more }), text)
        }
        ThreadCommand::Get { id } => {
            let value = thread(&backend.get_thread(proto::GetThreadRequest { id }).await?);
            let text = human_thread(&value);
            (value, text)
        }
        ThreadCommand::Dismiss { id } => {
            let request = proto::DismissThreadRequest {
                id,
                through_message_id: None,
            };
            let value = thread(&backend.dismiss_thread(request).await?);
            (value, format!("No longer waiting in thread {id}.\n"))
        }
        ThreadCommand::Read { blocker: id } => {
            let request = proto::ReadBlockerRequest { id };
            let value = row(&backend.read_blocker(request).await?);
            (value, format!("Read blocker #{id}.\n"))
        }
    };
    Ok(if json_output {
        format!("{value}\n")
    } else {
        text
    })
}

async fn send_thread(
    backend: &mut Backend,
    mut request: proto::SendThreadRequest,
    key: Option<String>,
) -> Result<(Value, String)> {
    let key = request_key(key);
    request.request_key.clone_from(&key);
    let sent = backend.send_thread(request).await.with_context(|| {
        format!("thread request key {key}; reuse --request-key with the same payload if retrying")
    })?;
    Ok((
        json!({ "thread": sent.thread_id, "message_id": sent.message_id,
            "replayed": sent.replayed, "request_key": key }),
        format!("Sent in thread {}.\n", sent.thread_id),
    ))
}

fn human_row(value: &Value) -> String {
    let mut text = format!(
        "#{} [{}] {}\n{}\n",
        value["id"],
        value["status"].as_str().unwrap_or_default(),
        value["creator"]["name"].as_str().unwrap_or_default(),
        value["body"].as_str().unwrap_or_default()
    );
    if value["needs_answer"] == false {
        text.push_str("(for information)\n");
    }
    if let Some(id) = value["thread"]["id"].as_i64() {
        text.push_str(&format!("Thread {id}\n"));
    }
    text.push_str(&human_written(&value["thread"]["follow_ups"]));
    if let Some(options) = value["choices"]["options"].as_array() {
        text.push_str(&format!(
            "Choices ({}):\n",
            value["choices"]["mode"].as_str().unwrap_or_default()
        ));
        for option in options {
            text.push_str(&format!(
                "  --select {}  {}\n",
                option["id"].as_str().unwrap_or_default(),
                option["label"].as_str().unwrap_or_default()
            ));
        }
    }
    text
}

pub async fn run(
    backend: &mut Backend,
    command: BlockerCommand,
    json_output: bool,
) -> Result<String> {
    let value = match command {
        BlockerCommand::List {
            agent,
            mine,
            include_closed,
            limit,
            after_root_id,
        } => {
            let response = backend
                .list_blockers(proto::ListBlockersRequest {
                    agent,
                    mine,
                    include_closed,
                    limit,
                    after_root_id,
                    ..Default::default()
                })
                .await?;
            list(&response)
        }
        BlockerCommand::Get {
            id,
            limit,
            before_id,
        } => get(&backend
            .get_blocker(proto::GetBlockerRequest {
                id,
                limit,
                before_id,
            })
            .await?),
        BlockerCommand::Put {
            group: _,
            replaces,
            request_key: key,
            options,
            select_many,
            min,
            max,
            thread,
            info,
            body,
        } => {
            let choices = cli_choices(options, select_many, min, max)?;
            let key = request_key(key);
            let response = backend.put_blocker(proto::PutBlockerRequest { body: crate::app::read_body(body)?, replaces, request_key: key.clone(), choices, thread_id: thread, informational: info, ..Default::default() }).await
                .with_context(|| format!("blocker request key {key}; reuse --request-key with the same payload if retrying"))?;
            mutation(&response, &key)
        }
        BlockerCommand::Answer {
            id,
            request_key: key,
            selected,
            answer,
        } => {
            let key = request_key(key);
            let answer = match answer {
                None if !selected.is_empty() => String::new(),
                answer => crate::app::read_body(answer)?,
            };
            let response = backend.answer_blocker(proto::AnswerBlockerRequest { id, answer, request_key: key.clone(), selected, cc: Vec::new() }).await
                .with_context(|| format!("blocker request key {key}; reuse --request-key with the same payload if retrying"))?;
            mutation(&response, &key)
        }
        BlockerCommand::Cancel {
            id,
            request_key: key,
        } => {
            let key = request_key(key);
            let response = backend.cancel_blocker(proto::CancelBlockerRequest { id, request_key: key.clone() }).await
                .with_context(|| format!("blocker request key {key}; reuse --request-key with the same payload if retrying"))?;
            mutation(&response, &key)
        }
    };
    if json_output {
        return Ok(format!("{}\n", serde_json::to_string(&value)?));
    }
    if let Some(rows) = value["blockers"].as_array() {
        let mut text = format!("{} active blockers\n", value["active_count"]);
        for row in rows {
            text.push_str(&human_row(row));
        }
        if value["has_more"] == true {
            text.push_str(&format!(
                "More: --after-root-id {}\n",
                value["next_after_root_id"]
            ));
        }
        Ok(text)
    } else {
        let mut text = human_row(&value["blocker"]);
        if !value["blocker"]["outcome"].is_null() {
            text.push_str(&format!("Outcome: {}\n", value["blocker"]["outcome"]));
        }
        if let Some(history) = value["history"].as_array() {
            text.push_str("History (newest first):\n");
            for version in history {
                text.push_str(&human_row(version));
            }
            if value["has_more"] == true {
                text.push_str(&format!(
                    "More history: --before-id {}\n",
                    value["next_before_id"]
                ));
            }
        }
        if let Some(key) = value["request_key"].as_str() {
            text.push_str(&format!("Request key: {key}\n"));
        }
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_requests_validate_utf8_budgets_before_an_rpc_can_be_made() {
        let mut args = json!({"group":"unused","body":"é".repeat(1024),"request_key":"sizes"});
        assert_eq!(put_request(&args).unwrap().body.len(), 2048);
        args["body"] = json!("é".repeat(1024) + "x");
        let error = format!("{:#}", put_request(&args).unwrap_err());
        assert!(error.contains("2 KiB (2048 UTF-8 bytes)"), "{error}");
        assert!(error.contains("received 2049 bytes"), "{error}");
        args["body"] = json!("Short question");
        args["choices"] = json!({"mode":"select_one","options":[
            {"id":"a","label":"A","detail":"x".repeat(500)},
            {"id":"b","label":"B","detail":"x".repeat(500)}
        ]});
        let error = format!("{:#}", put_request(&args).unwrap_err());
        assert!(error.contains("1 KiB (1024 UTF-8 bytes"), "{error}");
    }
    #[test]
    fn a_thread_reply_may_be_longer_and_ask_nothing() {
        let mut args =
            json!({"body":"x".repeat(8192),"request_key":"k","thread":3,"needs_answer":false});
        let request = put_request(&args).unwrap();
        assert_eq!((request.thread_id, request.informational), (Some(3), true));
        args["needs_answer"] = json!(true);
        assert!(!put_request(&args).unwrap().informational);
        args["replaces"] = json!(4);
        let error = put_request(&args).unwrap_err().to_string();
        assert!(error.contains("not both"), "{error}");
        args["replaces"] = json!(null);
        args["body"] = json!("x".repeat(8193));
        let error = put_request(&args).unwrap_err().to_string();
        assert!(error.contains("8 KiB"), "{error}");
        args["body"] = json!("Short");
        args["needs_answer"] = json!(false);
        args["choices"] = json!({"mode":"select_one","options":[
            {"id":"a","label":"A"},{"id":"b","label":"B"}
        ]});
        let error = put_request(&args).unwrap_err().to_string();
        assert!(error.contains("choices need an answer"), "{error}");
    }
}
