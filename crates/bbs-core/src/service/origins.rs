//! Where callers call from (origins.v1), shown only to the human they are or
//! belong to.

use anyhow::{Result, bail};
use rusqlite::Connection;

use super::{Caller, proto_kind, with_ctx};
use crate::db;
use crate::proto;

pub(super) fn set(m: &mut proto::Message, origin: Option<db::Origin>) {
    if let Some(origin) = origin {
        m.origin_address = Some(origin.address);
        m.origin_device = origin.device;
    }
}

/// Where the caller and their live agents have called from, last seen first.
pub fn list_origins(
    conn: &mut Connection,
    caller: &Caller,
    req: proto::ListOriginsRequest,
) -> Result<proto::ListOriginsResponse> {
    with_ctx(conn, caller, |ctx| {
        let me = ctx.human()?;
        let agent = (req.agent_id != 0).then_some(req.agent_id);
        if let Some(agent) = agent
            && db::agent_owner_id(ctx.conn, agent)? != Some(me.id)
        {
            bail!("origins are shown only for your own agents");
        }
        let origins = db::seen_origins(ctx.conn, me.id, agent)?
            .into_iter()
            .map(|s| proto::SeenOrigin {
                kind: proto_kind(s.kind).into(),
                name: s.name,
                address: s.origin.address,
                device: s.origin.device,
                first_seen: s.first_seen,
                last_seen: s.last_seen,
            })
            .collect();
        Ok(proto::ListOriginsResponse { origins })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service;

    fn from(caller: &Caller, address: &str, device: Option<&str>) -> Caller {
        Caller {
            origin: Some(db::Origin {
                address: address.into(),
                device: device.map(Into::into),
            }),
            ..caller.clone()
        }
    }

    fn human(conn: &mut Connection, name: &str) -> Caller {
        let caller = Caller {
            human: Some(name.into()),
            ..Default::default()
        };
        service::ensure_human(conn, proto::EnsureHumanRequest { name: name.into() }).unwrap();
        caller
    }

    fn send(conn: &mut Connection, from: &Caller, to: &str) {
        service::send(
            conn,
            from,
            proto::SendRequest {
                to: to.into(),
                body: "hi".into(),
                ..Default::default()
            },
        )
        .unwrap();
    }

    fn seen(conn: &mut Connection, who: &Caller) -> Vec<(String, String, Option<String>)> {
        list_origins(conn, who, Default::default())
            .unwrap()
            .origins
            .into_iter()
            .map(|o| (o.name, o.address, o.device))
            .collect()
    }

    fn feed(conn: &mut Connection, who: &Caller) -> Vec<(String, Option<String>, Option<String>)> {
        service::feed(
            conn,
            who,
            proto::FeedRequest {
                backlog: 10,
                ..Default::default()
            },
        )
        .unwrap()
        .messages
        .into_iter()
        .map(|m| (m.from_name, m.origin_address, m.origin_device))
        .collect()
    }

    #[test]
    fn origins_are_kept_for_reads_and_messages_and_shown_to_the_owner_only() {
        let mut conn = Connection::open_in_memory().unwrap();
        db::migrate(&mut conn).unwrap();
        let will = human(&mut conn, "Will");
        let ada = human(&mut conn, "Ada");
        let token = service::register(
            &mut conn,
            &will,
            proto::RegisterRequest {
                name: Some("Mateo".into()),
                ..Default::default()
            },
        )
        .unwrap()
        .token;
        let mateo = Caller {
            token: Some(token),
            ..Default::default()
        };

        // A call that only reads leaves its origin too.
        let laptop = from(&mateo, "100.64.0.9", Some("obsidian"));
        service::whoami(&mut conn, &laptop).unwrap();
        let laptop_row = (
            "Mateo".to_string(),
            "100.64.0.9".to_string(),
            Some("obsidian".to_string()),
        );
        assert_eq!(seen(&mut conn, &will), [laptop_row]);

        send(&mut conn, &laptop, "Will");
        send(&mut conn, &mateo, "Will");
        send(&mut conn, &from(&mateo, "10.0.0.1", None), "Ada");
        // Nothing sent before is relabelled, and no origin is no origin.
        let some = |s: &str| Some(s.to_string());
        assert_eq!(
            feed(&mut conn, &will),
            [
                ("Mateo".into(), some("100.64.0.9"), some("obsidian")),
                ("Mateo".into(), None, None),
                ("Mateo".into(), some("10.0.0.1"), None),
            ]
        );
        assert!(
            feed(&mut conn, &ada)
                .iter()
                .all(|(_, address, device)| address.is_none() && device.is_none())
        );
        assert_eq!(seen(&mut conn, &ada), []);
        assert_eq!(seen(&mut conn, &will).len(), 2);

        // The human's own calls show to them alone, and agents see none.
        whoami_from(&mut conn, &ada, "100.64.0.5");
        assert_eq!(seen(&mut conn, &ada).len(), 1);
        assert_eq!(seen(&mut conn, &will).len(), 2);
        assert!(list_origins(&mut conn, &mateo, Default::default()).is_err());
        let id = service::whoami(&mut conn, &mateo).unwrap().id;
        let one = |agent_id| proto::ListOriginsRequest { agent_id };
        assert_eq!(
            list_origins(&mut conn, &will, one(id))
                .unwrap()
                .origins
                .len(),
            2
        );
        assert!(list_origins(&mut conn, &ada, one(id)).is_err());
    }

    fn whoami_from(conn: &mut Connection, who: &Caller, address: &str) {
        service::whoami(conn, &from(who, address, None)).unwrap();
    }
}
