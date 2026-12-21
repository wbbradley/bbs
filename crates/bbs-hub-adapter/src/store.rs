//! The adapter's own SQLite store, separate from BBS's database: this
//! installation's identity, trust (namespace bindings, verified credentials
//! and revocations), the last accepted publication catalog, the relay
//! session, and both directions' handoffs with their exact bytes.
//!
//! Handoffs follow D072: work is claimed (`pending -> attempted`, committed)
//! before it is queued for a stream, becomes `sent` when the transport takes
//! its frame, and `received`/`rejected` on an informative result. A claim
//! still queued when its stream closes provably never left and returns to
//! `pending`; everything else attempted becomes `unknown` at the next start.
//! Settled rows never change (triggers). An outbound handoff never returns
//! to pending once sent; an import sent or unknown is offered to BBS again
//! when BBS reconnects, which BBS answers as already known if it has it.
//! Sent work with no result by its deadline becomes `unknown`, as does a
//! re-offered import still pending then: it may have reached BBS already,
//! so it is never rejected as expired.
//!
//! Retention: settled rows (received, rejected, unknown) are deleted a fixed
//! time after they settle ([`Store::purge_settled`]); BBS keeps the messages
//! themselves. Results owed to BBS are kept until a transport takes them,
//! then for a short while to be sent again on a new stream.

use std::collections::HashSet;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use bbs_core::hub_proto::msgproto_v1 as mp;
use prost::Message as _;
use rusqlite::{Connection, OpenFlags, OptionalExtension as _, params};

use crate::files;

/// The outbound table, created as `{table}`: one row per message and
/// destination namespace (D138), each keeping the addresses its result
/// refused, as an encoded `TransferResult` carrying only that list.
const OUTBOUND_TABLE: &str = r#"
CREATE TABLE {table} (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    bbs_handoff_id TEXT NOT NULL UNIQUE,
    handoff_id TEXT NOT NULL UNIQUE,
    origin_namespace TEXT NOT NULL,
    origin_message_id TEXT NOT NULL,
    recipient_namespace TEXT NOT NULL,
    destination TEXT NOT NULL,
    message BLOB NOT NULL,
    expires_at INTEGER NOT NULL,
    envelope BLOB,
    state TEXT NOT NULL CHECK (state IN
        ('pending', 'attempted', 'sent', 'received', 'rejected', 'unknown')),
    connection_id TEXT,
    reason TEXT,
    detail TEXT,
    refused BLOB,
    created_at INTEGER NOT NULL,
    attempted_at INTEGER,
    updated_at INTEGER NOT NULL,
    UNIQUE (origin_namespace, origin_message_id, destination)
);
"#;

/// The outbound table's indexes and trigger.
const OUTBOUND_INDEXES: &str = r#"
CREATE INDEX outbound_pending ON outbound (expires_at, id) WHERE state = 'pending';
CREATE INDEX outbound_attempted ON outbound (id) WHERE state = 'attempted';
CREATE INDEX outbound_sent ON outbound (expires_at) WHERE state = 'sent';
CREATE INDEX outbound_settled ON outbound (updated_at)
    WHERE state IN ('received', 'rejected', 'unknown');
CREATE TRIGGER outbound_settled BEFORE UPDATE OF state ON outbound
WHEN OLD.state IN ('received', 'rejected')
    OR (OLD.state IN ('sent', 'unknown') AND NEW.state IN ('pending', 'attempted'))
BEGIN SELECT RAISE(ABORT, 'a handoff never returns to pending once sent, nor changes once settled'); END;
"#;

/// Schema 3 to 4 (D138): outbound rows keyed by destination as well, each
/// with its refused addresses; refused addresses on results for BBS and on
/// imports, and each import's destination. Existing outbound rows are for
/// their recipient's namespace.
const MIGRATE_3: &str = r#"
INSERT INTO outbound_v4 (id, bbs_handoff_id, handoff_id, origin_namespace, origin_message_id,
    recipient_namespace, destination, message, expires_at, envelope, state, connection_id,
    reason, detail, created_at, attempted_at, updated_at)
SELECT id, bbs_handoff_id, handoff_id, origin_namespace, origin_message_id,
    recipient_namespace, recipient_namespace, message, expires_at, envelope, state,
    connection_id, reason, detail, created_at, attempted_at, updated_at
FROM outbound;
DROP TABLE outbound;
ALTER TABLE outbound_v4 RENAME TO outbound;
ALTER TABLE reports ADD COLUMN refused BLOB;
ALTER TABLE inbound ADD COLUMN destination TEXT NOT NULL DEFAULT '';
ALTER TABLE inbound ADD COLUMN refused BLOB;
"#;

const SCHEMA: &str = r#"
CREATE TABLE identity (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    namespace TEXT NOT NULL,
    installation_id TEXT NOT NULL,
    public_key BLOB NOT NULL,
    credential BLOB NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE TABLE bindings (
    namespace TEXT PRIMARY KEY,
    authority_key BLOB NOT NULL,
    revision INTEGER NOT NULL,
    disabled INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE TABLE revocations (
    namespace TEXT NOT NULL,
    public_key BLOB NOT NULL,
    record BLOB NOT NULL,
    learned_at INTEGER NOT NULL,
    PRIMARY KEY (namespace, public_key)
);
CREATE TABLE catalog (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    revision INTEGER NOT NULL,
    entities INTEGER NOT NULL,
    snapshot BLOB NOT NULL,
    received_at INTEGER NOT NULL
);
CREATE TABLE relay_session (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    connection_id TEXT NOT NULL,
    relay_installation TEXT NOT NULL,
    connected_at INTEGER NOT NULL,
    ready_at INTEGER,
    ended_at INTEGER
);
-- Results for BBS's handoffs: owed until a transport takes one (taken_at),
-- then kept a while to send again on a new stream. AUTOINCREMENT: a
-- stream's reporting cursor only moves forward, so IDs are never reused.
CREATE TABLE reports (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    bbs_handoff_id TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('received', 'rejected')),
    reason TEXT NOT NULL,
    detail TEXT NOT NULL,
    expires_at INTEGER,
    created_at INTEGER NOT NULL,
    taken_at INTEGER,
    refused BLOB
);
CREATE TABLE inbound (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    handoff_id TEXT NOT NULL UNIQUE,
    relay_handoff_id TEXT NOT NULL,
    relay_connection TEXT NOT NULL,
    origin_namespace TEXT NOT NULL,
    origin_message_id TEXT NOT NULL,
    message BLOB NOT NULL,
    envelope BLOB NOT NULL,
    expires_at INTEGER NOT NULL,
    state TEXT NOT NULL CHECK (state IN
        ('pending', 'attempted', 'sent', 'received', 'rejected', 'unknown')),
    reason TEXT,
    detail TEXT,
    -- D138: the transfer's destination as BBS is offered it ('' for the
    -- recipient's namespace), and the addresses BBS's result refused.
    destination TEXT NOT NULL DEFAULT '',
    refused BLOB,
    -- Whether BBS's result went to the relay stream it came on.
    reported INTEGER NOT NULL DEFAULT 0,
    -- Offered again after an earlier offer's result was lost: BBS may have
    -- it, so it never expires as rejected, only lapses to unknown.
    reoffered INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    attempted_at INTEGER,
    updated_at INTEGER NOT NULL,
    UNIQUE (origin_namespace, origin_message_id)
);
CREATE INDEX inbound_pending ON inbound (expires_at, id) WHERE state = 'pending';
CREATE INDEX inbound_attempted ON inbound (id) WHERE state = 'attempted';
CREATE INDEX inbound_sent ON inbound (expires_at) WHERE state IN ('sent', 'unknown');
CREATE INDEX inbound_settled ON inbound (updated_at)
    WHERE state IN ('received', 'rejected', 'unknown');
CREATE INDEX inbound_unreported ON inbound (relay_connection, id)
    WHERE reported = 0 AND state IN ('received', 'rejected');
-- Duplicates of a handoff that has no result yet: the same message under
-- another handoff ID. Each is owed the original's result once it has one,
-- never an answer before (the original may yet be rejected).
CREATE TABLE outbound_duplicates (
    bbs_handoff_id TEXT PRIMARY KEY,
    outbound_id INTEGER NOT NULL REFERENCES outbound (id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL
);
CREATE INDEX outbound_duplicates_of ON outbound_duplicates (outbound_id);
-- The same for imports, answered on the relay stream the duplicate came on.
CREATE TABLE inbound_duplicates (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    inbound_id INTEGER NOT NULL REFERENCES inbound (id) ON DELETE CASCADE,
    relay_handoff_id TEXT NOT NULL,
    relay_connection TEXT NOT NULL,
    reported INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    UNIQUE (relay_connection, relay_handoff_id)
);
CREATE INDEX inbound_duplicates_of ON inbound_duplicates (inbound_id);
CREATE INDEX inbound_duplicates_unreported ON inbound_duplicates (relay_connection, id)
    WHERE reported = 0;
CREATE TRIGGER inbound_settled BEFORE UPDATE OF state ON inbound
WHEN OLD.state IN ('received', 'rejected')
    OR (OLD.state IN ('sent', 'unknown') AND NEW.state = 'attempted')
BEGIN SELECT RAISE(ABORT, 'an import never changes once settled, and is re-offered only from pending'); END;
"#;

/// Why a handoff with cc was never sent (D138).
const RELAY_CC_UNSUPPORTED: &str = "the relay does not support cc (cc.v1)";

/// `refused` as kept for a handoff of `message` (its bytes) to
/// `destination` (D138; see [`bbs_core::cc::kept_refusals`]).
fn kept_refusals(
    message: &[u8],
    destination: &str,
    refused: &[mp::AddressRefusal],
) -> Vec<mp::AddressRefusal> {
    if refused.is_empty() {
        return Vec::new();
    }
    let m = mp::Message::decode(message).unwrap_or_default();
    bbs_core::cc::kept_refusals(&m, destination, refused)
}

/// The refusals for a message with cc toward a hop without cc.v1: each
/// address it names in `destination`. None when it has no cc.
fn cc_refusals(message: &[u8], destination: &str) -> Option<Vec<mp::AddressRefusal>> {
    let m = <mp::Message as prost::Message>::decode(message).ok()?;
    if m.cc.is_empty() {
        return None;
    }
    Some(bbs_core::cc::refusals(
        &bbs_core::cc::named(&m, destination),
        crate::verify::CC_UNSUPPORTED,
        RELAY_CC_UNSUPPORTED,
    ))
}

/// The schema version. A store at schema 3 is migrated; older ones, from
/// development builds, are not: the operator deletes them.
const VERSION: i64 = 4;

/// The whole schema, for a new store.
fn schema() -> String {
    format!(
        "{SCHEMA}{}{OUTBOUND_INDEXES}",
        OUTBOUND_TABLE.replace("{table}", "outbound")
    )
}

/// `path` with `suffix` appended: `-wal` and `-shm`, as SQLite names its WAL
/// files, or the adapter's own `.lock`.
fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// The store's WAL files, where they exist, must be as private as it is.
fn check_sidecars(path: &Path) -> Result<()> {
    for suffix in ["-wal", "-shm"] {
        let p = sidecar(path, suffix);
        match std::fs::symlink_metadata(&p) {
            Ok(_) => {
                files::open_private(&p)?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("reading {}", p.display())),
        }
    }
    Ok(())
}

/// Write a consistent snapshot of the store at `path` to `destination`, a
/// new file, while an adapter may be running on it. The copy goes through
/// SQLite's online backup API from a read-only connection holding one read
/// transaction, into a private (0600) temporary file beside `destination`
/// that is synced and then published without overwriting anything. The
/// store is neither locked, migrated nor recovered.
pub fn backup(path: &Path, destination: &Path) -> Result<()> {
    if destination.symlink_metadata().is_ok() {
        bail!(
            "backup destination already exists: {}",
            destination.display()
        );
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut name = destination.as_os_str().to_owned();
        name.push(suffix);
        if Path::new(&name).symlink_metadata().is_ok() {
            bail!("backup destination has a SQLite sidecar; choose a new path");
        }
    }
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let resolved = parent
        .canonicalize()
        .with_context(|| format!("reading {}", parent.display()))?
        .join(
            destination
                .file_name()
                .context("backup destination needs a filename")?,
        );
    // SQLite and the adapter own these names even while they do not exist.
    let source = path
        .canonicalize()
        .with_context(|| format!("opening backup source {}", path.display()))?;
    for owned in ["-wal", "-shm", "-journal", ".lock"] {
        let mut name = source.as_os_str().to_owned();
        name.push(owned);
        if resolved == Path::new(&name) {
            bail!("backup destination is a store sidecar; choose a different path");
        }
    }
    let store = Store::open_read_only(path)?;
    // NamedTempFile creates the file owner-only: the store holds signed
    // envelopes and message bytes.
    let temporary = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("creating backup in {}", parent.display()))?;
    store.copy_to(temporary.path())?;
    temporary.as_file().sync_all().context("syncing backup")?;
    temporary.persist_noclobber(destination).with_context(|| {
        format!(
            "saving backup to {} without overwriting",
            destination.display()
        )
    })?;
    Ok(())
}

/// Owe BBS an outbound row's result (`?2` is now); the caller adds the row
/// filter.
const OWE_REPORT: &str = "INSERT INTO reports (bbs_handoff_id, state, reason, detail, expires_at,
         created_at, refused)
     SELECT bbs_handoff_id, state, coalesce(reason, ''), coalesce(detail, ''), expires_at, ?2,
         refused
     FROM outbound";

/// Addresses refused (D138), as stored: an encoded `TransferResult`
/// carrying only its refused list; None for none.
fn encode_refused(refused: &[mp::AddressRefusal]) -> Option<Vec<u8>> {
    (!refused.is_empty()).then(|| {
        mp::TransferResult {
            refused: refused.to_vec(),
            ..Default::default()
        }
        .encode_to_vec()
    })
}

/// The refused addresses stored as [`encode_refused`] writes them.
pub(crate) fn decode_refused(bytes: Option<Vec<u8>>) -> Vec<mp::AddressRefusal> {
    bytes
        .and_then(|b| mp::TransferResult::decode(b.as_slice()).ok())
        .map(|r| r.refused)
        .unwrap_or_default()
}

/// A settled handoff's result as its duplicates get it: received is
/// already known, a rejection is the original's. `o` is the original's row.
const DUPLICATE_RESULT: &str = "o.state,
     CASE o.state WHEN 'received' THEN 'already_known' ELSE coalesce(o.reason, '') END,
     CASE o.state WHEN 'received' THEN '' ELSE coalesce(o.detail, '') END";

/// How long a result BBS's stream took is kept, to send again on a new
/// stream should BBS have ended the old one before acting on it (BBS keeps a
/// handoff's first result and ignores repeats). Never past the handoff's
/// deadline.
pub const REPORT_KEEP_MICROS: i64 = 3_600_000_000;

/// A namespace's trusted binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    pub namespace: String,
    pub authority_key: Vec<u8>,
    pub revision: u64,
    pub disabled: bool,
}

/// A handoff already stored, as a new offer finds it. A duplicate of one
/// that is not settled is recorded to get its result when it has one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prior {
    pub id: i64,
    pub state: String,
    pub reason: String,
    pub detail: String,
}

impl Prior {
    /// Whether it has a result: received or rejected.
    pub fn settled(&self) -> bool {
        self.state == "received" || self.state == "rejected"
    }
}

/// What storing a new handoff found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Intake {
    New,
    /// The same origin with identical bytes is already known.
    Duplicate(Prior),
    /// The same origin with different bytes.
    Conflict,
    /// (Outbound) BBS offered this handoff ID before, with the same bytes.
    Repeated(Prior),
    /// (Outbound) BBS offered this handoff ID before, with other bytes.
    HandoffReused,
}

/// A claimed handoff to queue: its row, handoff ID and the bytes to send
/// (an outbound envelope, or an inbound message).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claimed {
    pub id: i64,
    pub handoff_id: String,
    pub bytes: Vec<u8>,
    /// The destination to send it with (D138): empty for the recipient's
    /// namespace.
    pub destination: String,
}

/// A handoff's settled result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// The inbound row, or for a result owed to BBS, its report.
    pub id: i64,
    /// The handoff ID the other side knows it by: BBS's for outbound work,
    /// the relay's for inbound.
    pub handoff_id: String,
    /// For inbound work, the relay stream it arrived on.
    pub connection: String,
    pub state: String,
    pub reason: String,
    pub detail: String,
    /// For an import's result to the relay: `id` is a duplicate transfer's
    /// (in `inbound_duplicates`), answered with its original's result.
    pub duplicate: bool,
    /// The addresses the result refused (D138).
    pub refused: Vec<mp::AddressRefusal>,
}

/// Which direction a handoff goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// BBS to Hub.
    Outbound,
    /// Hub to BBS.
    Inbound,
}

impl Direction {
    fn table(self) -> &'static str {
        match self {
            Direction::Outbound => "outbound",
            Direction::Inbound => "inbound",
        }
    }
}

pub struct Store {
    conn: Connection,
    _lock: Option<File>,
}

/// Owe BBS settled outbound row `id`'s result, and the same to each of its
/// duplicates, which then wait no longer.
fn owe_outbound(conn: &Connection, id: i64, now: i64) -> Result<()> {
    conn.execute(&format!("{OWE_REPORT} WHERE id = ?1"), params![id, now])?;
    conn.execute(
        &format!(
            "INSERT INTO reports (bbs_handoff_id, state, reason, detail, expires_at, created_at,
                 refused)
             SELECT d.bbs_handoff_id, {DUPLICATE_RESULT}, o.expires_at, ?2,
                 CASE o.state WHEN 'rejected' THEN o.refused END
             FROM outbound_duplicates d JOIN outbound o ON o.id = d.outbound_id
             WHERE o.id = ?1"
        ),
        params![id, now],
    )?;
    conn.execute(
        "DELETE FROM outbound_duplicates WHERE outbound_id = ?1",
        [id],
    )?;
    Ok(())
}

impl Store {
    /// Open (creating, owner-only) the store at `path` for the one adapter
    /// that may use it, and turn handoffs a previous run left attempted
    /// into unknown. The database, its lock and its WAL files must be this
    /// user's own and private (see [`crate::files`]); a parent directory it
    /// creates is owner-only.
    pub fn open(path: &Path, now: i64) -> Result<Store> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            files::create_private_dir(dir)?;
        }
        let main = files::open_or_create_private(path)?;
        let lock_path = sidecar(path, ".lock");
        let lock = files::open_or_create_private(&lock_path)?;
        if lock.try_lock().is_err() {
            bail!(
                "another adapter is using the store {} (locked by {})",
                path.display(),
                lock_path.display()
            );
        }
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        if !files::same_file(&main, path)? {
            bail!("{} changed while it was being opened", path.display());
        }
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", true)?;
        check_sidecars(path)?;
        let mut store = Store {
            conn,
            _lock: Some(lock),
        };
        store.migrate()?;
        let (out, inc) = store.recover(now)?;
        if out + inc > 0 {
            tracing::warn!(
                outbound = out,
                inbound = inc,
                "handoffs interrupted by the last stop are now unknown and will not be sent again"
            );
        }
        Ok(store)
    }

    /// Open an existing store read-only, for inspection beside a running
    /// adapter.
    pub fn open_read_only(path: &Path) -> Result<Store> {
        let main = files::open_private(path)?;
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("opening {}", path.display()))?;
        if !files::same_file(&main, path)? {
            bail!("{} changed while it was being opened", path.display());
        }
        check_sidecars(path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        Ok(Store { conn, _lock: None })
    }

    fn migrate(&mut self) -> Result<()> {
        let version: i64 = self
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))?;
        match version {
            0 => {
                let tx = self.conn.transaction()?;
                tx.execute_batch(&schema())?;
                tx.pragma_update(None, "user_version", VERSION)?;
                tx.commit()?;
                Ok(())
            }
            3 => {
                // The outbound table is rebuilt: foreign keys stay off while
                // it is, so its duplicates are not deleted with it (SQLite
                // ignores the pragma inside a transaction).
                self.conn.pragma_update(None, "foreign_keys", false)?;
                let migrated = (|| -> Result<()> {
                    let tx = self.conn.transaction()?;
                    tx.execute_batch(&OUTBOUND_TABLE.replace("{table}", "outbound_v4"))?;
                    tx.execute_batch(MIGRATE_3)?;
                    tx.execute_batch(OUTBOUND_INDEXES)?;
                    let broken: i64 =
                        tx.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
                            r.get(0)
                        })?;
                    if broken > 0 {
                        bail!("migrating the adapter store broke {broken} foreign keys");
                    }
                    tx.pragma_update(None, "user_version", VERSION)?;
                    tx.commit()?;
                    Ok(())
                })();
                self.conn.pragma_update(None, "foreign_keys", true)?;
                migrated.context("migrating the adapter store from schema 3 to 4")
            }
            VERSION => Ok(()),
            v if v < VERSION => bail!(
                "the adapter store has schema {v}, from an earlier development build; this \
                 adapter needs schema {VERSION} and does not migrate it. Stop the adapter, \
                 delete the store (with its -wal, -shm and .lock files), then start it again"
            ),
            v => bail!("the adapter store has schema {v}; this adapter knows {VERSION}"),
        }
    }

    /// Handoffs left attempted by a stop may or may not have left: unknown.
    /// An outbound send is never sent again; an import is offered again when
    /// BBS reconnects ([`Store::reoffer_inbound`]).
    fn recover(&mut self, now: i64) -> Result<(usize, usize)> {
        let mut n = [0; 2];
        for (i, dir) in [Direction::Outbound, Direction::Inbound].iter().enumerate() {
            n[i] = self.conn.execute(
                &format!(
                    "UPDATE {} SET state = 'unknown', reason = 'restart_after_attempt',
                     updated_at = ?1 WHERE state = 'attempted'",
                    dir.table()
                ),
                [now],
            )?;
        }
        Ok((n[0], n[1]))
    }

    // ---- identity ----------------------------------------------------------

    /// Record this installation's identity, refusing a store made for
    /// another namespace or installation. A new key and credential for the
    /// same installation replace the old.
    pub fn check_identity(
        &self,
        namespace: &str,
        installation_id: &str,
        public_key: &[u8],
        credential: &mp::SignedRecord,
        now: i64,
    ) -> Result<()> {
        let existing: Option<(String, String)> = self
            .conn
            .query_row(
                "SELECT namespace, installation_id FROM identity WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((ns, inst)) = existing
            && (ns != namespace || inst != installation_id)
        {
            bail!(
                "this store belongs to installation {inst} of namespace {ns}, not \
                 {installation_id} of {namespace}; use a new store for another installation"
            );
        }
        self.conn.execute(
            "INSERT INTO identity (id, namespace, installation_id, public_key, credential, updated_at)
             VALUES (1, ?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (id) DO UPDATE SET public_key = ?3, credential = ?4, updated_at = ?5
             WHERE public_key != ?3 OR credential != ?4",
            params![
                namespace,
                installation_id,
                public_key,
                credential.encode_to_vec(),
                now
            ],
        )?;
        Ok(())
    }

    // ---- trust ---------------------------------------------------------------

    pub fn binding(&self, namespace: &str) -> Result<Option<Binding>> {
        Ok(self
            .conn
            .query_row(
                "SELECT authority_key, revision, disabled FROM bindings WHERE namespace = ?1",
                [namespace],
                |r| {
                    Ok(Binding {
                        namespace: namespace.to_string(),
                        authority_key: r.get(0)?,
                        revision: r.get::<_, i64>(1)? as u64,
                        disabled: r.get(2)?,
                    })
                },
            )
            .optional()?)
    }

    /// Store a binding from the trust source: a higher revision replaces
    /// the stored one, a lower one is ignored, and the same revision with
    /// different contents is a conflict that keeps the stored one. Returns
    /// whether it changed anything.
    pub fn put_binding(&self, b: &Binding, now: i64) -> Result<bool> {
        if let Some(cur) = self.binding(&b.namespace)? {
            if b.revision < cur.revision || *b == cur {
                return Ok(false);
            }
            if b.revision == cur.revision {
                bail!(
                    "binding for {} at revision {} conflicts with the stored one",
                    b.namespace,
                    b.revision
                );
            }
        }
        self.conn.execute(
            "INSERT INTO bindings (namespace, authority_key, revision, disabled, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (namespace) DO UPDATE SET authority_key = ?2, revision = ?3,
                 disabled = ?4, updated_at = ?5",
            params![
                b.namespace,
                b.authority_key,
                b.revision as i64,
                b.disabled,
                now
            ],
        )?;
        Ok(true)
    }

    /// Whether `namespace` has a trusted, enabled binding.
    pub fn enrolled(&self, namespace: &str) -> Result<bool> {
        Ok(self.binding(namespace)?.is_some_and(|b| !b.disabled))
    }

    pub fn revoked(&self, namespace: &str, public_key: &[u8]) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM revocations WHERE namespace = ?1 AND public_key = ?2",
                params![namespace, public_key],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Store a verified revocation; returns whether it was new. Revocation
    /// is permanent: an older credential never undoes it.
    pub fn put_revocation(
        &self,
        namespace: &str,
        public_key: &[u8],
        rec: &mp::SignedRecord,
        now: i64,
    ) -> Result<bool> {
        Ok(self.conn.execute(
            "INSERT OR IGNORE INTO revocations (namespace, public_key, record, learned_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![namespace, public_key, rec.encode_to_vec(), now],
        )? > 0)
    }

    // ---- publication and session -------------------------------------------

    /// The last accepted catalog revision.
    pub fn catalog_revision(&self) -> Result<Option<u64>> {
        Ok(self
            .conn
            .query_row("SELECT revision FROM catalog WHERE id = 1", [], |r| {
                r.get::<_, i64>(0)
            })
            .optional()?
            .map(|r| r as u64))
    }

    /// Keep a newer catalog snapshot; returns whether it was kept. The first
    /// catalog on a BBS stream (`snapshot`) is kept whatever its revision,
    /// so a BBS whose database was reset, restarting its revisions, is not
    /// ignored; later ones on the stream only move forward.
    pub fn put_catalog(
        &self,
        catalog: &bbs_core::hub_proto::integration::PublishedCatalog,
        snapshot: bool,
        now: i64,
    ) -> Result<bool> {
        match self.catalog_revision()? {
            Some(r) if catalog.revision == r && snapshot => {
                // The same revision again: keep it, it may differ after a reset.
            }
            Some(r) if catalog.revision <= r && !snapshot => return Ok(false),
            _ => {}
        }
        self.conn.execute(
            "INSERT INTO catalog (id, revision, entities, snapshot, received_at)
             VALUES (1, ?1, ?2, ?3, ?4)
             ON CONFLICT (id) DO UPDATE SET revision = ?1, entities = ?2, snapshot = ?3,
                 received_at = ?4",
            params![
                catalog.revision as i64,
                catalog.entities.len() as i64,
                catalog.encode_to_vec(),
                now
            ],
        )?;
        Ok(true)
    }

    pub fn session_started(&self, connection: &str, relay: &str, now: i64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO relay_session (id, connection_id, relay_installation, connected_at)
             VALUES (1, ?1, ?2, ?3)
             ON CONFLICT (id) DO UPDATE SET connection_id = ?1, relay_installation = ?2,
                 connected_at = ?3, ready_at = NULL, ended_at = NULL",
            params![connection, relay, now],
        )?;
        Ok(())
    }

    pub fn session_ready(&self, connection: &str, now: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE relay_session SET ready_at = ?2 WHERE connection_id = ?1",
            params![connection, now],
        )?;
        Ok(())
    }

    pub fn session_ended(&self, connection: &str, now: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE relay_session SET ended_at = ?2 WHERE connection_id = ?1",
            params![connection, now],
        )?;
        Ok(())
    }

    // ---- handoffs ------------------------------------------------------------

    /// Store a message BBS handed off for Hub, for namespace `destination`,
    /// pending. A handoff ID BBS used before is a repeat (same bytes) or a
    /// reuse (other bytes); a known origin with other bytes is a conflict,
    /// and with the same bytes, for the same destination, a duplicate: a
    /// new destination is new work (D138). A
    /// duplicate of a handoff not yet settled is recorded, to be owed its
    /// result once it has one; otherwise, in every case but new, nothing
    /// new is stored.
    #[allow(clippy::too_many_arguments)]
    pub fn intake_outbound(
        &self,
        bbs_handoff_id: &str,
        handoff_id: &str,
        origin: &mp::MessageRef,
        recipient_namespace: &str,
        destination: &str,
        message: &[u8],
        expires_at: i64,
        now: i64,
    ) -> Result<Intake> {
        // BBS's handoff ID is known from an original or, until its
        // original settles, from a duplicate waiting on it.
        if let Some((bytes, prior)) = self.prior(
            Direction::Outbound,
            "bbs_handoff_id = ?1
             OR id = (SELECT outbound_id FROM outbound_duplicates WHERE bbs_handoff_id = ?1)",
            &[bbs_handoff_id],
        )? {
            return Ok(if bytes == message {
                Intake::Repeated(prior)
            } else {
                Intake::HandoffReused
            });
        }
        if let Some(intake) = self.known(Direction::Outbound, origin, Some(destination), message)? {
            if let Intake::Duplicate(prior) = &intake
                && !prior.settled()
            {
                self.conn.execute(
                    "INSERT OR IGNORE INTO outbound_duplicates (bbs_handoff_id, outbound_id,
                         created_at) VALUES (?1, ?2, ?3)",
                    params![bbs_handoff_id, prior.id, now],
                )?;
            }
            return Ok(intake);
        }
        self.conn.execute(
            "INSERT INTO outbound (bbs_handoff_id, handoff_id, origin_namespace, origin_message_id,
                 recipient_namespace, destination, message, expires_at, state, created_at,
                 updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', ?9, ?9)",
            params![
                bbs_handoff_id,
                handoff_id,
                origin.namespace,
                origin.message_id,
                recipient_namespace,
                destination,
                message,
                expires_at,
                now
            ],
        )?;
        Ok(Intake::New)
    }

    /// Store a verified message from the relay for BBS, pending, as
    /// [`Store::intake_outbound`] does, to offer with `destination` (empty
    /// for the recipient's namespace). Every import is for this
    /// installation's namespace, so a message has one.
    #[allow(clippy::too_many_arguments)]
    pub fn intake_inbound(
        &self,
        handoff_id: &str,
        relay_handoff_id: &str,
        relay_connection: &str,
        origin: &mp::MessageRef,
        destination: &str,
        message: &[u8],
        envelope: &[u8],
        expires_at: i64,
        now: i64,
    ) -> Result<Intake> {
        if let Some(intake) = self.known(Direction::Inbound, origin, None, message)? {
            if let Intake::Duplicate(prior) = &intake
                && !prior.settled()
            {
                // The relay sending the original's own handoff again on its
                // stream is not a second transfer: it gets one result.
                self.conn.execute(
                    "INSERT OR IGNORE INTO inbound_duplicates (inbound_id, relay_handoff_id,
                         relay_connection, created_at)
                     SELECT ?1, ?2, ?3, ?4 WHERE NOT EXISTS (SELECT 1 FROM inbound
                         WHERE id = ?1 AND relay_handoff_id = ?2 AND relay_connection = ?3)",
                    params![prior.id, relay_handoff_id, relay_connection, now],
                )?;
            }
            return Ok(intake);
        }
        self.conn.execute(
            "INSERT INTO inbound (handoff_id, relay_handoff_id, relay_connection,
                 origin_namespace, origin_message_id, message, envelope, expires_at, state,
                 created_at, updated_at, destination)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', ?9, ?9, ?10)",
            params![
                handoff_id,
                relay_handoff_id,
                relay_connection,
                origin.namespace,
                origin.message_id,
                message,
                envelope,
                expires_at,
                now,
                destination
            ],
        )?;
        Ok(Intake::New)
    }

    /// A known origin: a conflict when any row of it has other bytes,
    /// else a duplicate of the row for `destination` (outbound), if any.
    fn known(
        &self,
        dir: Direction,
        origin: &mp::MessageRef,
        destination: Option<&str>,
        message: &[u8],
    ) -> Result<Option<Intake>> {
        let conflict: bool = self.conn.query_row(
            &format!(
                "SELECT EXISTS (SELECT 1 FROM {} WHERE origin_namespace = ?1
                     AND origin_message_id = ?2 AND message != ?3)",
                dir.table()
            ),
            params![origin.namespace, origin.message_id, message],
            |r| r.get(0),
        )?;
        if conflict {
            return Ok(Some(Intake::Conflict));
        }
        let found = match destination {
            Some(d) => self.prior(
                dir,
                "origin_namespace = ?1 AND origin_message_id = ?2 AND destination = ?3",
                &[&origin.namespace, &origin.message_id, d],
            )?,
            None => self.prior(
                dir,
                "origin_namespace = ?1 AND origin_message_id = ?2",
                &[&origin.namespace, &origin.message_id],
            )?,
        };
        Ok(found.map(|(bytes, prior)| {
            if bytes == message {
                Intake::Duplicate(prior)
            } else {
                Intake::Conflict
            }
        }))
    }

    fn prior(
        &self,
        dir: Direction,
        filter: &str,
        args: &[&str],
    ) -> Result<Option<(Vec<u8>, Prior)>> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT message, id, state, coalesce(reason, ''), coalesce(detail, '')
                     FROM {} WHERE {filter}",
                    dir.table()
                ),
                rusqlite::params_from_iter(args),
                |r| {
                    Ok((
                        r.get(0)?,
                        Prior {
                            id: r.get(1)?,
                            state: r.get(2)?,
                            reason: r.get(3)?,
                            detail: r.get(4)?,
                        },
                    ))
                },
            )
            .optional()?)
    }

    /// Sent work with no result by its deadline: `unknown`, as is a
    /// re-offered import still pending then (it may have reached BBS the
    /// first time). Returns how many.
    pub fn lapse(&self, dir: Direction, now: i64) -> Result<usize> {
        let reoffered = match dir {
            Direction::Outbound => "",
            Direction::Inbound => " OR (state = 'pending' AND reoffered = 1)",
        };
        Ok(self.conn.execute(
            &format!(
                "UPDATE {} SET state = 'unknown', reason = 'no_result_by_deadline',
                 updated_at = ?1 WHERE (state = 'sent'{reoffered}) AND expires_at <= ?1",
                dir.table()
            ),
            [now],
        )?)
    }

    /// Imports sent to an earlier BBS stream, or unknown, go back to pending
    /// to be offered again: the result was lost with that stream, and BBS
    /// answers a message it has as already known. Marked re-offered, they
    /// never expire as rejected ([`Store::lapse`]). Returns how many.
    pub fn reoffer_inbound(&self, now: i64) -> Result<usize> {
        Ok(self.conn.execute(
            "UPDATE inbound SET state = 'pending', reoffered = 1, updated_at = ?1
             WHERE state IN ('sent', 'unknown') AND expires_at > ?1",
            [now],
        )?)
    }

    /// Delete rows settled (received, rejected or unknown) before `before`,
    /// and results for BBS kept past their time. Returns how many rows each
    /// way.
    pub fn purge_settled(&self, before: i64, now: i64) -> Result<(usize, usize)> {
        let mut n = [0; 2];
        for (i, dir) in [Direction::Outbound, Direction::Inbound].iter().enumerate() {
            n[i] = self.conn.execute(
                &format!(
                    "DELETE FROM {} WHERE state IN ('received', 'rejected', 'unknown')
                     AND updated_at < ?1",
                    dir.table()
                ),
                [before],
            )?;
        }
        self.conn.execute(
            "DELETE FROM reports WHERE taken_at IS NOT NULL
             AND (taken_at + ?2 <= ?1 OR coalesce(expires_at, ?1 + 1) <= ?1)",
            params![now, REPORT_KEEP_MICROS],
        )?;
        Ok((n[0], n[1]))
    }

    /// Reject pending work whose deadline has passed by `now`, as expired,
    /// except a re-offered import, which lapses instead. Returns the rows it
    /// rejected.
    pub fn expire(&mut self, dir: Direction, now: i64) -> Result<Vec<i64>> {
        let fresh = match dir {
            Direction::Outbound => "",
            Direction::Inbound => " AND reoffered = 0",
        };
        let tx = self.conn.transaction()?;
        let ids = {
            let mut stmt = tx.prepare(&format!(
                "SELECT id FROM {} WHERE state = 'pending' AND expires_at <= ?1{fresh}
                 ORDER BY id",
                dir.table()
            ))?;
            stmt.query_map([now], |r| r.get(0))?
                .collect::<Result<Vec<i64>, _>>()?
        };
        for id in &ids {
            tx.execute(
                &format!(
                    "UPDATE {} SET state = 'rejected', reason = 'expired',
                     detail = 'the delivery deadline passed before it was sent', updated_at = ?2
                     WHERE id = ?1 AND state = 'pending'",
                    dir.table()
                ),
                params![id, now],
            )?;
            if dir == Direction::Outbound {
                owe_outbound(&tx, *id, now)?;
            }
        }
        tx.commit()?;
        Ok(ids)
    }

    /// Claim the oldest unexpired pending outbound handoff for relay stream
    /// `connection`: mark it attempted, and commit, before the caller queues
    /// it. Its envelope is signed by `seal` at the first claim and kept
    /// (D114): a claim returned to pending is offered again unchanged.
    /// D138: without the relay's cc.v1 (`cc` false), a handoff whose
    /// message has cc is never sent: it is rejected `cc_unsupported`
    /// instead, refusing each address it carries to its destination.
    pub fn claim_outbound(
        &mut self,
        connection: &str,
        cc: bool,
        now: i64,
        seal: impl FnOnce(&[u8]) -> Vec<u8>,
    ) -> Result<Option<Claimed>> {
        let tx = self.conn.transaction()?;
        type Row = (i64, String, Vec<u8>, Option<Vec<u8>>, String, String);
        let (id, handoff_id, message, envelope, destination) = loop {
            let row: Option<Row> = tx
                .query_row(
                    "SELECT id, handoff_id, message, envelope,
                         CASE WHEN destination = recipient_namespace THEN '' ELSE destination END,
                         destination
                     FROM outbound
                     WHERE state = 'pending' AND expires_at > ?1 ORDER BY id LIMIT 1",
                    [now],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                        ))
                    },
                )
                .optional()?;
            let Some((id, handoff_id, message, envelope, offered, destination)) = row else {
                tx.commit()?;
                return Ok(None);
            };
            if !cc && let Some(refused) = cc_refusals(&message, &destination) {
                tx.execute(
                    "UPDATE outbound SET state = 'rejected', reason = ?2, detail = ?3,
                         refused = ?4, updated_at = ?5
                     WHERE id = ?1",
                    params![
                        id,
                        crate::verify::CC_UNSUPPORTED,
                        RELAY_CC_UNSUPPORTED,
                        encode_refused(&refused),
                        now
                    ],
                )?;
                owe_outbound(&tx, id, now)?;
                continue;
            }
            break (id, handoff_id, message, envelope, offered);
        };
        let envelope = envelope.unwrap_or_else(|| seal(&message));
        tx.execute(
            "UPDATE outbound SET state = 'attempted', envelope = ?2, connection_id = ?3,
                 attempted_at = ?4, updated_at = ?4
             WHERE id = ?1 AND state = 'pending'",
            params![id, envelope, connection, now],
        )?;
        tx.commit()?;
        Ok(Some(Claimed {
            id,
            handoff_id,
            bytes: envelope,
            destination,
        }))
    }

    /// Claim the oldest unexpired pending inbound handoff for BBS.
    pub fn claim_inbound(&mut self, now: i64) -> Result<Option<Claimed>> {
        let tx = self.conn.transaction()?;
        let row: Option<(i64, String, Vec<u8>, String)> = tx
            .query_row(
                "SELECT id, handoff_id, message, destination FROM inbound
                 WHERE state = 'pending' AND expires_at > ?1 ORDER BY id LIMIT 1",
                [now],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((id, handoff_id, message, destination)) = row else {
            return Ok(None);
        };
        tx.execute(
            "UPDATE inbound SET state = 'attempted', attempted_at = ?2, updated_at = ?2
             WHERE id = ?1 AND state = 'pending'",
            params![id, now],
        )?;
        tx.commit()?;
        Ok(Some(Claimed {
            id,
            handoff_id,
            bytes: message,
            destination,
        }))
    }

    /// A claim the transport took: `sent`. Never replaces a result already
    /// recorded.
    pub fn mark_sent(&self, dir: Direction, id: i64, now: i64) -> Result<()> {
        self.conn.execute(
            &format!(
                "UPDATE {} SET state = 'sent', updated_at = ?2 WHERE id = ?1 AND state = 'attempted'",
                dir.table()
            ),
            params![id, now],
        )?;
        Ok(())
    }

    /// Claims whose frames provably never left (still queued when their
    /// stream closed) return to pending, to be offered again.
    pub fn requeue(&self, dir: Direction, id: i64, now: i64) -> Result<()> {
        self.conn.execute(
            &format!(
                "UPDATE {} SET state = 'pending', updated_at = ?2 WHERE id = ?1 AND state = 'attempted'",
                dir.table()
            ),
            params![id, now],
        )?;
        Ok(())
    }

    /// Record the relay's result for outbound handoff `handoff_id`, accepted
    /// only from the stream it was attempted on, and only over attempted,
    /// sent or unknown: the first result stands. Returns whether it changed
    /// the handoff (and so has a result to report to BBS).
    #[allow(clippy::too_many_arguments)]
    pub fn outbound_result(
        &self,
        handoff_id: &str,
        connection: &str,
        state: &str,
        reason: &str,
        detail: &str,
        refused: &[mp::AddressRefusal],
        now: i64,
    ) -> Result<bool> {
        let tx = self.conn.unchecked_transaction()?;
        // D138: each refusal checked against what the message names in the
        // handoff's destination.
        let row: Option<(Vec<u8>, String)> = tx
            .query_row(
                "SELECT message, destination FROM outbound
                 WHERE handoff_id = ?1 AND connection_id = ?2
                     AND state IN ('attempted', 'sent', 'unknown')",
                params![handoff_id, connection],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let refused = row.map_or_else(Vec::new, |(message, destination)| {
            kept_refusals(&message, &destination, refused)
        });
        let id: Option<i64> = tx
            .query_row(
                "UPDATE outbound SET state = ?3, reason = NULLIF(?4, ''), detail = NULLIF(?5, ''),
                     updated_at = ?6, refused = ?7
                 WHERE handoff_id = ?1 AND connection_id = ?2
                     AND state IN ('attempted', 'sent', 'unknown')
                 RETURNING id",
                params![
                    handoff_id,
                    connection,
                    state,
                    reason,
                    detail,
                    now,
                    encode_refused(&refused)
                ],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = id {
            owe_outbound(&tx, id, now)?;
        }
        tx.commit()?;
        Ok(id.is_some())
    }

    /// Record BBS's import result for inbound handoff `handoff_id`, over
    /// attempted, sent or unknown only. Returns the outcome to report to the
    /// relay when it changed the handoff.
    pub fn inbound_result(
        &self,
        handoff_id: &str,
        state: &str,
        reason: &str,
        detail: &str,
        refused: &[mp::AddressRefusal],
        now: i64,
    ) -> Result<Option<Outcome>> {
        let row: Option<(Vec<u8>, String)> = self
            .conn
            .query_row(
                "SELECT message, destination FROM inbound
                 WHERE handoff_id = ?1 AND state IN ('attempted', 'sent', 'unknown')",
                [handoff_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let refused = row.map_or_else(Vec::new, |(message, destination)| {
            kept_refusals(&message, &destination, refused)
        });
        let changed = self.conn.execute(
            "UPDATE inbound SET state = ?2, reason = NULLIF(?3, ''), detail = NULLIF(?4, ''),
                 updated_at = ?5, refused = ?6
             WHERE handoff_id = ?1 AND state IN ('attempted', 'sent', 'unknown')",
            params![
                handoff_id,
                state,
                reason,
                detail,
                now,
                encode_refused(&refused)
            ],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        self.inbound_outcome("handoff_id = ?1", handoff_id)
    }

    fn inbound_outcome(&self, filter: &str, key: &str) -> Result<Option<Outcome>> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT id, relay_handoff_id, relay_connection, state,
                         coalesce(reason, ''), coalesce(detail, ''), refused
                     FROM inbound WHERE {filter}"
                ),
                [key],
                |r| {
                    Ok(Outcome {
                        id: r.get(0)?,
                        handoff_id: r.get(1)?,
                        connection: r.get(2)?,
                        state: r.get(3)?,
                        reason: r.get(4)?,
                        detail: r.get(5)?,
                        duplicate: false,
                        refused: decode_refused(r.get(6)?),
                    })
                },
            )
            .optional()?)
    }

    /// Inbound row `id`'s outcome, to report to the relay.
    pub fn inbound_outcome_of(&self, id: i64) -> Result<Option<Outcome>> {
        self.inbound_outcome("id = ?1", &id.to_string())
    }

    /// Owe BBS a result for its handoff `bbs_handoff_id` that the adapter
    /// settled itself (refused, already known, or a repeat's stored result),
    /// kept as a relay's result is. `expires_at` is the message's deadline,
    /// when it has one.
    #[allow(clippy::too_many_arguments)]
    pub fn owe_report(
        &self,
        bbs_handoff_id: &str,
        state: &str,
        reason: &str,
        detail: &str,
        refused: &[mp::AddressRefusal],
        expires_at: Option<i64>,
        now: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO reports (bbs_handoff_id, state, reason, detail, expires_at, created_at,
                 refused)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                bbs_handoff_id,
                state,
                reason,
                detail,
                expires_at,
                now,
                encode_refused(refused)
            ],
        )?;
        Ok(())
    }

    /// Results for BBS after report `after`, oldest first: those still owed,
    /// and those first taken recently enough, and before their deadline, to
    /// send again (what [`Store::purge_settled`] would keep). Each Outcome's
    /// ID is its report's. Report IDs follow the order results land in, so
    /// a stream's cursor misses none.
    pub fn unreported(&self, after: i64, now: i64, limit: usize) -> Result<Vec<Outcome>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, bbs_handoff_id, '', state, reason, detail, refused
             FROM reports WHERE id > ?1 AND (taken_at IS NULL
                 OR (taken_at + ?3 > ?2 AND coalesce(expires_at, ?2 + 1) > ?2))
             ORDER BY id LIMIT ?4",
        )?;
        let rows = stmt.query_map(params![after, now, REPORT_KEEP_MICROS, limit as i64], |r| {
            Ok(Outcome {
                id: r.get(0)?,
                handoff_id: r.get(1)?,
                connection: r.get(2)?,
                state: r.get(3)?,
                reason: r.get(4)?,
                detail: r.get(5)?,
                duplicate: false,
                refused: decode_refused(r.get(6)?),
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// How many results for BBS no transport has taken yet.
    pub fn owed_reports(&self) -> Result<usize> {
        Ok(self.conn.query_row(
            "SELECT count(*) FROM reports WHERE taken_at IS NULL",
            [],
            |r| r.get::<_, i64>(0),
        )? as usize)
    }

    /// The transport took report `id`: kept a while from the first time it
    /// was taken (sending it again starts no new while), then purged.
    pub fn mark_reported(&self, id: i64, now: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE reports SET taken_at = coalesce(taken_at, ?2) WHERE id = ?1",
            params![id, now],
        )?;
        Ok(())
    }

    /// BBS's import results not yet sent to relay stream `connection` (the
    /// only stream Hub accepts them on), and the same results owed to
    /// duplicates that came on it, up to `limit`, leaving out those in
    /// `queued` (keyed `(duplicate, id)`): already queued on that stream, so
    /// taken or gone with it. There is no cursor: a result lands whenever
    /// BBS answers, not in row order. Entries in `queued` reported since are
    /// dropped from it.
    pub fn relay_unreported(
        &self,
        connection: &str,
        queued: &mut HashSet<(bool, i64)>,
        limit: usize,
    ) -> Result<Vec<Outcome>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT 0, id, relay_handoff_id, relay_connection, state, coalesce(reason, ''),
                 coalesce(detail, ''), refused
             FROM inbound WHERE relay_connection = ?1 AND reported = 0
                 AND state IN ('received', 'rejected')
             UNION ALL
             SELECT 1, d.id, d.relay_handoff_id, d.relay_connection, {DUPLICATE_RESULT},
                 CASE o.state WHEN 'rejected' THEN o.refused END
             FROM inbound_duplicates d JOIN inbound o ON o.id = d.inbound_id
             WHERE d.relay_connection = ?1 AND d.reported = 0
                 AND o.state IN ('received', 'rejected')
             ORDER BY 1, 2"
        ))?;
        let mut rows = stmt.query([connection])?;
        let mut owed = Vec::new();
        let mut still = HashSet::new();
        // Read on until `limit` are found and every queued row has been
        // seen, so what is left in `queued` is still unreported.
        while owed.len() < limit || still.len() < queued.len() {
            let Some(r) = rows.next()? else { break };
            let key = (r.get(0)?, r.get(1)?);
            if queued.contains(&key) {
                still.insert(key);
            } else if owed.len() < limit {
                owed.push(Outcome {
                    id: key.1,
                    handoff_id: r.get(2)?,
                    connection: r.get(3)?,
                    state: r.get(4)?,
                    reason: r.get(5)?,
                    detail: r.get(6)?,
                    duplicate: key.0,
                    refused: decode_refused(r.get(7)?),
                });
            }
        }
        *queued = still;
        Ok(owed)
    }

    /// The relay's transport took import `id`'s result.
    pub fn mark_relay_reported(&self, id: i64) -> Result<()> {
        self.conn
            .execute("UPDATE inbound SET reported = 1 WHERE id = ?1", [id])?;
        Ok(())
    }

    /// The relay's transport took the result for duplicate transfer `id`.
    pub fn mark_duplicate_reported(&self, id: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE inbound_duplicates SET reported = 1 WHERE id = ?1",
            [id],
        )?;
        Ok(())
    }

    /// A handoff's state, reason and connection (tests and status).
    pub fn state(&self, dir: Direction, id: i64) -> Result<Option<(String, String)>> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT state, coalesce(reason, '') FROM {} WHERE id = ?1",
                    dir.table()
                ),
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    /// Copy the store to `destination` in one backup step, from a read
    /// transaction pinned first, so writers carry on and the copy is one
    /// snapshot.
    fn copy_to(&self, destination: &Path) -> Result<()> {
        self.conn.execute_batch("BEGIN")?;
        let _: i64 = self
            .conn
            .query_row("SELECT count(*) FROM sqlite_schema", [], |r| r.get(0))?;
        let mut target = Connection::open(destination)?;
        {
            let backup = rusqlite::backup::Backup::new(&self.conn, &mut target)?;
            match backup.step(-1)? {
                rusqlite::backup::StepResult::Done => {}
                other => bail!("backup did not complete: {other:?}"),
            }
        }
        self.conn.execute_batch("COMMIT")?;
        // A standalone database, without WAL files to copy with it.
        target.pragma_update(None, "journal_mode", "DELETE")?;
        target.close().map_err(|(_, e)| e)?;
        Ok(())
    }

    /// Handoffs by state, per direction.
    pub fn counts(&self, dir: Direction) -> Result<Vec<(String, i64)>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT state, count(*) FROM {} GROUP BY state ORDER BY state",
            dir.table()
        ))?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Trusted namespaces, for status.
    pub fn bindings(&self) -> Result<Vec<Binding>> {
        let mut stmt = self.conn.prepare(
            "SELECT namespace, authority_key, revision, disabled FROM bindings ORDER BY namespace",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(Binding {
                namespace: r.get(0)?,
                authority_key: r.get(1)?,
                revision: r.get::<_, i64>(2)? as u64,
                disabled: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The last relay session: connection ID, relay installation, whether its
    /// route was accepted and whether it has ended.
    pub fn session(&self) -> Result<Option<(String, String, bool, bool)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT connection_id, relay_installation, ready_at IS NOT NULL,
                     ended_at IS NOT NULL FROM relay_session WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?)
    }
}

#[cfg(test)]
mod tests;
