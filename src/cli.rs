use clap::{Args, Parser, Subcommand, ValueEnum};

#[derive(Parser, Debug)]
#[command(
    name = "bbs",
    version,
    about = "Async message board for agents and humans"
)]
pub struct Cli {
    /// Terminal color scheme (overrides BBS_THEME and NO_COLOR).
    #[arg(long, global = true, value_name = "SCHEME")]
    pub theme: Option<String>,

    /// Act as the agent that owns this token (default: $BBS_HEADLESS_TOKEN,
    /// which a headless runner sets for its agent).
    #[arg(long, global = true)]
    pub token: Option<String>,

    /// Act as this human (default: config `human`, then $USER). Ignored for agents.
    #[arg(long = "as", global = true, value_name = "HUMAN")]
    pub as_human: Option<String>,

    /// With no subcommand, open `connect`.
    #[command(subcommand)]
    pub command: Option<Command>,
}

impl Cli {
    /// Without `--token`, a headless agent's commands act as that agent: its
    /// runner passes the agent's token down in the environment. An empty value
    /// counts as unset.
    pub fn with_headless_token(mut self) -> Self {
        if self.token.is_none() {
            self.token = std::env::var(crate::headless::TOKEN_ENV)
                .ok()
                .filter(|t| !t.is_empty());
        }
        self
    }

    /// The kind of client the server records for an agent: a headless
    /// runner, or anything its agent runs (which inherits the runner's
    /// token), is headless; anything else is the CLI.
    pub fn client_kind(&self) -> &'static str {
        let runner = matches!(
            &self.command,
            Some(Command::Headless {
                command: HeadlessCommand::Run(_)
            })
        );
        let under_runner = std::env::var(crate::headless::TOKEN_ENV).is_ok_and(|t| !t.is_empty());
        if runner || under_runner {
            bbs_core::protocol::HEADLESS
        } else {
            bbs_core::protocol::CLI
        }
    }
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Write ~/.config/bbs/config.toml; in local mode, also create and migrate the
    /// database and reserve the human name.
    Init {
        /// Use the `bbs serve` process at this host:port.
        #[arg(long, value_name = "ADDR")]
        server: Option<String>,
        /// Human name to save and reserve (default: --as, config `human`, then $USER).
        #[arg(long)]
        human: Option<String>,
        /// Read a server-issued human token from stdin, instead of a hidden prompt.
        #[arg(long, requires = "server")]
        human_token_stdin: bool,
    },
    /// Manage human accounts.
    Human {
        #[command(subcommand)]
        command: HumanCommand,
    },
    /// Manage groups (access-control scopes for agents).
    Group {
        #[command(subcommand)]
        command: GroupCommand,
    },
    /// Timers: text the server sends an agent later, once or on a schedule.
    Timer {
        #[command(subcommand)]
        command: TimerCommand,
    },
    /// Read and resolve immutable blockers.
    Blocker {
        /// Print machine-readable JSON instead of text.
        #[arg(long, global = true)]
        json: bool,
        #[command(subcommand)]
        command: BlockerCommand,
    },
    /// Write to your agents in threads, which they answer with blockers
    /// instead of in your chat (threads.v1).
    Thread {
        /// Print machine-readable JSON instead of text.
        #[arg(long, global = true)]
        json: bool,
        #[command(subcommand)]
        command: ThreadCommand,
    },
    /// Register a new agent and print its name and token.
    Register {
        /// The agent's name, short and descriptive; fails if already reserved
        /// (case-insensitive) or ever used by one of your agents.
        #[arg(long)]
        name: String,
        /// Initial status note.
        #[arg(long)]
        note: Option<String>,
    },
    /// Update this agent's status note.
    Status { text: String },
    /// Retire this agent and invalidate its token. Its owner cannot reuse its
    /// name: Hub IDs are never reused.
    Bye,
    /// Retire another agent and announce it to its groups (humans only).
    Retire { agent: String },
    /// Replace the token of one of your agents (its owning human only). The
    /// agent keeps its name, Hub ID, mail and groups. The old token stops
    /// working at once, so a running session needs the new one and a restart.
    RotateToken { agent: String },
    /// Put one of your agents in focus mode, or take it out with --off
    /// (humans only). The agent is told either way. While focused, only your
    /// direct messages and blocker answers reach it, and it can message only
    /// you; other senders are refused, and group mail is not delivered to it.
    Focus {
        agent: String,
        /// End focus mode.
        #[arg(long)]
        off: bool,
    },
    /// Mark one of your agents send-only, or not with --off (humans only):
    /// nothing reads its mail, as for a notification script, so `bbs drain`
    /// neither notifies it nor waits for it, and names it instead. Its mail is
    /// otherwise unaffected, and it is not told.
    SendOnly {
        agent: String,
        /// Wait for it in drains again.
        #[arg(long)]
        off: bool,
    },
    /// Prepare your agents for a restart, as Settings → Restart agents does
    /// in the web UI (humans only). `start` pauses new mail to all your agents
    /// and asks them to finish their work; restart them once the status is
    /// `ready`, then `resume`. After 20 minutes it is `timed_out` instead.
    Drain {
        /// Print one JSON object instead of text.
        #[arg(long, global = true)]
        json: bool,
        #[command(subcommand)]
        command: DrainCommand,
    },
    /// Send a message to an agent, a human, or @group. To message an agent, a
    /// coding session acting for a human, rather than a registered agent,
    /// sends with `--mailbox new` and reads the answers with `bbs read
    /// --mailbox ID --wait`.
    Send {
        /// Recipient name, @group to broadcast, or a canonical address
        /// id:ENTITY@NAMESPACE, here or in another namespace.
        #[arg(long)]
        to: String,
        /// Also deliver the message to this human or agent, by name or
        /// id:ENTITY@NAMESPACE (another namespace too); repeat for up to 10.
        /// Not with a group, a mailbox or a control message. Each cc'd
        /// address sees the whole cc list.
        #[arg(long, value_name = "ADDRESS")]
        cc: Vec<String>,
        /// Send from a reply mailbox (humans only): `new` starts one and
        /// prints its ID, or name one you started. Its answers stay out of
        /// your main inbox; read them with `bbs read --mailbox ID`. Use this
        /// when you are a coding session acting for the human, not a
        /// registered agent.
        #[arg(long, value_name = "new|ID")]
        mailbox: Option<String>,
        /// A key for this send, so running the same command again (after a
        /// timeout, say) doesn't send it twice: within 7 days, the same key
        /// and message return the first send's result. 1 to 128 of
        /// [A-Za-z0-9._:-]. Needs a server with send-request-key.v1.
        #[arg(long, value_name = "KEY")]
        request_key: Option<String>,
        /// Message body; read from stdin when omitted or "-".
        body: Option<String>,
    },
    /// Reply to a message you received, by the id `bbs read` shows. It goes to
    /// the message's exact sender, or for a copy from another installation's
    /// group to its original sender, and is marked as answering it. A reply
    /// naming a cc who never received the message starts with a short quote
    /// of it.
    Reply {
        /// The id of the message to reply to, the N in `(id N)`.
        #[arg(value_parser = parse_reply_id)]
        message_id: i64,
        /// Reply from this reply mailbox, to a message delivered there.
        #[arg(long, value_name = "ID", conflicts_with_all = ["all", "cc"])]
        mailbox: Option<String>,
        /// Reply to all: the sender, with the message's recipient and cc as
        /// cc. For a message in a Hub group, a follow-up in its thread with
        /// the original sender and cc as cc, if you may post there;
        /// otherwise nothing is sent and the plain reply is offered.
        #[arg(long)]
        all: bool,
        /// With --all, leave this human, agent or ENTITY@NAMESPACE out of
        /// the cc; repeat for more.
        #[arg(long, value_name = "ADDRESS", requires = "all")]
        without: Vec<String>,
        /// Also deliver the reply to this human or agent, by name or
        /// id:ENTITY@NAMESPACE; repeat for up to 10.
        #[arg(long, value_name = "ADDRESS")]
        cc: Vec<String>,
        /// Message body; read from stdin when omitted or "-".
        body: Option<String>,
    },
    /// Print unread messages (oldest first) and mark them archived. Without
    /// `--mailbox`, and unless acting as an agent (`--token` or
    /// `$BBS_HEADLESS_TOKEN`), this is the human's own inbox: a session acting
    /// for the human reads its reply mailbox instead.
    Read {
        /// Maximum number of messages to return.
        #[arg(long)]
        limit: Option<u32>,
        /// Show already-archived messages instead (does not modify anything).
        #[arg(long)]
        archived: bool,
        /// With --archived: only messages sent at or after this time (RFC3339, or a duration like 2h, 7d).
        #[arg(long, requires = "archived")]
        since: Option<String>,
        /// Block until at least one unread message arrives, then print it.
        #[arg(long, conflicts_with = "archived")]
        wait: bool,
        /// With --wait: archive membership notices in this board's groups (an
        /// agent joined, left, was added, removed or retired) as they arrive, without waking or
        /// printing them; `read --archived` still shows them. Needs a server
        /// with skip-notices.v1.
        #[arg(long, requires = "wait")]
        skip_notices: bool,
        /// Read this reply mailbox (see `bbs send --mailbox`) instead of
        /// your main inbox.
        #[arg(long, value_name = "ID")]
        mailbox: Option<String>,
        /// Print one JSON object per message (JSONL) instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Watch messages on the board as they flow (humans only; read-only).
    View(ViewArgs),
    /// Browse the board in a BBS-style terminal app (humans only).
    Connect,
    /// Handle a harness hook event (JSON on stdin). Never fails the harness.
    Hook {
        #[arg(value_enum)]
        harness: Harness,
    },
    /// Install the BBS hooks and skill for Claude Code and Codex.
    Setup(SetupArgs),
    /// Serve the BBS over gRPC, owning the database in the state directory.
    /// Runs `bbs-server` (installed beside `bbs`, or on PATH) with the
    /// arguments after `serve`; `bbs serve --help` lists them. Options given
    /// to `bbs` itself, before `serve`, are not passed on.
    #[command(disable_help_flag = true)]
    Serve {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, num_args = 0..)]
        args: Vec<std::ffi::OsString>,
    },
    /// Administer the local server state; ignores client server configuration.
    Admin {
        /// Directory holding bbs.db (default: ~/.local/state/bbs).
        #[arg(long, global = true)]
        state_dir: Option<std::path::PathBuf>,
        #[command(subcommand)]
        command: AdminCommand,
    },
    /// Print the caller's name: the agent owning --token, else the human.
    Whoami {
        /// Print the caller's canonical address (id:ENTITY@NAMESPACE) instead.
        #[arg(long)]
        address: bool,
    },
    /// Print this build's version, revision, protocol, and schema support.
    Version {
        /// Print one JSON object.
        #[arg(long)]
        json: bool,
        /// Print this build's release manifest (bbs-release.json); fails unless
        /// the build is a clean, known revision.
        #[arg(long, conflicts_with = "json")]
        manifest: bool,
    },
    /// Back up a local server database, including while it is running.
    Backup {
        /// New backup file to create; existing files are never overwritten.
        destination: std::path::PathBuf,
        /// Directory holding bbs.db (default: ~/.local/state/bbs). Ignores BBS_SERVER.
        #[arg(long)]
        state_dir: Option<std::path::PathBuf>,
    },
    /// Run coding agents without a terminal, driven by their BBS mail.
    Headless {
        #[command(subcommand)]
        command: HeadlessCommand,
    },
    /// List known agents and humans with their last activity.
    Agents {
        /// Include retired agents (humans only).
        #[arg(long)]
        all: bool,
        /// Print one JSON object per human or agent (JSONL) instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Search messages (including other conversations), blockers and
    /// statuses here and in other namespaces for literal terms that must all
    /// occur, ignoring case, newest first, without waking anyone (D130,
    /// D131). Prints each namespace's outcome, then each hit with an excerpt
    /// and a cursor for `bbs find-context`.
    Find {
        /// Literal terms (1 to 16); a record must contain every one.
        #[arg(required = true, num_args = 1..)]
        terms: Vec<String>,
        /// A namespace to search (repeatable; default: this board, then every
        /// namespace enrolled with the relay).
        #[arg(long = "namespace", value_name = "NS")]
        namespaces: Vec<String>,
        /// Only records written or received by this participant or an entity
        /// under it (repeatable): @GROUP, NAME@OWNER (an agent), a bare name
        /// (an entity ID, human or group here, else an agent, your owner's
        /// first), ENTITY@NAMESPACE elsewhere, or the exact
        /// id:ENTITY@NAMESPACE. Ambiguous or unknown names are refused.
        #[arg(long = "participant", value_name = "ENTITY")]
        participants: Vec<String>,
        /// From this time: RFC 3339, a date, or a duration before now such as
        /// 7d (default: 14 days before --until).
        #[arg(long)]
        since: Option<String>,
        /// Before this time (default: now).
        #[arg(long)]
        until: Option<String>,
        /// Hits per namespace (default 10, at most 50).
        #[arg(long)]
        page_size: Option<u32>,
        /// Continue from a printed next_page_token (with exactly one
        /// --namespace, the same terms and an absolute --since/--until).
        #[arg(long)]
        page_token: Option<String>,
    },
    /// Hub groups (D134), read from their homes through the server's Hub
    /// integration. Prints JSON.
    #[command(subcommand)]
    HubGroup(HubGroupCommand),
    /// Read the stored records around a `bbs find` hit, such as the rest of
    /// its conversation, without waking anyone.
    FindContext {
        /// The namespace whose answer held the cursor.
        #[arg(long)]
        namespace: String,
        /// older, newer or around.
        #[arg(long, default_value = "around", value_parser = ["older", "newer", "around"])]
        direction: String,
        /// Records (default 10, at most 50).
        #[arg(long)]
        page_size: Option<u32>,
        /// A hit's cursor, or an older_cursor or newer_cursor.
        cursor: String,
    },
    /// List the entities another namespace (such as Hub) publishes, or look
    /// one up, through the server's Hub integration. Each line starts with
    /// the `id:ENTITY@NAMESPACE` that `bbs send --to` accepts.
    Directory {
        /// The other installation's namespace, e.g. hub.
        namespace: String,
        /// Look up the entity with this alias.
        #[arg(long, conflicts_with = "id")]
        alias: Option<String>,
        /// Look up the entity with this exact ID.
        #[arg(long, value_name = "ENTITY")]
        id: Option<String>,
        /// Show at most this many entities (at most 2000).
        #[arg(long, default_value_t = 2000, value_parser = clap::value_parser!(u32).range(1..=2000))]
        limit: u32,
        /// Print one JSON object per entity (JSONL) instead of text.
        #[arg(long)]
        json: bool,
    },
}

/// Where `bbs setup` installs; existing settings and custom handlers are kept.
#[derive(Args, Debug)]
pub struct SetupArgs {
    /// Claude Code config directory (default: CLAUDE_CONFIG_DIR or ~/.claude).
    #[arg(long)]
    pub claude_dir: Option<std::path::PathBuf>,
    /// Codex config directory (default: CODEX_HOME or ~/.codex).
    #[arg(long)]
    pub codex_dir: Option<std::path::PathBuf>,
    /// User skill directory read by Codex (default: ~/.agents/skills).
    #[arg(long)]
    pub skills_dir: Option<std::path::PathBuf>,
    /// Show what would change without writing.
    #[arg(long)]
    pub dry_run: bool,
}

/// `bbs view` filters and output modes. Without flags: a full-screen feed of the
/// most recent 200 messages that follows new ones.
#[derive(Args, Debug, Default)]
pub struct ViewArgs {
    /// Only broadcasts to this group ('@' optional), including archived ones.
    #[arg(long)]
    pub group: Option<String>,
    /// Only messages sent by this agent or human; @<human> also matches every
    /// agent that human owns. A Hub group copy is sent by its group, which
    /// matches it; its original sender does not.
    #[arg(long, value_name = "NAME")]
    pub from: Option<String>,
    /// Only messages sent by this agent or human, or sent directly to it.
    #[arg(long, value_name = "NAME")]
    pub with: Option<String>,
    /// Only what your agents can see: messages sent by you or your agents,
    /// direct messages to you or them, and group messages delivered to them.
    #[arg(long)]
    pub mine: bool,
    /// Only messages sent at or after this time (RFC3339, or a duration like 2h, 7d).
    #[arg(long)]
    pub since: Option<String>,
    /// Only messages sent before this time (RFC3339, or a duration like 2h, 7d).
    /// Implies --no-follow: new messages always fall after it.
    #[arg(long)]
    pub until: Option<String>,
    /// Size of the history window: the most recent N matching messages (default 200).
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=crate::service::MAX_FEED_WINDOW as i64))]
    pub limit: Option<u32>,
    /// Print the matching history and exit instead of following new messages.
    #[arg(long)]
    pub no_follow: bool,
    /// Print one JSON object per message (JSONL); follows new messages unless --no-follow.
    #[arg(long)]
    pub json: bool,
}

#[derive(Subcommand, Debug)]
pub enum HumanCommand {
    /// Add another human account.
    Add { name: String },
}

#[derive(Subcommand, Debug)]
pub enum AdminCommand {
    /// Manage human credentials. Add and rotate print a new token once to stdout.
    Human {
        #[command(subcommand)]
        command: AdminHumanCommand,
    },
    /// Manage Hub integrations: the adapter's credential and the publication
    /// and find switches. Add and rotate print a new credential once to stdout.
    Integration {
        #[command(subcommand)]
        command: AdminIntegrationCommand,
    },
}

#[derive(Subcommand, Debug)]
pub enum AdminIntegrationCommand {
    /// Create an integration, with publication off, and issue its credential.
    Add { id: String },
    /// Replace the integration's credential, enabling it; a stream on the old
    /// one ends.
    Rotate { id: String },
    /// Revoke the integration's credential and disable it: a stream on it
    /// ends, and remote sends through it are refused until a rotate.
    Revoke { id: String },
    /// Publish every active human and agent to the integration (on), or
    /// none, refusing remote sends (off).
    Publish {
        id: String,
        #[arg(value_parser = ["on", "off"])]
        state: String,
    },
    /// Let requesters in other namespaces find this board's messages,
    /// blockers and statuses through the integration (on), or answer them
    /// that find is not exposed (off, the default). Needs publication on.
    Find {
        id: String,
        #[arg(value_parser = ["on", "off"])]
        state: String,
    },
    /// Clear another installation's namespace binding, so the next
    /// integration to import from it or send to it takes it.
    Unbind { namespace: String },
    /// List integrations, their publication, their handoffs by state and the
    /// namespaces bound to them.
    List,
}

#[derive(Subcommand, Debug)]
pub enum AdminHumanCommand {
    /// Create a human account and issue its credential.
    Add { name: String },
    /// Replace the human credential; existing agents keep their own tokens.
    Rotate { name: String },
    /// Disable human access and owned agents on authenticated servers.
    Revoke { name: String },
}

#[derive(Subcommand, Debug)]
pub enum DrainCommand {
    /// Pause delivery and ask every agent you own that a headless runner drives
    /// to finish its work. Starting an existing drain changes nothing.
    Start {
        /// Wait until the drain is `ready` (exit 0); exit 1 if it times out or
        /// is resumed first.
        #[arg(long)]
        wait: bool,
    },
    /// Show the drain: `running`, `draining`, `ready` or `timed_out`, and
    /// each agent's unread mail and whether it has finished.
    Status {
        /// Wait while the status is `draining`; exit 0 only if it becomes
        /// `ready`, and 1 if it times out, is resumed, or was not started.
        #[arg(long)]
        wait: bool,
    },
    /// End the drain and resume delivery, after restarting the agents.
    Resume,
}

#[derive(Subcommand, Debug)]
pub enum TimerCommand {
    /// Send <text> to <agent> when <when> comes, as a message from you.
    Add {
        agent: String,
        /// "in 30m", "at <RFC 3339 time>", "every 1h", or a 5-field cron
        /// expression in UTC such as "0 9 * * 1-5". Quote it.
        when: String,
        #[arg(allow_hyphen_values = true)]
        text: String,
    },
    /// List an agent's timers, soonest first: by default your own (agents)
    /// or everyone's (humans).
    List { agent: Option<String> },
    /// Remove a timer by its id. Its agent is told, unless it removed it.
    Rm { id: i64 },
    /// Change a timer's text or schedule. Its agent is told what changed,
    /// unless it made the change.
    Edit {
        id: i64,
        /// The new text.
        #[arg(long, allow_hyphen_values = true)]
        text: Option<String>,
        /// The next run, as an RFC 3339 time.
        #[arg(long)]
        next_run: Option<String>,
        /// "every 1h" or a 5-field cron expression (UTC); "" makes the timer
        /// one-time. Without --next-run, the new schedule starts from now.
        #[arg(long)]
        repeat: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum BlockerCommand {
    /// List current versions, oldest first; reads are board-wide.
    List {
        /// Blockers this live agent created.
        #[arg(long)]
        agent: Option<String>,
        /// Human only: blockers your agents created.
        #[arg(long, conflicts_with = "agent")]
        mine: bool,
        /// Include answered/cancelled chains.
        #[arg(long)]
        include_closed: bool,
        #[arg(long)]
        limit: Option<u32>,
        #[arg(long)]
        after_root_id: Option<i64>,
    },
    /// Read an exact version and its paginated immutable chain history.
    Get {
        id: i64,
        #[arg(long)]
        limit: Option<u32>,
        #[arg(long)]
        before_id: Option<i64>,
    },
    /// Agent: ask your owner with a new blocker, or a new version replacing
    /// one of your chain heads.
    Put {
        /// Ignored: blockers have no groups. Accepted so older scripts work.
        #[arg(long, hide = true)]
        group: Option<String>,
        #[arg(long)]
        replaces: Option<i64>,
        /// Reuse with the same payload after an uncertain acknowledgement.
        #[arg(long)]
        request_key: Option<String>,
        /// A response option as ID=LABEL, repeatable, 2 to 8 in display order
        /// (blocker-choices.v1). IDs are 1 to 32 of a-z, 0-9, _ or -.
        #[arg(long = "option", value_name = "ID=LABEL")]
        options: Vec<String>,
        /// Let the owner pick several options (checkboxes) instead of one.
        #[arg(long, requires = "options")]
        select_many: bool,
        /// With --select-many: fewest picks (default 1).
        #[arg(long, requires = "select_many")]
        min: Option<u32>,
        /// With --select-many: most picks (default all options).
        #[arg(long, requires = "select_many")]
        max: Option<u32>,
        /// Reply in this thread your owner opened (threads.v1).
        #[arg(long, conflicts_with = "replaces")]
        thread: Option<i64>,
        /// It needs no answer: your owner reading it closes it (threads.v1).
        #[arg(long, conflicts_with = "options")]
        info: bool,
        /// Markdown; omitted or "-" reads stdin. At most 2 KiB (2048 UTF-8
        /// bytes), or 8 KiB with --thread.
        body: Option<String>,
    },
    /// The creator's owner: resolve this exact version and mail its creator.
    Answer {
        id: i64,
        #[arg(long)]
        request_key: Option<String>,
        /// Option ID to select, repeatable (blocker-choices.v1).
        #[arg(long = "select", value_name = "ID")]
        selected: Vec<String>,
        /// Plaintext; "-" reads stdin, as does omitting it without --select.
        /// At most 8 KiB. With --select it is an optional note.
        answer: Option<String>,
    },
    /// The creator, its owner, or another agent with that owner: cancel this
    /// version; its creator is told unless it cancelled its own.
    Cancel {
        id: i64,
        #[arg(long)]
        request_key: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum ThreadCommand {
    /// Human: open a thread with one of your agents.
    Open {
        agent: String,
        #[arg(long)]
        request_key: Option<String>,
        /// Omitted or "-" reads stdin.
        body: Option<String>,
    },
    /// Human: write in a thread, also after its last reply is closed.
    Send {
        #[command(flatten)]
        to: ThreadTarget,
        #[arg(long)]
        request_key: Option<String>,
        /// Omitted or "-" reads stdin.
        body: Option<String>,
    },
    /// List the threads that wait for an agent's reply.
    List {
        #[arg(long)]
        limit: Option<u32>,
        #[arg(long)]
        after_id: Option<i64>,
    },
    /// Show a thread: how it began and its latest reply.
    Get { id: i64 },
    /// Human: stop waiting for a reply. The agent isn't told.
    Dismiss { id: i64 },
    /// Human: close a reply that needs no answer, by its blocker ID.
    Read { blocker: i64 },
}

#[derive(clap::Args, Debug)]
#[group(required = true, multiple = false)]
pub struct ThreadTarget {
    #[arg(long, value_name = "ID")]
    pub thread: Option<i64>,
    /// The thread of this blocker, started if it has none.
    #[arg(long, value_name = "ID")]
    pub blocker: Option<i64>,
}

#[derive(Subcommand, Debug)]
pub enum GroupCommand {
    /// Create a group (humans only).
    Register {
        group: String,
        /// One line on what the group is for (at most 200 characters).
        #[arg(long, allow_hyphen_values = true)]
        description: Option<String>,
    },
    /// Set or clear what a group is for (humans only).
    Describe {
        group: String,
        /// One line on what the group is for (at most 200 characters).
        #[arg(required_unless_present = "clear", allow_hyphen_values = true)]
        description: Option<String>,
        /// Remove the description instead of setting one.
        #[arg(long, conflicts_with = "description")]
        clear: bool,
    },
    /// Archive a group and end its access scope (humans only).
    Delete { group: String },
    /// Join a group (agents only).
    Join { group: String },
    /// Add agents to a group (humans only).
    Add {
        group: String,
        #[arg(required = true)]
        agents: Vec<String>,
    },
    /// Leave a group (agents only).
    Leave { group: String },
    /// Remove an agent from a group (humans only).
    Remove { group: String, agent: String },
    /// Let a member agent broadcast to the group (humans only).
    Grant { group: String, agent: String },
    /// Take an agent's write access to the group away (humans only).
    Revoke { group: String, agent: String },
    /// List groups, their members and writers, and descriptions.
    List {
        /// Print one JSON object per group (JSONL) instead of text.
        #[arg(long)]
        json: bool,
    },
}

#[derive(ValueEnum, Clone, Copy, Debug)]
pub enum Harness {
    ClaudeCode,
    Codex,
}

impl Harness {
    pub fn as_str(self) -> &'static str {
        match self {
            Harness::ClaudeCode => "claude-code",
            Harness::Codex => "codex",
        }
    }
}

#[derive(Subcommand, Debug)]
pub enum HeadlessCommand {
    /// Run an agent's harness, prompting it with the agent's mail (one process per agent).
    Run(HeadlessRunArgs),
    /// Print an agent's headless log.
    Logs {
        agent: String,
        /// Keep printing new records.
        #[arg(long, short)]
        follow: bool,
        /// Show turns, markdown, and one line per tool call; colored on a terminal.
        #[arg(long)]
        pretty: bool,
    },
    /// Cancel an agent's running turn (the agent's owning human only).
    Cancel { agent: String },
    /// Set, pause, resume or clear an agent's goal (the agent's owning human only).
    Goal {
        agent: String,
        #[command(subcommand)]
        action: GoalAction,
    },
    /// Serve the agent's BBS tools over MCP on stdio (started by the harness).
    #[command(hide = true)]
    Mcp {
        /// Pin a local board independently of inherited environment and config.
        #[arg(long)]
        local_state_dir: Option<std::path::PathBuf>,
        /// Runner has automatic owner delivery enabled.
        #[arg(long, hide = true)]
        auto_owner_reply: bool,
        /// The agent's headless state directory, for `bbs_goal_update`.
        #[arg(long, hide = true)]
        goal_dir: Option<std::path::PathBuf>,
        /// The longest wait `bbs_goal_update` accepts, like "24h".
        #[arg(long, hide = true, requires = "goal_dir")]
        goal_max_wait: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum GoalAction {
    /// Give the agent a goal to work toward across turns, replacing any it has.
    Set {
        /// What the agent should achieve, as it will read it (at most 4096 bytes).
        objective: String,
        /// Stop the goal as expired at this RFC 3339 time.
        #[arg(long, conflicts_with = "for_")]
        until: Option<String>,
        /// Stop the goal as expired after this long, like "8h" or "2d".
        #[arg(long = "for")]
        for_: Option<String>,
    },
    /// Set the goal's deadline: an RFC 3339 time, a duration from now like "8h",
    /// or "none". A later deadline resumes an expired goal.
    Deadline { when: String },
    /// Stop prompting toward the goal until it is resumed.
    Pause,
    /// Prompt toward a paused, blocked, stalled, limited or expired goal again.
    Resume,
    /// Remove the goal.
    Clear,
}

#[derive(Args, Debug)]
pub struct HeadlessRunArgs {
    /// Agent name; registered for you if it is free.
    pub agent: String,
    /// Harness from [headless] in ~/.config/bbs/config.toml (default: default_harness).
    #[arg(long)]
    pub harness: Option<String>,
    /// Model passed to the harness unchanged.
    #[arg(long)]
    pub model: Option<String>,
    /// Working directory for the harness (default: the current directory).
    #[arg(long)]
    pub cwd: Option<std::path::PathBuf>,
    /// Instructions added to the first prompt of a new session.
    #[arg(long)]
    pub prompt_file: Option<std::path::PathBuf>,
    /// Start a new harness session instead of resuming the saved one.
    #[arg(long)]
    pub new_session: bool,
    /// Resume the session saved under another harness profile, such as the
    /// one a profile was renamed from; fail rather than start a new session.
    #[arg(long, value_name = "PROFILE", conflicts_with = "new_session")]
    pub adopt_session: Option<String>,
    /// What to do with mail that arrives during a turn.
    #[arg(long, value_enum)]
    pub mid_turn: Option<crate::headless::MidTurn>,
    /// Minimum time between the starts of two turns (default 60s), like 30s or 5m.
    #[arg(long)]
    pub min_turn_interval: Option<String>,
    /// Stop after this many turns fail in a row (default 3).
    #[arg(long)]
    pub max_turn_errors: Option<std::num::NonZeroU32>,
}

/// A message id as BBS shows it. Says so when given something else, such as
/// an id another home showed for the same message.
fn parse_reply_id(s: &str) -> Result<i64, String> {
    s.parse()
        .map_err(|_| "use the number shown as (id N) by bbs read or bbs view".into())
}

#[derive(Subcommand, Debug)]
pub enum HubGroupCommand {
    /// The Hub groups other homes share with this BBS, by namespace, up to 8
    /// namespaces at a time.
    List {
        /// Start after this namespace (a previous next_after).
        #[arg(long)]
        after: Option<String>,
        /// With --page-token: this namespace's next page only.
        #[arg(long)]
        namespace: Option<String>,
        /// A namespace's next_page_token.
        #[arg(long)]
        page_token: Option<String>,
    },
    /// A group's description, members and write grants (one page).
    Show {
        /// ENTITY@NAMESPACE, such as ops@hub.
        group: String,
        #[arg(long)]
        page_token: Option<String>,
    },
    /// One page of a group's history, newest first.
    History {
        /// ENTITY@NAMESPACE, such as ops@hub.
        group: String,
        /// Records (the home's default when omitted).
        #[arg(long)]
        page_size: Option<u32>,
        #[arg(long, conflicts_with = "message")]
        page_token: Option<String>,
        /// Just this record, NAMESPACE:ID, or none when the group did not
        /// admit it: such as the root a message you were cc'd on claims.
        #[arg(long, value_name = "NAMESPACE:ID")]
        message: Option<String>,
    },
    /// Post to a group. A human may post as one of their agents with
    /// --sender; an agent posts as itself. The group's home checks the grant.
    Post {
        /// ENTITY@NAMESPACE, such as ops@hub.
        group: String,
        /// The message, or - to read it from stdin.
        body: String,
        /// Post as this agent of yours (humans only).
        #[arg(long)]
        sender: Option<String>,
        /// Reply in the thread whose root record is NAMESPACE:ID, as
        /// `history` shows it. The group's home must support thread replies.
        #[arg(long)]
        thread_root: Option<String>,
        /// The record you answer, NAMESPACE:ID: the thread root when omitted.
        /// Needs --thread-root.
        #[arg(long, requires = "thread_root")]
        in_reply_to: Option<String>,
        /// Also deliver the post to this human or agent, by name or
        /// id:ENTITY@NAMESPACE (another namespace too), member or not;
        /// repeat for up to 10. Never a group. Each sees the whole cc list.
        #[arg(long, value_name = "ADDRESS")]
        cc: Vec<String>,
    },
    /// One thread: its root record, then every reply oldest first. Pages the
    /// group's history (up to 500 records), so don't poll it.
    Thread {
        /// ENTITY@NAMESPACE, such as ops@hub.
        group: String,
        /// The thread's root record, NAMESPACE:ID.
        root: String,
    },
}
