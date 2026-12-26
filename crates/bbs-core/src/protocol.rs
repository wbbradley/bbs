//! The wire contract is checked on every request, independently of discovery.

use anyhow::{Result, bail};
use semver::Version;
use tonic::metadata::{MetadataMap, MetadataValue};
use tonic::{Response, Status};

use crate::{proto, release};

/// The wire service's protobuf package; the epoch versions the contract within it.
pub const PACKAGE: &str = "bbs.v2";
pub const EPOCH: u32 = 3;
/// `EPOCH` as its metadata value.
const EPOCH_TEXT: &str = "3";
pub const CAPABILITIES: &[&str] = &[
    "named-agents.v1",
    "owner-attribution.v1",
    "human-token-sessions.v1",
    "group-archive.v1",
    "group-description.v1",
    "feed-filter.v1",
    "agent-control.v1",
    "agent-token-rotate.v1",
    "group-writers.v1",
    "group-add.v1",
    "feed-with.v1",
    "agent-activity.v1",
    "timers.v1",
    "human-messages.v1",
    "agent-summary.v1",
    "agent-effort.v1",
    "auto-reply.v1",
    "agent-interactions.v1",
    "message-search.v1",
    "blockers.v1",
    "blockers-mine.v1",
    "blockers-closed-order.v1",
    "blockers-order.v1",
    "agent-notes.v1",
    "feed-sync.v1",
    "agent-drain.v1",
    "blocker-choices.v1",
    "agent-focus.v1",
    "agent-goal.v1",
    "timers-edit.v1",
    "remote-directory.v1",
    "local-ids.v1",
    "blocker-goals.v1",
    "agent-drain-watch.v1",
    "agent-send-only.v1",
    "find.v1",
    "reply-mailboxes.v1",
    "blocker-search.v1",
    "agent-client.v1",
    "activity-output.v1",
    "later-queue.v1",
    "later-edit.v1",
    "later-move.v1",
    "later-unassigned.v1",
    "remote-mail.v1",
    "send-request-key.v1",
    "group-read.v1",
    "client-notices.v1",
    "cc.v1",
    "skip-notices.v1",
    "threads.v1",
    "later-thread.v1",
    "origins.v1",
];
/// The most bytes of capability names a ServerInfo may list, together.
const MAX_CAPABILITY_BYTES: usize = 8192;
const MAX_METADATA_BYTES: usize = 1024;
const MAX_VERSION_BYTES: usize = 128;
const REQUEST_KEYS: &[&str] = &[
    "bbs-client-kind",
    "bbs-client-version",
    "bbs-protocol-epoch",
    "bbs-required-capabilities",
];

#[derive(Clone, Default)]
pub struct Policy {
    minimum: Option<Version>,
    recommended: Option<Version>,
    /// Capabilities this server acts as if it lacked, as an older one would:
    /// only tests withhold any.
    withheld: Vec<&'static str>,
}

impl Policy {
    pub fn new(minimum: Option<Version>, recommended: Option<Version>) -> Result<Self> {
        for version in minimum.iter().chain(recommended.iter()) {
            if version.to_string().len() > MAX_VERSION_BYTES {
                bail!("client version policy exceeds {MAX_VERSION_BYTES} bytes");
            }
        }
        if let (Some(minimum), Some(recommended)) = (&minimum, &recommended)
            && recommended.cmp_precedence(minimum).is_lt()
        {
            bail!("recommended client version must not be below the minimum client version");
        }
        Ok(Self {
            minimum,
            recommended,
            withheld: Vec::new(),
        })
    }

    /// A server that lacks `capability`, as one from before it would: for
    /// tests of old-server behaviour, here and in the server crate.
    #[doc(hidden)]
    pub fn without(mut self, capability: &'static str) -> Self {
        self.withheld.push(capability);
        self
    }

    /// The client release this server recommends, if any.
    pub fn recommended(&self) -> Option<&Version> {
        self.recommended.as_ref()
    }

    fn offers(&self, capability: &str) -> bool {
        if self.withheld.contains(&capability) {
            return false;
        }
        CAPABILITIES.contains(&capability)
    }

    pub fn info(&self, require_human_token: bool) -> proto::ServerInfoResponse {
        proto::ServerInfoResponse {
            require_human_token,
            protocol_epoch: Some(EPOCH),
            capabilities: CAPABILITIES
                .iter()
                .filter(|c| self.offers(c))
                .map(|s| (*s).into())
                .collect(),
            release: Some(release::info()),
            minimum_client_version: self.minimum.as_ref().map(ToString::to_string),
            recommended_client_version: self.recommended.as_ref().map(ToString::to_string),
        }
    }

    fn hints(&self, metadata: &mut MetadataMap) {
        metadata.insert(
            "bbs-server-version",
            MetadataValue::from_static(release::VERSION),
        );
        metadata.insert("bbs-protocol-epoch", MetadataValue::from_static(EPOCH_TEXT));
        if let Some(version) = &self.minimum {
            metadata.insert(
                "bbs-minimum-client-version",
                version.to_string().parse().expect("SemVer is ASCII"),
            );
        }
        // Clients print an update notice when they are older than this, so
        // advertise the recommendation's MAJOR.MINOR.0: a client on the same
        // minor line is never told to take a patch release.
        if let Some(version) = &self.recommended {
            metadata.insert(
                "bbs-recommended-client-version",
                minor_line(version)
                    .to_string()
                    .parse()
                    .expect("SemVer is ASCII"),
            );
        }
    }

    pub fn status(&self, mut status: Status) -> Status {
        self.hints(status.metadata_mut());
        status
    }

    pub fn finish<T>(&self, result: Result<Response<T>, Status>) -> Result<Response<T>, Status> {
        result
            .map(|mut response| {
                self.hints(response.metadata_mut());
                response
            })
            .map_err(|status| self.status(status))
    }

    pub fn validate(&self, metadata: &MetadataMap) -> Result<(), Status> {
        self.validate_inner(metadata)
            .map_err(|status| self.status(status))
    }

    fn validate_inner(&self, metadata: &MetadataMap) -> Result<(), Status> {
        let mut size = 0;
        for key in REQUEST_KEYS {
            let values = metadata.get_all(*key);
            for value in values.iter() {
                size += key.len() + value.as_encoded_bytes().len();
            }
            if values.iter().count() > 1 {
                return Err(Status::invalid_argument(format!(
                    "duplicate {key} metadata"
                )));
            }
        }
        if size > MAX_METADATA_BYTES {
            return Err(Status::invalid_argument(
                "BBS compatibility metadata exceeds 1 KiB",
            ));
        }
        let get = |key| -> Result<Option<&str>, Status> {
            metadata
                .get(key)
                .map(|v| {
                    v.to_str()
                        .map_err(|_| Status::invalid_argument("invalid BBS compatibility metadata"))
                })
                .transpose()
        };
        if get("bbs-protocol-epoch")? != Some(EPOCH_TEXT) {
            return Err(Status::failed_precondition(format!(
                "incompatible BBS protocol: this server requires epoch {EPOCH} ({PACKAGE}); upgrade the client and server together"
            )));
        }
        if let Some(required) = get("bbs-required-capabilities")? {
            for capability in required.split(',') {
                if !valid_capability(capability) {
                    return Err(Status::invalid_argument(
                        "malformed required BBS capability",
                    ));
                }
                if !self.offers(capability) {
                    return Err(Status::failed_precondition(format!(
                        "incompatible BBS server: required capability {capability} is unavailable; upgrade the server or use a compatible client",
                    )));
                }
            }
        }
        let version = get("bbs-client-version")?
            .map(parse_version)
            .transpose()
            .map_err(|_| {
                Status::invalid_argument("malformed bbs-client-version; expected SemVer")
            })?;
        if let Some(minimum) = &self.minimum
            && version
                .as_ref()
                .is_none_or(|v| v.cmp_precedence(minimum).is_lt())
        {
            return Err(Status::failed_precondition(format!(
                "incompatible BBS client: server requires version {minimum} or newer; upgrade the client",
            )));
        }
        Ok(())
    }
}

/// The recommended client version from the first response that carried one;
/// a process talks to one server, so later responses repeat it.
static RECOMMENDED: std::sync::OnceLock<Version> = std::sync::OnceLock::new();

/// Remember the server's recommended client version from a response.
pub fn note_recommended(metadata: &MetadataMap) {
    if let Some(version) = metadata
        .get("bbs-recommended-client-version")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| parse_version(v).ok())
    {
        let _ = RECOMMENDED.set(version);
    }
}

/// One line for humans when this build is older than the recommended version.
/// `~` lets Cargo pick the newest patch release of that minor version.
pub fn update_notice() -> Option<String> {
    notice_for(RECOMMENDED.get()?, &Version::parse(release::VERSION).ok()?)
}

fn notice_for(recommended: &Version, current: &Version) -> Option<String> {
    recommended.cmp_precedence(current).is_gt().then(|| {
        format!(
            "bbs {recommended} is recommended (this is {current}): cargo install --locked bbs-cli --version '~{recommended}' && bbs setup"
        )
    })
}

fn parse_version(value: &str) -> Result<Version> {
    if value.len() > MAX_VERSION_BYTES {
        bail!("version is too long");
    }
    Ok(Version::parse(value)?)
}

fn valid_capability(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}

/// The kinds of client an agent can call with: a `bbs headless run` runner
/// and anything it started, or anything else.
pub const HEADLESS: &str = "headless";
pub const CLI: &str = "cli";

/// Whether a client's reported kind is worth recording. The kind is only
/// informational, so a server never refuses a call over it: a newer client
/// may report a kind this server doesn't know, and a malformed one is
/// dropped.
pub fn recordable_client_kind(kind: &str) -> bool {
    (1..=32).contains(&kind.len())
        && kind
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// This process's client kind, which the CLI sets once at startup; none for
/// other clients, such as the server's own.
static CLIENT_KIND: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();

/// This process's client kind, once set.
pub fn client_kind() -> Option<&'static str> {
    CLIENT_KIND.get().copied()
}

/// Set this process's client kind; the first call wins.
pub fn set_client_kind(kind: &'static str) {
    let _ = CLIENT_KIND.set(kind);
}

pub fn client_metadata(metadata: &mut MetadataMap, capabilities: &[&str]) {
    metadata.insert(
        "bbs-client-version",
        MetadataValue::from_static(release::VERSION),
    );
    if let Some(kind) = CLIENT_KIND.get() {
        metadata.insert("bbs-client-kind", MetadataValue::from_static(kind));
    }
    metadata.insert("bbs-protocol-epoch", MetadataValue::from_static(EPOCH_TEXT));
    if !capabilities.is_empty() {
        metadata.insert(
            "bbs-required-capabilities",
            capabilities
                .join(",")
                .parse()
                .expect("capability constants are ASCII"),
        );
    }
}

/// The first release of `version`'s MAJOR.MINOR line. A pre-release is
/// kept as it is, since that line has no release yet.
fn minor_line(version: &Version) -> Version {
    if version.pre.is_empty() {
        Version::new(version.major, version.minor, 0)
    } else {
        version.clone()
    }
}

/// Whether `err` says this client and the server cannot work together: a
/// different epoch, a missing capability, a client below the server's
/// minimum, or such a ServerInfo. Retrying cannot help; only an upgrade can.
pub fn is_incompatible(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|e| e.to_string().starts_with("incompatible BBS"))
}

/// Discovery is diagnostic, never permission to omit request-level requirements.
pub fn validate_info(info: &proto::ServerInfoResponse) -> Result<()> {
    if info.protocol_epoch != Some(EPOCH) {
        bail!(
            "incompatible BBS ServerInfo: expected protocol epoch {EPOCH}; coordinate a client/server upgrade"
        );
    }
    let release = info
        .release
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("invalid BBS ServerInfo: missing release identity"))?;
    parse_version(&release.version)
        .map_err(|_| anyhow::anyhow!("invalid BBS ServerInfo release version"))?;
    if release.revision.len() > 128 || release.revision.is_empty() {
        bail!("invalid BBS ServerInfo revision");
    }
    if info.capabilities.iter().any(|c| !valid_capability(c)) {
        bail!("invalid BBS ServerInfo capabilities");
    }
    if info.capabilities.iter().map(String::len).sum::<usize>() > MAX_CAPABILITY_BYTES {
        bail!(
            "incompatible BBS ServerInfo: its capabilities exceed {MAX_CAPABILITY_BYTES} bytes \
             together; coordinate a client/server upgrade"
        );
    }
    for version in info
        .minimum_client_version
        .iter()
        .chain(info.recommended_client_version.iter())
    {
        parse_version(version)
            .map_err(|_| anyhow::anyhow!("invalid BBS ServerInfo client version policy"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hints_advertise_the_recommended_minor_line() {
        let policy = Policy::new(None, Some(Version::parse("0.54.3").unwrap())).unwrap();
        let mut metadata = MetadataMap::new();
        policy.hints(&mut metadata);
        assert_eq!(
            metadata.get("bbs-recommended-client-version").unwrap(),
            "0.54.0"
        );
        assert_eq!(
            policy.info(false).recommended_client_version.as_deref(),
            Some("0.54.3")
        );
    }

    #[test]
    fn update_notice_only_for_older_builds() {
        let v = |s| Version::parse(s).unwrap();
        assert_eq!(
            notice_for(&v("0.5.0"), &v("0.4.0")).unwrap(),
            "bbs 0.5.0 is recommended (this is 0.4.0): cargo install --locked bbs-cli --version '~0.5.0' && bbs setup"
        );
        assert!(notice_for(&v("0.5.0"), &v("0.5.0")).is_none());
        assert!(notice_for(&v("0.5.0"), &v("0.5.1")).is_none());
        assert!(notice_for(&v("0.5.0"), &v("0.6.0")).is_none());
    }

    #[test]
    fn malformed_and_unsupported_requests_are_rejected() {
        let policy = Policy::default();
        let valid = || {
            let mut m = MetadataMap::new();
            client_metadata(&mut m, CAPABILITIES);
            m.insert("bbs-client-kind", MetadataValue::from_static(HEADLESS));
            m
        };
        policy.validate(&valid()).unwrap();
        // The kind is informational: any value passes.
        let mut unknown_kind = valid();
        unknown_kind.insert("bbs-client-kind", "Robot!".parse().unwrap());
        policy.validate(&unknown_kind).unwrap();
        assert!(recordable_client_kind("robot-2"));
        assert!(!recordable_client_kind("Robot!"));
        assert!(!recordable_client_kind(""));
        assert!(!recordable_client_kind(&"a".repeat(33)));
        assert_eq!(EPOCH_TEXT, EPOCH.to_string());
        assert_eq!(proto::bbs_server::SERVICE_NAME, format!("{PACKAGE}.Bbs"));
        // Epoch 2 clients predate the Hub model and stop here.
        for epoch in [
            None,
            Some("1"),
            Some("2"),
            Some("4"),
            Some("03"),
            Some("garbage"),
        ] {
            let mut m = valid();
            m.remove("bbs-protocol-epoch");
            if let Some(epoch) = epoch {
                m.insert("bbs-protocol-epoch", epoch.parse().unwrap());
            }
            let error = policy.validate(&m).unwrap_err();
            assert_eq!(error.code(), tonic::Code::FailedPrecondition);
            assert_eq!(error.metadata().get("bbs-protocol-epoch").unwrap(), "3");
        }
        for key in REQUEST_KEYS {
            let mut m = valid();
            let duplicate = m.get(*key).unwrap().clone();
            m.append(*key, duplicate);
            assert_eq!(
                policy.validate(&m).unwrap_err().code(),
                tonic::Code::InvalidArgument
            );
        }
        for capabilities in [
            "",
            "named-agents.v1,",
            "named-agents.v1, future.v1",
            "named-agents.v1,future.v1",
        ] {
            let mut m = valid();
            m.insert("bbs-required-capabilities", capabilities.parse().unwrap());
            assert!(policy.validate(&m).is_err());
        }
        let mut m = valid();
        m.insert(
            "bbs-required-capabilities",
            "named-agents.v1,".repeat(100).parse().unwrap(),
        );
        assert_eq!(
            policy.validate(&m).unwrap_err().code(),
            tonic::Code::InvalidArgument
        );
    }

    #[test]
    fn minimum_versions_use_semver_precedence() {
        let policy = Policy::new(
            Some("0.2.10".parse().unwrap()),
            Some("0.3.0".parse().unwrap()),
        )
        .unwrap();
        for (version, allowed) in [
            (None, false),
            (Some("broken"), false),
            (Some("0.2.9"), false),
            (Some("0.2.10-rc.1"), false),
            (Some("0.2.10"), true),
            (Some("0.2.10+build"), true),
            (Some("0.3.0"), true),
        ] {
            let mut m = MetadataMap::new();
            m.insert("bbs-protocol-epoch", "3".parse().unwrap());
            if let Some(version) = version {
                m.insert("bbs-client-version", version.parse().unwrap());
            }
            assert_eq!(policy.validate(&m).is_ok(), allowed, "{version:?}");
        }
        assert!(
            Policy::new(
                Some("2.0.0".parse().unwrap()),
                Some("1.0.0".parse().unwrap())
            )
            .is_err()
        );
        let mut m = MetadataMap::new();
        m.insert("bbs-protocol-epoch", "3".parse().unwrap());
        Policy::default().validate(&m).unwrap();
    }

    #[test]
    fn info_requires_present_contract_and_accepts_future_optional_capabilities() {
        let mut info = Policy::default().info(false);
        validate_info(&info).unwrap();
        info.capabilities.push("future.v1".into());
        validate_info(&info).unwrap();
        info.protocol_epoch = None;
        assert!(is_incompatible(&validate_info(&info).unwrap_err()));
        info.protocol_epoch = Some(EPOCH);
        info.release = None;
        assert!(validate_info(&info).is_err());
    }

    #[test]
    fn info_bounds_capabilities_by_total_size_not_count() {
        let mut info = Policy::default().info(false);
        // Many short capabilities pass, up to the total size exactly.
        let used: usize = info.capabilities.iter().map(String::len).sum();
        let mut room = MAX_CAPABILITY_BYTES - used;
        while room > 0 {
            let len = room.min(16);
            info.capabilities.push("x".repeat(len));
            room -= len;
        }
        assert!(info.capabilities.len() > 64);
        assert_eq!(
            info.capabilities.iter().map(String::len).sum::<usize>(),
            MAX_CAPABILITY_BYTES
        );
        validate_info(&info).unwrap();
        // One byte over is an incompatible server, not a malformed one.
        info.capabilities.push("x".into());
        assert!(is_incompatible(&validate_info(&info).unwrap_err()));
        // A malformed entry is still refused.
        info.capabilities.truncate(1);
        info.capabilities.push("x".repeat(129));
        let err = validate_info(&info).unwrap_err();
        assert!(!is_incompatible(&err), "{err}");
    }
}
