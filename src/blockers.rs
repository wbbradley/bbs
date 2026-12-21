//! Shared blocker formatting and CLI dispatch. The server owns permissions,
//! immutable lifecycle transitions and idempotent writes.

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::backend::Backend;
use crate::cli::BlockerCommand;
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
        _ => "unknown",
    };
    json!({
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
    bbs_core::blocker_limits::validate_body(&args.body)?;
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

fn human_row(value: &Value) -> String {
    let mut text = format!(
        "#{} [{}] {}\n{}\n",
        value["id"],
        value["status"].as_str().unwrap_or_default(),
        value["creator"]["name"].as_str().unwrap_or_default(),
        value["body"].as_str().unwrap_or_default()
    );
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
            body,
        } => {
            let choices = cli_choices(options, select_many, min, max)?;
            let key = request_key(key);
            let response = backend.put_blocker(proto::PutBlockerRequest { body: crate::app::read_body(body)?, replaces, request_key: key.clone(), choices, ..Default::default() }).await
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
}
