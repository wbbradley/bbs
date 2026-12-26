//! `bbs-server`: what `bbs serve` runs.

use std::fs::OpenOptions;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Mutex;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

use bbs_core::{protocol, release, service};
use bbs_server::{hub_migration, serve};

/// Serve the BBS over gRPC, owning the database in the state directory.
#[derive(Parser)]
#[command(name = "bbs-server", version, args_conflicts_with_subcommands = true)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    #[command(flatten)]
    serve: Serve,
}

#[derive(Subcommand)]
enum Command {
    /// Print this build's version, revision and protocol.
    Version {
        #[arg(long)]
        json: bool,
        /// Print the `bbs-release.json` a published release attaches.
        #[arg(long, conflicts_with = "json")]
        manifest: bool,
    },
    /// Operator only: move a stopped server's schema-26 database to the Hub
    /// model (schema 27), which this binary needs to start; its first open
    /// then applies the later migrations. Stop the server and back up the
    /// database first; it refuses while any other connection uses the
    /// database.
    MigrateHubModel {
        /// The database to migrate (normally STATE_DIR/bbs.db).
        #[arg(long, value_name = "PATH")]
        db: PathBuf,
        /// The installation's Hub namespace: 1-63 characters, [a-z][a-z0-9-]*.
        #[arg(long)]
        namespace: String,
        /// A backup of this database at schema 26, such as `bbs backup`
        /// writes, taken with the server stopped: its messages, deliveries,
        /// blocker events and activity must match the database's. Required
        /// unless --dry-run.
        #[arg(long, value_name = "PATH")]
        backup_taken: Option<PathBuf>,
        /// Only report the entity-ID mapping and blocking issues; write
        /// nothing. Meant for a backup copy: it opens --db read-only, which
        /// can fail on a live WAL database without write access to its -shm
        /// file.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(clap::Args)]
struct Serve {
    /// Address to listen on.
    #[arg(long, default_value = "127.0.0.1:7777")]
    listen: std::net::SocketAddr,
    /// Also serve the web UI for humans on this address (for example
    /// 127.0.0.1:7778). Humans sign in with their name and human token.
    #[arg(long, value_name = "ADDR")]
    web: Option<std::net::SocketAddr>,
    /// The web UI's origin as browsers reach it, such as
    /// https://bbs.example.com behind a TLS proxy. Required when --web is
    /// not a loopback address. An https origin marks the session cookie
    /// Secure; an http one serves sign-in and sessions in plain text.
    #[arg(long, value_name = "URL", requires = "web")]
    web_origin: Option<String>,
    /// Also serve Hub's integration stream for an adapter on this address
    /// (for example 127.0.0.1:7779). It authenticates with an integration
    /// credential from `bbs admin integration add`. Off when not given.
    #[arg(long, value_name = "ADDR")]
    integration_listen: Option<std::net::SocketAddr>,
    /// Behind a proxy that sets X-Forwarded-For, take the browser's address
    /// from it. Only when nothing but that proxy can reach --web.
    #[arg(long, requires = "web")]
    web_forwarded_for: bool,
    /// Also serve on this address for a proxy that opens each connection with
    /// a PROXY protocol v2 header, which names the caller's address. Only
    /// that proxy may be able to reach it.
    #[arg(long, value_name = "ADDR")]
    proxy_listen: Option<std::net::SocketAddr>,
    /// Record callers' Tailscale device names, asking the tailscaled
    /// listening on this socket.
    #[arg(long, value_name = "PATH")]
    tailscale_socket: Option<PathBuf>,
    /// Directory holding bbs.db (default: ~/.local/state/bbs).
    #[arg(long)]
    state_dir: Option<PathBuf>,
    /// The installation's Hub namespace, [a-z][a-z0-9-]*: a new database is
    /// created in it (default: bbs), and an existing one must match it.
    #[arg(long)]
    namespace: Option<String>,
    /// Require authenticated human accounts and strong, owned agent credentials.
    #[arg(long)]
    require_human_token: bool,
    /// Reject application calls from older clients (SemVer; protocol checks always apply).
    #[arg(long)]
    minimum_client_version: Option<semver::Version>,
    /// Advertise an available client release without requiring it (SemVer;
    /// default: this server's own release, unless the minimum is above it).
    #[arg(long)]
    recommended_client_version: Option<semver::Version>,
    /// The most timers one agent may have.
    #[arg(long, default_value_t = 20)]
    max_timers_per_agent: u32,
    /// The shortest time a recurring timer may wait between runs.
    #[arg(long, default_value = "5m", value_parser = humantime::parse_duration)]
    min_timer_interval: std::time::Duration,
}

fn home_dir() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("$HOME is not set")
}

/// Log to ~/bbs.log, or to stderr when `BBS_LOG_STDERR=1` (containers), as
/// `bbs` does. Logging is best-effort: failure to open the file never stops
/// the server.
fn init_logging() {
    let filter = EnvFilter::try_from_env("BBS_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    let fmt = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_env_filter(filter);
    if std::env::var_os("BBS_LOG_STDERR").is_some_and(|v| v == "1") {
        fmt.with_writer(std::io::stderr).init();
        return;
    }
    let Ok(home) = home_dir() else { return };
    let Ok(file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(home.join("bbs.log"))
    else {
        return;
    };
    fmt.with_writer(Mutex::new(file)).init();
}

async fn run(args: Serve) -> Result<()> {
    let dir = match args.state_dir {
        Some(dir) => dir,
        None => home_dir()?.join(".local/state/bbs"),
    };
    serve::run(
        args.listen,
        args.web.map(|addr| serve::Web {
            addr,
            origin: args.web_origin,
            forwarded: args.web_forwarded_for,
        }),
        args.integration_listen,
        serve::Proxy {
            listen: args.proxy_listen,
            tailscaled: args.tailscale_socket,
        },
        &dir,
        args.namespace.as_deref(),
        args.require_human_token,
        protocol::Policy::new(
            args.minimum_client_version.clone(),
            recommended(
                args.recommended_client_version,
                args.minimum_client_version.as_ref(),
            ),
        )?,
        service::TimerLimits {
            max_per_agent: args.max_timers_per_agent,
            min_interval: args.min_timer_interval,
        },
    )
    .await
}

/// The client release to advertise: the one asked for, else this server's own,
/// so each deploy recommends its release without a flag to keep current.
fn recommended(
    asked: Option<semver::Version>,
    minimum: Option<&semver::Version>,
) -> Option<semver::Version> {
    asked.or_else(|| {
        let own = semver::Version::parse(release::VERSION).ok()?;
        match minimum {
            Some(minimum) if own.cmp_precedence(minimum).is_lt() => None,
            _ => Some(own),
        }
    })
}

#[tokio::main]
async fn main() -> ExitCode {
    release::init(bbs_core::identity!());
    let cli = Cli::parse();
    let result = match cli.command {
        Some(Command::Version { json, manifest }) => release::print(json, manifest),
        Some(Command::MigrateHubModel {
            db,
            namespace,
            backup_taken,
            dry_run,
        }) => hub_migration::run(&db, &namespace, backup_taken.as_deref(), dry_run)
            .map(|report| print!("{report}")),
        None => {
            init_logging();
            run(cli.serve).await
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!("{err:#}");
            eprintln!("bbs-server: {err:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recommends_its_own_release_by_default() {
        let v = |s: &str| semver::Version::parse(s).unwrap();
        let own = v(release::VERSION);
        assert_eq!(recommended(None, None), Some(own.clone()));
        assert_eq!(recommended(None, Some(&own)), Some(own.clone()));
        assert_eq!(recommended(Some(v("0.1.0")), None), Some(v("0.1.0")));
        let above = semver::Version::new(own.major, own.minor + 1, 0);
        assert_eq!(recommended(None, Some(&above)), None);
    }
}
