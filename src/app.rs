use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::{IsTerminal, Read as _};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::backend::{Backend, Local, Remote};
use crate::cli::{Cli, Command, GroupCommand, HumanCommand, TimerCommand};
use crate::config::Config;
use crate::proto;
use crate::service::{Caller, MAX_BODY_BYTES, fmt_time};

pub fn home_dir() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("$HOME is not set")
}

pub(crate) fn state_dir() -> Result<PathBuf> {
    Ok(home_dir()?.join(".local/state/bbs"))
}

/// Stored timestamps are fixed-width; show them to second precision.
pub(crate) fn display_time(stored: &str) -> String {
    format!("{}Z", &stored[..19.min(stored.len())])
}

pub async fn run(cli: Cli) -> Result<()> {
    let notice = wants_update_notice(&cli);
    let Cli {
        theme,
        token,
        as_human,
        command,
    } = cli;
    // Bare `bbs` opens connect; explicit subcommands behave exactly as before.
    let command = command.unwrap_or(Command::Connect);
    let theme_explicit = crate::ui::theme::init(theme.as_deref())?;
    let dir = match &command {
        Command::Admin {
            state_dir: Some(dir),
            ..
        }
        | Command::Backup {
            state_dir: Some(dir),
            ..
        } => dir.clone(),
        _ => state_dir()?,
    };
    match &command {
        Command::Init {
            server,
            human,
            human_token_stdin,
        } => {
            return init(&dir, server, human, *human_token_stdin, as_human.as_deref()).await;
        }
        Command::Hook { harness } => return crate::hook::run(*harness, &dir).await,
        Command::Headless { .. } => {
            let Command::Headless { command } = command else {
                unreachable!()
            };
            return crate::headless::run(command, &dir, as_human.as_deref()).await;
        }
        Command::Admin { command, .. } => return crate::admin::run(&dir, command),
        Command::Backup { destination, .. } => {
            crate::backup::run(&dir, destination)?;
            println!("Backup saved to {}", destination.display());
            return Ok(());
        }
        _ => {}
    }
    let config = Config::load()?;
    let notice = notice && std::io::stderr().is_terminal();
    let caller = Caller {
        token: token.clone(),
        human: config.human(as_human.as_deref()),
        ..Default::default()
    };
    if let Command::Read {
        limit,
        wait: true,
        json,
        ref mailbox,
        skip_notices,
        ..
    } = command
    {
        let mut wait = crate::mail_wait::MailWait::new(config, dir, caller, limit, mailbox.clone())
            .skip_notices(skip_notices)
            .report(report_to_stderr);
        print!("{}", format_messages(&wait.next().await?, json)?);
        return Ok(());
    }
    if matches!(command, Command::Connect) {
        let opener = crate::connect::Opener {
            config: config.clone(),
            dir: dir.clone(),
            caller: caller.clone(),
        };
        let start = match Backend::open(&config, &dir, caller).await {
            Ok(backend) => crate::connect::Start::Online(Box::new(backend)),
            // Unreachable, not refused: the history saved for this board.
            Err(e) => match crate::connect::unreachable(&e)
                .then(|| crate::connect::offline_start(&opener))
                .flatten()
            {
                Some(start) => start,
                None => return Err(e),
            },
        };
        return crate::connect::run(start, opener, theme_explicit).await;
    }
    let mut backend = Backend::open(&config, &dir, caller).await?;
    match command {
        Command::View(args) => crate::view::run(&mut backend, args).await,
        Command::Connect => unreachable!("connect starts above"),
        Command::Read { wait: true, .. } => unreachable!("read --wait starts above"),
        Command::Drain { command, json } => crate::drain::run(&mut backend, command, json).await,
        command => {
            print!("{}", dispatch(&mut backend, command).await?);
            if notice && let Some(line) = crate::protocol::update_notice() {
                eprintln!("{line}");
            }
            Ok(())
        }
    }
}

/// Tell whoever watches stderr that the wait is reconnecting, once per outage.
/// Stdout stays the mail alone.
fn report_to_stderr(report: crate::mail_wait::Report<'_>) {
    match report {
        crate::mail_wait::Report::Lost { error, delay } => eprintln!(
            "bbs: lost the connection to the server ({error:#}); reconnecting (next try in {}s) and still waiting for mail",
            delay.as_secs().max(1)
        ),
        crate::mail_wait::Report::Restored => {
            eprintln!("bbs: reconnected; still waiting for mail")
        }
        // Only a persistent wait retries refusals.
        crate::mail_wait::Report::Refused { .. } => {}
    }
}

/// Only humans see the update notice. Agents pass `--token`, except when they
/// `register`, which runs before they have one.
fn wants_update_notice(cli: &Cli) -> bool {
    cli.token.is_none() && !matches!(cli.command, Some(Command::Register { .. }))
}

async fn dispatch(backend: &mut Backend, command: Command) -> Result<String> {
    Ok(match command {
        Command::Init { .. }
        | Command::Hook { .. }
        | Command::Headless { .. }
        | Command::Serve { .. }
        | Command::Admin { .. }
        | Command::Backup { .. }
        | Command::Version { .. }
        | Command::Setup(_)
        | Command::View(_)
        | Command::Drain { .. }
        | Command::Connect => {
            unreachable!()
        }
        Command::Human {
            command: HumanCommand::Add { name },
        } => {
            backend
                .add_human(proto::AddHumanRequest { name: name.clone() })
                .await?;
            format!("Added human {name}.\n")
        }
        Command::Blocker { command, json } => crate::blockers::run(backend, command, json).await?,
        Command::Thread { command, json } => {
            crate::blockers::run_thread(backend, command, json).await?
        }
        Command::Timer { command } => match command {
            TimerCommand::Add { agent, when, text } => {
                let req = proto::TimerAddRequest {
                    agent,
                    when,
                    body: text,
                };
                let t = backend.timer_add(req).await?;
                format!("Timer {} for {}: {}.\n", t.id, t.agent, timer_schedule(&t))
            }
            TimerCommand::List { agent } => {
                let r = backend
                    .timer_list(proto::TimerListRequest { agent })
                    .await?;
                r.timers.iter().map(timer_line).collect()
            }
            TimerCommand::Rm { id } => {
                let t = backend
                    .timer_remove(proto::TimerRemoveRequest { id })
                    .await?;
                format!("Removed timer {} for {}.\n", t.id, t.agent)
            }
            TimerCommand::Edit {
                id,
                text,
                next_run,
                repeat,
            } => {
                if text.is_none() && next_run.is_none() && repeat.is_none() {
                    anyhow::bail!("nothing to change: pass --text, --next-run or --repeat");
                }
                let req = proto::TimerUpdateRequest {
                    id,
                    body: text,
                    next_run,
                    repeat,
                };
                let t = backend.timer_update(req).await?;
                format!("Timer {} for {}: {}.\n", t.id, t.agent, timer_schedule(&t))
            }
        },
        Command::Group { command } => match command {
            GroupCommand::Register { group, description } => {
                let r = backend
                    .group_register(proto::GroupRegisterRequest { group, description })
                    .await?;
                format!("Registered group @{}.\n", r.group)
            }
            GroupCommand::Describe {
                group,
                description,
                clear,
            } => {
                // Clap requires exactly one of a description or --clear.
                let req = proto::GroupDescribeRequest { group, description };
                let r = backend.group_describe(req).await?;
                if clear {
                    format!("Cleared the description of @{}.\n", r.group)
                } else {
                    format!("Updated the description of @{}.\n", r.group)
                }
            }
            GroupCommand::Delete { group } => {
                let r = backend.group_delete(proto::GroupRequest { group }).await?;
                format!("Archived group @{}.\n", r.group)
            }
            GroupCommand::Join { group } => {
                let r = backend.group_join(proto::GroupRequest { group }).await?;
                if r.joined {
                    format!("Joined @{}.\n", r.group)
                } else {
                    format!("Already in @{}.\n", r.group)
                }
            }
            GroupCommand::Leave { group } => {
                let r = backend.group_leave(proto::GroupRequest { group }).await?;
                format!("Left @{}.\n", r.group)
            }
            GroupCommand::Add { group, agents } => {
                let r = backend
                    .group_add(proto::GroupAddRequest { group, agents })
                    .await?;
                let mut out = String::new();
                if !r.added.is_empty() {
                    writeln!(out, "Added {} to @{}.", r.added.join(", "), r.group)?;
                }
                if !r.already.is_empty() {
                    writeln!(out, "Already in @{}: {}.", r.group, r.already.join(", "))?;
                }
                out
            }
            GroupCommand::Remove { group, agent } => {
                let req = proto::GroupRemoveRequest { group, agent };
                let r = backend.group_remove(req).await?;
                format!("Removed {} from @{}.\n", r.agent, r.group)
            }
            GroupCommand::Grant { group, agent } => {
                set_group_writer(backend, group, agent, true).await?
            }
            GroupCommand::Revoke { group, agent } => {
                set_group_writer(backend, group, agent, false).await?
            }
            GroupCommand::List { json } => {
                format_groups(&backend.group_list().await?.groups, json)?
            }
        },
        Command::Register { name, note } => {
            let req = proto::RegisterRequest {
                name: Some(name),
                note,
                pwd: std::env::current_dir()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default(),
                hostname: gethostname::gethostname().to_string_lossy().into_owned(),
            };
            let r = backend.register(req).await?;
            format!("Welcome to the BBS. {}\n", identity_line(&r.name, &r.token))
        }
        Command::Status { text } => {
            backend.set_status(proto::SetStatusRequest { text }).await?;
            "Status updated.\n".to_string()
        }
        Command::Bye => format!("Goodbye, {}.\n", backend.bye().await?.name),
        Command::Retire { agent } => {
            let r = backend.retire(proto::RetireRequest { agent }).await?;
            format!("Retired {}.\n", r.name)
        }
        Command::RotateToken { agent } => {
            let r = backend
                .rotate_agent_token(proto::RetireRequest { agent })
                .await?;
            format!(
                "Rotated {name}'s token; the old one no longer works. {name} accesses BBS with `bbs --token {token} ...`\n",
                name = r.name,
                token = r.token
            )
        }
        Command::Focus { agent, off } => {
            let r = backend
                .set_focus(proto::SetFocusRequest {
                    agent,
                    focused: !off,
                })
                .await?;
            match (off, r.changed) {
                (false, true) => format!(
                    "{} is in focus mode and was told so: only your direct messages reach it, and it can message only you.\n",
                    r.agent
                ),
                (false, false) => format!("{} is already in focus mode.\n", r.agent),
                (true, true) => format!(
                    "{} left focus mode and was told so; others can reach it again.\n",
                    r.agent
                ),
                (true, false) => format!("{} is not in focus mode.\n", r.agent),
            }
        }
        Command::SendOnly { agent, off } => {
            let r = backend
                .set_send_only(proto::SetSendOnlyRequest {
                    agent,
                    send_only: !off,
                })
                .await?;
            match (off, r.changed) {
                (false, true) => {
                    format!("{} is send-only: drains do not wait for it.\n", r.agent)
                }
                (false, false) => format!("{} is already send-only.\n", r.agent),
                (true, true) => format!(
                    "{} is no longer send-only: new drains wait for it.\n",
                    r.agent
                ),
                (true, false) => format!("{} is not send-only.\n", r.agent),
            }
        }
        Command::Send {
            to,
            cc,
            mailbox,
            request_key,
            body,
        } => {
            let new_mailbox = mailbox.as_deref() == Some("new");
            let req = proto::SendRequest {
                cc,
                to,
                body: read_body(body)?,
                control: None,
                reply_to: None,
                not_to_owner: false,
                mailbox: mailbox.filter(|_| !new_mailbox),
                new_mailbox,
                request_key,
            };
            let r = backend.send(req).await?;
            let mut out = match (r.recipients, &r.mailbox) {
                (Some(n), _) => format!("Sent to {} ({n} recipients).\n", r.to),
                (None, Some(mailbox)) => format!("Sent to {} from mailbox {mailbox}.\n", r.to),
                (None, None) => format!("Sent to {}.\n", r.to),
            };
            if r.replayed {
                out = format!("Already sent with this request key; not sent again. {out}");
            }
            if !r.skipped.is_empty() {
                let _ = writeln!(
                    out,
                    "Not sent to members in focus mode: {}.",
                    r.skipped.join(", ")
                );
            }
            out
        }
        Command::Reply {
            message_id,
            mailbox,
            all,
            without,
            cc,
            body,
        } => {
            let body = read_body(body)?;
            if all || !cc.is_empty() {
                let options = ReplyOptions {
                    all,
                    without,
                    cc,
                    not_to_owner: false,
                };
                return match reply_planned(backend, message_id, body, options).await? {
                    Replied::Sent(done) => Ok(format!("{done}\n")),
                    Replied::Offered(plan) => anyhow::bail!(
                        "{}.\nbbs: nothing was sent. To send a plain reply to {} instead, run:\n  \
                         bbs reply {message_id}{} BODY",
                        plan.offer,
                        plan.to,
                        plan.cc
                            .iter()
                            .map(|c| format!(" --cc {c}"))
                            .collect::<String>()
                    ),
                };
            }
            let req = proto::SendRequest {
                mailbox,
                ..reply_request(message_id, body)
            };
            let r = backend.send(req).await?;
            match r.mailbox {
                Some(mailbox) => format!("Replied to {} from mailbox {mailbox}.\n", r.to),
                None => format!("Replied to {}.\n", r.to),
            }
        }
        Command::Read {
            limit,
            archived,
            since,
            json,
            mailbox,
            ..
        } => {
            let req = proto::ReadRequest {
                limit,
                archived,
                since: since
                    .map(|s| parse_time("--since", &s, Utc::now()))
                    .transpose()?,
                mailbox,
            };
            format_messages(&backend.read(req).await?.messages, json)?
        }
        Command::Whoami { address } => {
            let me = backend.whoami().await?;
            if address {
                let address = me
                    .address
                    .context("this server does not report addresses (local-ids.v1)")?;
                format!("{address}\n")
            } else {
                format!("{}\n", me.name)
            }
        }
        Command::Agents { all, json } => {
            let r = backend
                .list_agents(proto::ListAgentsRequest { all })
                .await?;
            if json {
                agents_json(&r)?
            } else {
                format_agents(&r)
            }
        }
        Command::Find {
            terms,
            namespaces,
            participants,
            since,
            until,
            page_size,
            page_token,
        } => {
            let req = crate::headless::find::request(&serde_json::json!({
                "terms": terms,
                "namespaces": namespaces,
                "participants": participants,
                "since": since,
                "until": until,
                "page_size": page_size,
                "page_token": page_token,
            }))?;
            let resp = backend.find(req.clone()).await?;
            crate::headless::find::text(&req, &resp)
        }
        Command::HubGroup(c) => {
            use crate::cli::HubGroupCommand as H;
            use crate::headless::hub_groups as hg;
            use serde_json::json;
            match c {
                H::List {
                    after,
                    namespace,
                    page_token,
                } => hg::format_groups(
                    &backend
                        .hub_groups(hg::groups_request(&json!({
                            "after": after, "namespace": namespace, "page_token": page_token,
                        })))
                        .await?,
                ),
                H::Show { group, page_token } => hg::format_group(
                    &backend
                        .hub_group(hg::group_request(&json!({
                            "group": group, "page_token": page_token,
                        }))?)
                        .await?,
                ),
                H::History {
                    group,
                    page_size,
                    page_token,
                    message,
                } => hg::format_history(
                    &backend
                        .hub_group_history(hg::history_request(&json!({
                            "group": group, "page_size": page_size, "page_token": page_token,
                            "message": message,
                        }))?)
                        .await?,
                ),
                H::Post {
                    group,
                    body,
                    sender,
                    thread_root,
                    in_reply_to,
                    cc,
                } => {
                    let body = read_body(Some(body))?;
                    hg::format_post(
                        &backend
                            .hub_group_post(hg::post_request(&json!({
                                "group": group, "body": body, "sender": sender,
                                "thread_root": thread_root, "in_reply_to": in_reply_to,
                                "cc": cc,
                            }))?)
                            .await?,
                    )
                }
                H::Thread { group, root } => {
                    let (group, root) =
                        hg::thread_request(&json!({ "group": group, "root": root }))?;
                    hg::read_thread(backend, group, &root).await?
                }
            }
        }
        Command::FindContext {
            namespace,
            direction,
            page_size,
            cursor,
        } => {
            let req = crate::headless::find::context_request(&serde_json::json!({
                "namespace": namespace,
                "direction": direction,
                "page_size": page_size,
                "cursor": cursor,
            }))?;
            let resp = backend.find_context(req.clone()).await?;
            crate::headless::find::text_context(&req, &resp)
        }
        Command::Directory {
            namespace,
            alias,
            id,
            limit,
            json,
        } => {
            let req = proto::RemoteDirectoryRequest {
                namespace: namespace.trim().to_string(),
                alias: alias.unwrap_or_default().trim().to_string(),
                entity_id: id.unwrap_or_default().trim().to_string(),
                ..Default::default()
            };
            let limit = (limit as usize).min(MAX_DIRECTORY_LIMIT);
            let (entities, more) = remote_directory(backend, req.clone(), limit).await?;
            if more {
                eprintln!("(more exist; only the first {limit} are shown)");
            }
            if json {
                directory_json(&entities)?
            } else {
                format_directory(&req, &entities)
            }
        }
    })
}

/// The most entities one `bbs directory` listing shows, and its default.
pub(crate) const MAX_DIRECTORY_LIMIT: usize = 2000;
/// The largest page a remote home is asked for.
const DIRECTORY_PAGE: usize = 100;

/// The pages of a remote directory listing, up to `limit` entities; true
/// when there are more.
pub(crate) async fn remote_directory(
    backend: &mut Backend,
    mut req: proto::RemoteDirectoryRequest,
    limit: usize,
) -> Result<(Vec<proto::RemoteEntity>, bool)> {
    let mut entities = Vec::new();
    loop {
        let want = limit
            .saturating_sub(entities.len())
            .clamp(1, DIRECTORY_PAGE);
        req.page_size = want as u32;
        let page = backend.remote_directory(req.clone()).await?;
        entities.extend(page.entities);
        if entities.len() >= limit || page.next_page_token.is_empty() {
            let more = entities.len() > limit || !page.next_page_token.is_empty();
            entities.truncate(limit);
            return Ok((entities, more));
        }
        req.page_token = page.next_page_token;
    }
}

/// Whether `c` is invisible formatting another home could use to disguise
/// text: bidirectional overrides, embeddings, isolates and marks, and
/// zero-width characters.
fn invisible(c: char) -> bool {
    matches!(
        c,
        '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'
            | '\u{2066}'..='\u{2069}'
            | '\u{061C}'
            | '\u{FEFF}'
    )
}

/// Remote text as shown: without invisible formatting characters.
fn visible(text: &str) -> String {
    text.chars().filter(|c| !invisible(*c)).collect()
}

/// Remote text shown on one line: control characters become spaces, and
/// invisible formatting is dropped.
fn one_line(text: &str) -> String {
    visible(text)
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_string()
}

/// One line per entity: `id:ENTITY@NAMESPACE  kind  display name  [aliases]`,
/// the first column as `bbs send --to` takes it.
pub(crate) fn format_directory(
    req: &proto::RemoteDirectoryRequest,
    entities: &[proto::RemoteEntity],
) -> String {
    if entities.is_empty() {
        let ns = &req.namespace;
        return match (req.alias.as_str(), req.entity_id.as_str()) {
            ("", "") => format!("No entities are published in {ns}.\n"),
            (alias, "") => format!("No entity in {ns} has the alias {alias}.\n"),
            (_, id) => format!("No entity {id} in {ns}.\n"),
        };
    }
    let rows: Vec<[String; 3]> = entities
        .iter()
        .map(|e| {
            let mut kind = one_line(&e.kind);
            if e.lifecycle == "retired" {
                kind.push_str(" (retired)");
            }
            let mut name = one_line(&e.display_name);
            if !e.aliases.is_empty() {
                let aliases: Vec<_> = e.aliases.iter().map(|a| one_line(a)).collect();
                let _ = write!(name, "  [{}]", aliases.join(", "));
            }
            [format!("id:{}@{}", e.entity_id, e.namespace), kind, name]
        })
        .collect();
    let width = |i: usize| rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0);
    let (id_w, kind_w) = (width(0), width(1));
    let mut out = String::new();
    for [id, kind, name] in rows {
        let line = format!("{id:<id_w$}  {kind:<kind_w$}  {name}");
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

/// Remote text in JSON is escaped where it is a control character, but
/// invisible formatting is dropped, as in text.
#[derive(Serialize)]
struct DirectoryJson<'a> {
    /// As `bbs send --to` takes it: `id:ENTITY@NAMESPACE`.
    id: String,
    namespace: &'a str,
    entity_id: &'a str,
    kind: String,
    display_name: String,
    aliases: Vec<String>,
    description: String,
    /// "active", "retired", or "" when the remote home does not say.
    lifecycle: &'a str,
}

pub(crate) fn directory_json(entities: &[proto::RemoteEntity]) -> Result<String> {
    json_lines(entities.iter().map(|e| DirectoryJson {
        id: format!("id:{}@{}", e.entity_id, e.namespace),
        namespace: &e.namespace,
        entity_id: &e.entity_id,
        kind: visible(&e.kind),
        display_name: visible(&e.display_name),
        aliases: e.aliases.iter().map(|a| visible(a)).collect(),
        description: visible(&e.description),
        lifecycle: &e.lifecycle,
    }))
}

/// Validate remote enrollment before saving credentials or changing config.
async fn init(
    dir: &Path,
    server: &Option<String>,
    human: &Option<String>,
    human_token_stdin: bool,
    as_human: Option<&str>,
) -> Result<()> {
    let mut config = Config::load()?;
    if let Some(server) = server {
        if config.server.as_ref() != Some(server) {
            config.human_token = None;
        }
        config.server = Some(server.clone());
    }
    if let Some(addr) = config.server.clone() {
        let mut backend = Backend::Remote(Remote::connect(&addr, Caller::default()).await?);
        let info = backend.server_info().await?;
        // A token saved by an earlier init, rather than one given now.
        let saved = config.human_token.is_some() && !human_token_stdin;
        if human_token_stdin {
            let mut token = String::new();
            std::io::stdin().take(4097).read_to_string(&mut token)?;
            anyhow::ensure!(token.len() <= 4096, "human token input is too long");
            config.human_token = Some(token.trim().to_string());
        }
        if info.require_human_token && config.human_token.is_none() {
            config.human_token = Some(prompt_human_token(
                "human token required; pass --human-token-stdin or run in a terminal",
            )?);
        }
        let name = if let Some(token) = config.human_token.clone() {
            let as_token = |token: String| Caller {
                human_token: Some(token),
                human: human.clone().or_else(|| as_human.map(str::to_string)),
                ..Default::default()
            };
            backend.set_caller(as_token(token));
            match backend.whoami().await {
                Ok(me) => me.name,
                // The saved token was rotated or revoked: ask for the new one.
                Err(err) if saved && crate::headless::rejected_credential(&err) => {
                    let token = prompt_human_token(
                        "the saved human token was rejected; pass the new one with \
                         --human-token-stdin or run in a terminal",
                    )?;
                    backend.set_caller(as_token(token.clone()));
                    let name = backend.whoami().await?.name;
                    config.human_token = Some(token);
                    name
                }
                Err(err) => return Err(err),
            }
        } else {
            let name = human
                .clone()
                .or_else(|| config.human(as_human))
                .context("$USER is not set; pass --human <name>")?;
            backend
                .ensure_human(proto::EnsureHumanRequest { name: name.clone() })
                .await?;
            name
        };
        config.human = Some(name.clone());
        config.write()?;
        println!("BBS configured for server {addr}\nHuman: {name}");
    } else {
        let name = human
            .clone()
            .or_else(|| config.human(as_human))
            .context("$USER is not set; pass --human <name>")?;
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let mut backend = Backend::Local(Local::open(dir, Caller::default())?);
        backend
            .ensure_human(proto::EnsureHumanRequest { name: name.clone() })
            .await?;
        if human.is_some() {
            config.human = Some(name.clone());
            config.write()?;
        }
        println!("BBS initialized at {}\nHuman: {name}", dir.display());
    }
    Ok(())
}

/// A human token typed at a hidden prompt; `refusal` when there is no terminal.
fn prompt_human_token(refusal: &str) -> Result<String> {
    anyhow::ensure!(std::io::stdin().is_terminal(), "{refusal}");
    Ok(rpassword::prompt_password("Human token: ")?
        .trim()
        .to_string())
}

/// One JSON object per line. Every field is always present; absent values are
/// null. Names are bare (no `@`), timestamps are stored RFC3339 UTC strings.
fn json_lines<T: Serialize>(items: impl IntoIterator<Item = T>) -> Result<String> {
    let mut out = String::new();
    for item in items {
        out.push_str(&serde_json::to_string(&item)?);
        out.push('\n');
    }
    Ok(out)
}

#[derive(Serialize)]
struct GroupJson<'a> {
    name: &'a str,
    members: &'a [String],
    description: Option<&'a str>,
    /// Null from servers without group-writers.v1.
    writers: Option<&'a [String]>,
}

#[derive(Serialize)]
struct MessageJson<'a> {
    id: i64,
    created_at: &'a str,
    from: &'a str,
    from_kind: &'static str,
    /// The sending agent's human; null for humans and unknown owners.
    from_owner: Option<&'a str>,
    /// A human sender's reply mailbox; null otherwise.
    from_mailbox: Option<&'a str>,
    /// Direct recipient; null for broadcasts.
    to: Option<&'a str>,
    /// The recipient human's reply mailbox; null otherwise.
    to_mailbox: Option<&'a str>,
    /// Broadcast group; null for direct messages.
    group: Option<&'a str>,
    body: &'a str,
    /// The timer that sent it; null for other messages.
    timer: Option<i64>,
    /// A group copy from another installation (`from` is the group): its
    /// original sender. Null otherwise.
    original_from: Option<&'a str>,
    /// With `original_from`: it is only the group's home's claim.
    reported: bool,
    /// A membership notice, or a notice a Hub group sent itself (with no
    /// sender to reply to): what `read --wait --skip-notices` skips.
    notice: bool,
    /// The message this one answers: its id here, or `NAMESPACE:MESSAGE_ID`
    /// when this server does not have it. Null otherwise.
    in_reply_to: Option<&'a str>,
    /// Who else the message was sent to (D138), as `to` shows them.
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    cc: &'a [String],
    /// The thread the message names (D133): its group, `id:ENTITY@NAMESPACE`,
    /// and root, `NAMESPACE:ID`. Only a group copy is in it; anything else
    /// claims it (D138).
    #[serde(skip_serializing_if = "Option::is_none")]
    thread_group: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thread_root: Option<&'a str>,
    /// The thread its human wrote it in, to reply to with `bbs blocker put
    /// --thread`.
    #[serde(skip_serializing_if = "Option::is_none")]
    thread: Option<i64>,
}

#[derive(Serialize)]
struct AgentJson<'a> {
    name: &'a str,
    kind: &'static str,
    retired: bool,
    owner: Option<&'a str>,
    /// Null for humans, who receive every group broadcast.
    groups: Option<&'a [String]>,
    active_at: &'a str,
    hostname: Option<&'a str>,
    pwd: Option<&'a str>,
    status: Option<&'a str>,
    /// When its owner put it in focus mode; null when not focused.
    focused_at: Option<&'a str>,
    /// Whether its owner marked it send-only; false for humans.
    send_only: bool,
    /// Its canonical address, `id:ENTITY@NAMESPACE`; null for humans and on
    /// servers without local-ids.v1.
    address: Option<&'a str>,
    /// The client it last called with: kind, version and since when; null
    /// for humans, before it reported one, and on older servers.
    client: Option<ClientJson<'a>>,
}

#[derive(Serialize)]
struct ClientJson<'a> {
    kind: &'a str,
    version: &'a str,
    since: &'a str,
}

fn kind_name(kind: proto::Kind) -> &'static str {
    match kind {
        proto::Kind::Agent => "agent",
        proto::Kind::Human => "human",
        proto::Kind::Remote => "remote",
        proto::Kind::Unspecified => "unspecified",
    }
}

pub(crate) fn format_groups(groups: &[proto::Group], json: bool) -> Result<String> {
    if json {
        return json_lines(groups.iter().map(|g| GroupJson {
            name: &g.name,
            members: &g.members,
            description: g.description.as_deref(),
            writers: g.writers.as_ref().map(|w| &w.names[..]),
        }));
    }
    let mut out = String::new();
    for g in groups {
        let members = if g.members.is_empty() {
            "(no agents)".to_string()
        } else {
            g.members
                .iter()
                .map(|m| match &g.writers {
                    Some(w) if w.names.contains(m) => format!("{m} [w]"),
                    _ => m.clone(),
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        writeln!(out, "@{}: {members}", g.name)?;
        // Indented under its group so member parsing stays one `@group: ...` row.
        if let Some(description) = &g.description {
            writeln!(out, "  {description}")?;
        }
    }
    Ok(out)
}

async fn set_group_writer(
    backend: &mut Backend,
    group: String,
    agent: String,
    grant: bool,
) -> Result<String> {
    let req = proto::SetGroupWriterRequest {
        group,
        agent,
        grant,
    };
    let r = backend.set_group_writer(req).await?;
    Ok(match (grant, r.changed) {
        (true, true) => format!("Granted write on @{} to {}.\n", r.group, r.agent),
        (false, true) => format!("Revoked write on @{} from {}.\n", r.group, r.agent),
        (true, false) => format!("{} already has write on @{}.\n", r.agent, r.group),
        (false, false) => format!("{} already lacks write on @{}.\n", r.agent, r.group),
    })
}

pub(crate) fn identity_line(name: &str, token: &str) -> String {
    format!("Your name is \"{name}\", access BBS with `bbs --token {token} ...`")
}

/// The message body from the argument, or from stdin when omitted or "-".
/// Read one byte past the limit so the service can reject oversized bodies.
pub(crate) fn read_body(body: Option<String>) -> Result<String> {
    match body {
        Some(b) if b != "-" => Ok(b),
        _ => {
            let mut s = String::new();
            std::io::stdin()
                .take(MAX_BODY_BYTES as u64 + 1)
                .read_to_string(&mut s)
                .context("reading message body from stdin")?;
            Ok(s)
        }
    }
}

/// Resolve a time flag (RFC3339, or a duration like 2h meaning that long ago)
/// to RFC3339.
pub(crate) fn parse_time(flag: &str, s: &str, now: DateTime<Utc>) -> Result<String> {
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Ok(fmt_time(t.with_timezone(&Utc)));
    }
    let d = humantime::parse_duration(s)
        .with_context(|| format!("invalid {flag} {s:?}: expected RFC3339 or a duration like 2h"))?;
    Ok(fmt_time(now - chrono::Duration::from_std(d)?))
}

/// When a timer runs: "every 1h, next at …" or "once at …".
pub(crate) fn timer_schedule(t: &proto::Timer) -> String {
    match &t.repeat {
        Some(repeat) => format!("{repeat}, next at {}", display_time(&t.next_run)),
        None => format!("once at {}", display_time(&t.next_run)),
    }
}

/// One timer per line: id, agent, schedule, creator, and text.
pub(crate) fn timer_line(t: &proto::Timer) -> String {
    format!(
        "{}  {}  {}  from {}: {}\n",
        t.id,
        t.agent,
        timer_schedule(t),
        t.creator,
        t.body.replace('\n', " ")
    )
}

/// A reply to message `id`: no recipient, which the server picks. A server
/// that predates replies ignores `reply_to` and refuses the empty recipient.
pub(crate) fn reply_request(id: i64, body: String) -> proto::SendRequest {
    proto::SendRequest {
        cc: Vec::new(),
        to: String::new(),
        body,
        control: None,
        reply_to: Some(id),
        not_to_owner: false,
        mailbox: None,
        new_mailbox: false,
        request_key: None,
    }
}

/// A reply's choices beyond its text (D138).
pub(crate) struct ReplyOptions {
    /// Reply-all: the original recipient and cc as well as the sender.
    pub all: bool,
    /// Trims reply-all's list, by entity.
    pub without: Vec<String>,
    /// Added to the reply, and with `all` to reply-all's list.
    pub cc: Vec<String>,
    /// As [`proto::SendRequest::not_to_owner`], for a plain reply.
    pub not_to_owner: bool,
}

/// How a planned reply turned out.
pub(crate) enum Replied {
    /// Sent: what was done, in a sentence.
    Sent(String),
    /// Not sent: a reply-all that can't be sent as asked, with why
    /// (`offer`) and the plain reply offered instead.
    Offered(proto::PlanReplyResponse),
}

/// Reply to message `id` with cc or to all (D138): the server plans it
/// (PlanReply), then it is sent as planned. A cc who never received the
/// message gets a short quote of it ahead of `body`; a reply-all in a Hub
/// group is a follow-up in its thread, posted as the caller. Nothing is sent
/// when the plan offers the plain reply instead.
pub(crate) async fn reply_planned(
    backend: &mut Backend,
    id: i64,
    body: String,
    mut o: ReplyOptions,
) -> Result<Replied> {
    // An agent whose ordinary replies reach its owner never cc's the owner
    // through reply-all, whatever the original named.
    if o.not_to_owner
        && o.all
        && let Some(owner) = backend.whoami().await?.owner
    {
        o.without.push(owner);
    }
    let plan = backend
        .plan_reply(proto::PlanReplyRequest {
            message_id: id,
            all: o.all,
            without: o.without,
            cc: o.cc,
        })
        .await?;
    if !plan.offer.is_empty() {
        return Ok(Replied::Offered(plan));
    }
    let cc_note = match plan.cc.is_empty() {
        true => String::new(),
        false => format!(" cc {}", plan.cc.join(", ")),
    };
    if let Some(group) = plan.group {
        let shown = format!("{}@{}", group.entity_id, group.namespace);
        let root = plan.thread_root.clone();
        let r = backend
            .hub_group_post(proto::HubGroupPostRequest {
                group: Some(group),
                sender: String::new(),
                body,
                thread_root: plan.thread_root,
                in_reply_to: plan.in_reply_to,
                cc: plan.cc,
            })
            .await?;
        return Ok(Replied::Sent(format!(
            "Replied to all in thread {root} of {shown}{cc_note} (message {}, {}).",
            r.message_id, r.state
        )));
    }
    let req = proto::SendRequest {
        cc: plan.cc,
        not_to_owner: o.not_to_owner,
        ..reply_request(id, format!("{}{body}", plan.quote))
    };
    let r = backend.send(req).await?;
    Ok(Replied::Sent(format!("Replied to {}{cc_note}.", r.to)))
}

/// ` (reply to REF)` for a message that answers another, else nothing.
pub(crate) fn reply_marker(m: &proto::Message) -> String {
    m.in_reply_to
        .as_deref()
        .map(|r| format!(" (reply to {r})"))
        .unwrap_or_default()
}

/// The thread a message names (D133), else nothing. A group copy is in the
/// group's thread; anything else, such as a cc of a follow-up, only claims
/// it (D138 item 4): the group may have refused it, so the thread as the
/// group admitted it is read from the group's history.
pub(crate) fn thread_marker(m: &proto::Message) -> String {
    if let Some(id) = m.thread_id {
        return format!(" (thread {id}: reply with bbs blocker put --thread {id})");
    }
    let (Some(group), Some(root)) = (&m.thread_group, &m.thread_root) else {
        return String::new();
    };
    let group = group.strip_prefix("id:").unwrap_or(group);
    if m.original_from.is_some() || m.group_notice == Some(true) {
        format!(" (in thread {root} of {group})")
    } else {
        format!(
            " (claims thread {root} of {group}, unverified: read it with `bbs hub-group thread {group} {root}`)"
        )
    }
}

/// ` cc A, B` for a message sent with cc (D138), else nothing.
pub(crate) fn cc_marker(m: &proto::Message) -> String {
    if m.cc.is_empty() {
        String::new()
    } else {
        format!(" cc {}", m.cc.join(", "))
    }
}

pub(crate) fn format_messages(msgs: &[proto::Message], json: bool) -> Result<String> {
    if json {
        return json_lines(msgs.iter().map(|m| MessageJson {
            id: m.id,
            created_at: &m.created_at,
            from: &m.from_name,
            from_kind: kind_name(m.from_kind()),
            from_owner: m.from_owner.as_deref(),
            from_mailbox: m.from_mailbox.as_deref(),
            to: m.to_name.as_deref(),
            to_mailbox: m.to_mailbox.as_deref(),
            group: m.to_group.as_deref(),
            body: &m.body,
            timer: m.timer_id,
            original_from: m.original_from.as_deref(),
            reported: m.reported == Some(true),
            notice: m.is_notice() || m.group_notice == Some(true),
            in_reply_to: m.in_reply_to.as_deref(),
            cc: &m.cc,
            thread_group: m.thread_group.as_deref(),
            thread_root: m.thread_root.as_deref(),
            thread: m.thread_id,
        }));
    }
    let mut out = String::new();
    for (i, m) in msgs.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let from = m.group_copy_sender().unwrap_or_else(|| {
            let marker = match m.from_kind() {
                proto::Kind::Human => " (human)",
                proto::Kind::Remote => " (remote)",
                _ => "",
            };
            format!("{}{marker}", m.sender_display_name())
        });
        let to = match &m.to_group {
            Some(g) => format!("@{g}"),
            None => m.recipient_name().unwrap_or_default(),
        };
        let timer = m
            .timer_id
            .map(|id| format!(" (timer {id})"))
            .unwrap_or_default();
        writeln!(
            out,
            "[{}] from {from} to {to}{} (id {}){}{}{timer}:",
            display_time(&m.created_at),
            cc_marker(m),
            m.id,
            reply_marker(m),
            thread_marker(m),
        )?;
        out.push_str(m.body.trim_end_matches('\n'));
        out.push('\n');
    }
    Ok(out)
}

fn agents_json(r: &proto::ListAgentsResponse) -> Result<String> {
    let humans = r.humans.iter().map(|h| AgentJson {
        name: &h.name,
        kind: "human",
        retired: false,
        owner: None,
        groups: None,
        active_at: &h.active_at,
        hostname: None,
        pwd: None,
        status: None,
        focused_at: None,
        send_only: false,
        address: None,
        client: None,
    });
    let agents = r.agents.iter().map(|a| AgentJson {
        name: &a.name,
        kind: "agent",
        retired: a.retired,
        owner: a.owner.as_deref(),
        groups: Some(&a.groups),
        active_at: &a.active_at,
        hostname: Some(&a.hostname),
        pwd: Some(&a.pwd),
        status: a.status.as_deref(),
        focused_at: a.focused_at.as_deref(),
        send_only: a.send_only,
        address: a.address.as_deref(),
        client: a.client.as_ref().map(|c| ClientJson {
            kind: &c.kind,
            version: &c.version,
            since: &c.since,
        }),
    });
    json_lines(humans.chain(agents))
}

pub(crate) fn format_agents(r: &proto::ListAgentsResponse) -> String {
    let mut table: Vec<[String; 9]> = vec![[
        "NAME".into(),
        "KIND".into(),
        "OWNER".into(),
        "GROUPS".into(),
        "ACTIVE_AT".into(),
        "WHERE".into(),
        "STATUS".into(),
        "ADDRESS".into(),
        "CLIENT".into(),
    ]];
    for h in &r.humans {
        table.push([
            h.name.clone(),
            "human".into(),
            "-".into(),
            "*".into(),
            display_time(&h.active_at),
            String::new(),
            String::new(),
            "-".into(),
            "-".into(),
        ]);
    }
    for a in &r.agents {
        let kind = match (a.retired, a.focused_at.is_some()) {
            (true, _) => "retired",
            (false, true) => "focused",
            (false, false) => "agent",
        };
        let g = a.groups.join(",");
        table.push([
            a.name.clone(),
            kind.into(),
            a.owner.clone().unwrap_or_else(|| "-".into()),
            if g.is_empty() { "-".into() } else { g },
            display_time(&a.active_at),
            format!("{}:{}", a.hostname, a.pwd),
            a.status.clone().unwrap_or_default(),
            a.address.clone().unwrap_or_else(|| "-".into()),
            a.client
                .as_ref()
                .map_or_else(|| "-".into(), |c| format!("{}/{}", c.kind, c.version)),
        ]);
    }
    render_table(&table)
}

fn render_table(rows: &[[String; 9]]) -> String {
    let mut widths: HashMap<usize, usize> = HashMap::new();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            let w = widths.entry(i).or_default();
            *w = (*w).max(cell.chars().count());
        }
    }
    let mut out = String::new();
    for row in rows {
        let mut line = String::new();
        for (i, cell) in row.iter().enumerate() {
            if i + 1 == row.len() {
                line.push_str(cell);
            } else {
                let _ = write!(line, "{cell:<w$}  ", w = widths[&i]);
            }
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[test]
    fn directory_lines_lead_with_the_sendable_id() {
        let entity = |id: &str, kind: &str, name: &str, aliases: &[&str], lifecycle: &str| {
            proto::RemoteEntity {
                namespace: "hub".into(),
                entity_id: id.into(),
                kind: kind.into(),
                display_name: name.into(),
                aliases: aliases.iter().map(|a| a.to_string()).collect(),
                description: String::new(),
                lifecycle: lifecycle.into(),
                supported_operations: vec![],
            }
        };
        let req = proto::RemoteDirectoryRequest {
            namespace: "hub".into(),
            ..Default::default()
        };
        let entities = [
            entity(
                "will",
                "human",
                "Will\x1b[2J\u{202E}\u{200B} B.\u{2066}\u{FEFF}",
                &["wi\u{200D}ll"],
                "active",
            ),
            entity("echo", "agent", "Echo", &[], "retired"),
        ];
        assert_eq!(
            format_directory(&req, &entities),
            "id:will@hub  human            Will [2J B.  [will]\n\
             id:echo@hub  agent (retired)  Echo\n"
        );
        assert_eq!(
            format_directory(&req, &[]),
            "No entities are published in hub.\n"
        );
        let alias = proto::RemoteDirectoryRequest {
            alias: "ada".into(),
            ..req.clone()
        };
        assert_eq!(
            format_directory(&alias, &[]),
            "No entity in hub has the alias ada.\n"
        );
        let json = directory_json(&entities[..1]).unwrap();
        let v: serde_json::Value = serde_json::from_str(json.trim()).unwrap();
        assert_eq!(v["id"], "id:will@hub");
        assert_eq!(v["aliases"][0], "will");
        assert_eq!(v["display_name"], "Will\x1b[2J B.");
        assert!(
            Cli::try_parse_from(["bbs", "directory", "hub", "--alias", "a", "--id", "b"]).is_err()
        );
        for bad in ["0", "2001"] {
            assert!(Cli::try_parse_from(["bbs", "directory", "hub", "--limit", bad]).is_err());
        }
    }

    #[test]
    fn read_output_shows_ids_replies_and_group_copies() {
        let at = "2026-11-09T12:00:00.000000Z".to_string();
        let copy = proto::Message {
            id: 7,
            created_at: at.clone(),
            from_kind: proto::Kind::Remote.into(),
            from_name: "id:release@hub".into(),
            to_name: Some("scout".into()),
            body: "ship it".into(),
            original_from: Some("id:ann@hub".into()),
            ..Default::default()
        };
        let notice = proto::Message {
            id: 8,
            original_from: None,
            group_notice: Some(true),
            ..copy.clone()
        };
        let reply = proto::Message {
            id: 9,
            from_kind: proto::Kind::Human.into(),
            from_name: "will".into(),
            original_from: None,
            in_reply_to: Some("3".into()),
            ..copy.clone()
        };
        // What a client that does not know original_from sees: the group.
        let unaware = proto::Message {
            id: 10,
            original_from: None,
            ..copy.clone()
        };
        let text = format_messages(&[copy.clone(), notice, reply, unaware], false).unwrap();
        let headers: Vec<_> = text.lines().filter(|l| l.starts_with('[')).collect();
        let time = display_time(&at);
        assert_eq!(
            headers,
            [
                format!("[{time}] from id:ann@hub via id:release@hub to scout (id 7):"),
                format!("[{time}] from group id:release@hub (notice) to scout (id 8):"),
                format!("[{time}] from will (human) to scout (id 9) (reply to 3):"),
                format!("[{time}] from id:release@hub (remote) to scout (id 10):"),
            ]
        );
        let json = format_messages(&[copy], true).unwrap();
        let v: serde_json::Value = serde_json::from_str(json.trim()).unwrap();
        assert_eq!(v["from"], "id:release@hub");
        assert_eq!(v["original_from"], "id:ann@hub");
        assert_eq!(v["reported"], false);
        assert_eq!(v["notice"], false);
        assert_eq!(v["in_reply_to"], serde_json::Value::Null);
        let reply = Cli::parse_from(["bbs", "reply", "7", "-"]);
        assert!(matches!(
            reply.command,
            Some(Command::Reply { message_id: 7, body: Some(ref b), mailbox: None, .. }) if b == "-"
        ));
        let err = Cli::try_parse_from(["bbs", "reply", "DiCkgwvQ", "hi"]).unwrap_err();
        assert!(err.to_string().contains("(id N)"), "{err}");
    }

    #[test]
    fn update_notice_is_for_humans_only() {
        let wants = |args: &[&str]| wants_update_notice(&Cli::parse_from(args));
        assert!(wants(&["bbs", "agents"]));
        assert!(wants(&["bbs", "group", "register", "g"]));
        assert!(!wants(&["bbs", "--token", "t", "agents"]));
        assert!(!wants(&["bbs", "register", "--name", "a"]));
    }

    #[test]
    fn bare_invocation_defaults_to_connect_and_flags_keep_semantics() {
        let cli = Cli::parse_from(["bbs"]);
        assert!(cli.command.is_none());
        let cli = Cli::parse_from(["bbs", "--as", "ada", "--theme", "mono"]);
        assert!(cli.command.is_none());
        assert_eq!(cli.as_human.as_deref(), Some("ada"));
        assert_eq!(cli.theme.as_deref(), Some("mono"));
        // Explicit subcommands, help and version are unchanged.
        assert!(matches!(
            Cli::parse_from(["bbs", "agents"]).command,
            Some(Command::Agents { .. })
        ));
        let help = Cli::try_parse_from(["bbs", "--help"]).unwrap_err();
        assert_eq!(help.kind(), clap::error::ErrorKind::DisplayHelp);
        let version = Cli::try_parse_from(["bbs", "--version"]).unwrap_err();
        assert_eq!(version.kind(), clap::error::ErrorKind::DisplayVersion);
    }
}
