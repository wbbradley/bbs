//! Client notices (client-notices.v1): a human whose agents run a client
//! older than the server's recommended MAJOR.MINOR gets one direct message
//! naming them, by host, once per recommended MAJOR.MINOR. Agents behind only
//! by a patch release, and agents with no recorded or unparseable client
//! version, are not counted.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use chrono::{DateTime, Utc};
use rusqlite::{Connection, TransactionBehavior, params};
use semver::Version;

use super::{Caller, fmt_time, with_ctx};
use crate::{db, proto};

/// Read, or set, whether the calling human gets client notices.
pub fn client_notices(
    conn: &mut Connection,
    caller: &Caller,
    req: proto::ClientNoticesRequest,
) -> Result<proto::ClientNoticesResponse> {
    with_ctx(conn, caller, |ctx| {
        let me = ctx.human()?;
        if let Some(enabled) = req.enabled {
            ctx.conn.execute(
                "UPDATE humans SET client_notices = ?2 WHERE id = ?1",
                params![me.id, enabled],
            )?;
        }
        let enabled = ctx.conn.query_row(
            "SELECT client_notices FROM humans WHERE id = ?1",
            [me.id],
            |r| r.get(0),
        )?;
        Ok(proto::ClientNoticesResponse { enabled })
    })
}

/// One human's agents behind, by hostname: how many, and their client versions.
type Hosts = BTreeMap<String, (usize, BTreeSet<Version>)>;

/// MAJOR.MINOR, the part of a version a notice is about.
fn minor(v: &Version) -> (u64, u64) {
    (v.major, v.minor)
}

fn parse_minor(s: &str) -> Option<(u64, u64)> {
    let (major, minor) = s.split_once('.')?;
    Some((major.parse().ok()?, minor.parse().ok()?))
}

/// Send each human who has notices on, has not yet been told about
/// `recommended`'s MAJOR.MINOR (or a newer one), and has live agents on an
/// older MAJOR.MINOR one message listing them, and record that MAJOR.MINOR.
/// A human with no such agents is neither messaged nor marked. Returns how
/// many humans were messaged.
pub fn notify_behind_clients(
    conn: &mut Connection,
    recommended: &Version,
    now: DateTime<Utc>,
) -> Result<usize> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let now = fmt_time(now);
    let target = minor(recommended);
    let current = format!("{}.{}", target.0, target.1);
    let mut behind: BTreeMap<(i64, String), Hosts> = BTreeMap::new();
    {
        let mut rows = tx.prepare(
            "SELECT h.id, h.name, h.client_noticed, a.hostname, a.client_version
             FROM humans h
             JOIN agent_owners o ON o.human_id = h.id
             JOIN agents a ON a.id = o.agent_id
             WHERE h.client_notices = 1 AND a.retired_at IS NULL
               AND a.client_version IS NOT NULL
               AND h.client_noticed IS NOT ?1",
        )?;
        let rows = rows.query_map([&current], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?;
        for row in rows {
            let (id, name, noticed, host, version) = row?;
            if noticed
                .as_deref()
                .and_then(parse_minor)
                .is_some_and(|n| n >= target)
            {
                continue;
            }
            let Ok(version) = Version::parse(&version) else {
                continue;
            };
            if minor(&version) >= target {
                continue;
            }
            let (count, versions) = behind
                .entry((id, name))
                .or_default()
                .entry(host)
                .or_default();
            *count += 1;
            versions.insert(version);
        }
    }
    let sent = behind.len();
    for ((id, name), hosts) in behind {
        let body = notice(recommended, hosts);
        let me = db::Principal {
            kind: db::Kind::Human,
            id,
            name,
        };
        db::insert_message(&tx, &me, db::To::Direct(db::Kind::Human, id), &body, &now)?;
        tx.execute(
            "UPDATE humans SET client_noticed = ?2 WHERE id = ?1",
            params![id, current],
        )?;
        tracing::info!(human = me.name, recommended = %recommended, "sent client notice");
    }
    tx.commit()?;
    Ok(sent)
}

/// The message: hosts with the most behind agents first.
fn notice(recommended: &Version, hosts: BTreeMap<String, (usize, BTreeSet<Version>)>) -> String {
    let mut hosts: Vec<_> = hosts.into_iter().collect();
    hosts.sort_by(|a, b| b.1.0.cmp(&a.1.0).then_with(|| a.0.cmp(&b.0)));
    let hosts: Vec<String> = hosts
        .into_iter()
        .map(|(host, (count, versions))| {
            let versions: Vec<String> = versions.iter().map(ToString::to_string).collect();
            let agents = if count == 1 { "agent" } else { "agents" };
            let host = if host.is_empty() {
                "unknown host"
            } else {
                &host
            };
            format!("{host} ({count} {agents}, {})", versions.join(", "))
        })
        .collect();
    format!(
        "[bbs server] bbs {recommended} is recommended. Your agents last seen on older clients: {}. On each machine: cargo install --locked bbs-cli --version '~{recommended}' && bbs setup, then restart headless runners. Turn these notices off in Settings.",
        hosts.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service;

    struct Board {
        conn: Connection,
    }

    fn human(name: &str) -> Caller {
        Caller {
            human: Some(name.into()),
            ..Default::default()
        }
    }

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    impl Board {
        fn new(humans: &[&str]) -> Self {
            let mut conn = Connection::open_in_memory().unwrap();
            db::migrate(&mut conn).unwrap();
            for name in humans {
                service::ensure_human(
                    &mut conn,
                    proto::EnsureHumanRequest {
                        name: (*name).into(),
                    },
                )
                .unwrap();
            }
            Self { conn }
        }

        /// Register `name` for `owner` on `host`; a `version` is the client
        /// it then calls with.
        fn agent(&mut self, owner: &str, name: &str, host: &str, version: Option<&str>) -> Caller {
            let token = service::register(
                &mut self.conn,
                &human(owner),
                proto::RegisterRequest {
                    name: Some(name.into()),
                    hostname: host.into(),
                    ..Default::default()
                },
            )
            .unwrap()
            .token;
            let agent = Caller {
                token: Some(token),
                client_kind: version.map(|_| crate::protocol::HEADLESS.to_string()),
                client_version: version.map(str::to_string),
                ..Default::default()
            };
            service::whoami(&mut self.conn, &agent).unwrap();
            agent
        }

        fn notify(&mut self, recommended: &str) -> usize {
            notify_behind_clients(&mut self.conn, &v(recommended), Utc::now()).unwrap()
        }

        /// The unread direct messages `name` has, by body.
        fn mail(&mut self, name: &str) -> Vec<String> {
            service::read(&mut self.conn, &human(name), proto::ReadRequest::default())
                .unwrap()
                .messages
                .into_iter()
                .map(|m| m.body)
                .collect()
        }
    }

    #[test]
    fn one_message_per_human_lists_behind_agents_by_host() {
        let mut b = Board::new(&["chad", "ada"]);
        for i in 0..3 {
            b.agent("chad", &format!("w{i}"), "WORKHORSE1", Some("0.48.0"));
        }
        b.agent("chad", "m0", "mini.local", Some("0.48.0"));
        b.agent("chad", "m1", "mini.local", Some("0.47.2"));
        b.agent("chad", "solo", "agents-01", Some("0.48.0"));
        b.agent("chad", "current", "agents-01", Some("0.55.0"));
        b.agent("chad", "unknown", "agents-01", None);
        let gone = b.agent("chad", "gone", "agents-01", Some("0.40.0"));
        service::bye(&mut b.conn, &gone).unwrap();
        b.agent("ada", "fresh", "ada-laptop", Some("0.55.1"));
        assert_eq!(b.notify("0.55.0"), 1);
        assert_eq!(
            b.mail("chad"),
            [
                "[bbs server] bbs 0.55.0 is recommended. Your agents last seen on older clients: WORKHORSE1 (3 agents, 0.48.0), mini.local (2 agents, 0.47.2, 0.48.0), agents-01 (1 agent, 0.48.0). On each machine: cargo install --locked bbs-cli --version '~0.55.0' && bbs setup, then restart headless runners. Turn these notices off in Settings."
            ]
        );
        // (e) A human with no agents behind gets nothing.
        assert!(b.mail("ada").is_empty());
    }

    #[test]
    fn once_per_minor_and_again_for_a_new_minor() {
        let mut b = Board::new(&["chad"]);
        b.agent("chad", "w", "host", Some("0.48.0"));
        assert_eq!(b.notify("0.55.0"), 1);
        assert_eq!(b.notify("0.55.0"), 0);
        assert_eq!(b.notify("0.55.3"), 0);
        // Nor for an older minor after a newer one.
        assert_eq!(b.notify("0.54.0"), 0);
        b.mail("chad");
        assert_eq!(b.notify("0.56.0"), 1);
        assert_eq!(b.mail("chad").len(), 1);
        assert_eq!(b.notify("1.0.0"), 1);
    }

    #[test]
    fn patch_lag_alone_sends_nothing() {
        let mut b = Board::new(&["chad"]);
        b.agent("chad", "w", "host", Some("0.55.0"));
        assert_eq!(b.notify("0.55.4"), 0);
        assert!(b.mail("chad").is_empty());
    }

    #[test]
    fn opted_out_humans_get_nothing() {
        let mut b = Board::new(&["chad"]);
        b.agent("chad", "w", "host", Some("0.48.0"));
        let set = |b: &mut Board, enabled| {
            client_notices(
                &mut b.conn,
                &human("chad"),
                proto::ClientNoticesRequest { enabled },
            )
            .unwrap()
            .enabled
        };
        assert!(set(&mut b, None));
        assert!(!set(&mut b, Some(false)));
        assert!(!set(&mut b, None));
        assert_eq!(b.notify("0.55.0"), 0);
        assert!(b.mail("chad").is_empty());
        // Turning them back on is not taken as having been told.
        assert!(set(&mut b, Some(true)));
        assert_eq!(b.notify("0.55.0"), 1);
    }

    #[test]
    fn a_human_is_not_marked_until_an_agent_falls_behind() {
        let mut b = Board::new(&["chad"]);
        let agent = b.agent("chad", "w", "host", Some("0.55.0"));
        assert_eq!(b.notify("0.55.0"), 0);
        let old = Caller {
            client_version: Some("0.48.0".into()),
            ..agent
        };
        service::whoami(&mut b.conn, &old).unwrap();
        assert_eq!(b.notify("0.55.0"), 1);
    }

    #[test]
    fn agents_cannot_read_or_set_it() {
        let mut b = Board::new(&["chad"]);
        let agent = b.agent("chad", "w", "host", None);
        assert!(client_notices(&mut b.conn, &agent, Default::default()).is_err());
    }
}
