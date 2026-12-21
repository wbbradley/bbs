//! A mail wait that outlives network drops, for `bbs read --wait` and the
//! headless runner. A laptop lid closing, a Wi-Fi change or a server restart
//! ends the stream; the wait reconnects with capped exponential backoff and
//! returns only mail or an error that retrying cannot fix.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use tokio::time::Instant;

use crate::backend::Backend;
use crate::config::Config;
use crate::proto;
use crate::service::Caller;

const FIRST_DELAY: Duration = Duration::from_secs(1);
const MAX_DELAY: Duration = Duration::from_secs(30);
/// A wait open this long had a working connection: the backoff starts over.
const HEALTHY: Duration = Duration::from_secs(60);
/// After a drop the server holds the old wait until its keepalive notices the
/// dead connection (a 20s ping and a 10s timeout). Until then a new wait is
/// refused as "already running"; past this grace, another process holds it.
const BUSY_GRACE: Duration = Duration::from_secs(90);
/// The server's authentication limiter asks callers to retry after a minute.
const RATE_LIMITED: Duration = Duration::from_secs(60);

/// Whether the server simply could not be reached or the connection broke, as
/// opposed to a refusal that retrying cannot fix. Classifies by code, never by
/// error text.
pub fn transient(error: &anyhow::Error) -> bool {
    use tonic::Code;
    if let Some(status) = error.downcast_ref::<tonic::Status>() {
        return matches!(
            status.code(),
            Code::Unavailable
                | Code::DeadlineExceeded
                | Code::Unknown
                | Code::Internal
                | Code::Cancelled
        );
    }
    error.downcast_ref::<tonic::transport::Error>().is_some()
        && !error
            .chain()
            .any(|cause| cause.is::<tonic::codegen::http::uri::InvalidUri>())
}

fn busy(error: &anyhow::Error) -> bool {
    format!("{error:#}").contains("already running")
}

fn code(error: &anyhow::Error) -> Option<tonic::Code> {
    error
        .downcast_ref::<tonic::Status>()
        .map(tonic::Status::code)
}

/// A refusal no retry can fix. The server sends every other service error as
/// FailedPrecondition, a passing "database is locked" included, so a
/// persistent wait retries what is not listed here.
fn fatal(error: &anyhow::Error) -> bool {
    use tonic::Code;
    matches!(
        code(error),
        Some(Code::Unauthenticated | Code::InvalidArgument | Code::Unimplemented)
    ) || crate::protocol::is_incompatible(error)
        || format!("{error:#}").contains("retired while waiting")
}

/// A change in the connection, for the caller to report.
pub enum Report<'a> {
    /// The connection failed; the wait retries after `delay`. Sent once per
    /// outage, not for every attempt.
    Lost {
        error: &'a anyhow::Error,
        delay: Duration,
    },
    /// The server refused the wait for a reason that may pass (a persistent
    /// wait only); the wait retries after `delay`.
    Refused {
        error: &'a anyhow::Error,
        delay: Duration,
    },
    /// The server is reachable again after a loss.
    Restored,
}

/// When to retry, and how long to wait first.
#[derive(Debug)]
struct Policy {
    delay: Duration,
    /// The headless runner's wait, which must outlast what an interactive
    /// `read --wait` reports at once: it retries every refusal not known to be
    /// fatal, and "already running" even before any drop, since it may follow
    /// a token takeover whose old wait still holds the inbox.
    persistent: bool,
    /// A transient failure happened, so a refusal as "already running" may be
    /// this process's own dead wait.
    dropped: bool,
    busy_since: Option<Instant>,
}

#[derive(Debug, PartialEq)]
enum Next {
    Retry(Duration),
    Fail,
}

impl Policy {
    fn new(persistent: bool) -> Self {
        Self {
            delay: FIRST_DELAY,
            persistent,
            dropped: false,
            busy_since: None,
        }
    }

    /// Decide after a failed attempt that started at `started`.
    fn after_error(&mut self, error: &anyhow::Error, started: Instant, now: Instant) -> Next {
        let mut floor = Duration::ZERO;
        if busy(error) {
            if !(self.dropped || self.persistent) {
                return Next::Fail;
            }
            let since = *self.busy_since.get_or_insert(started);
            if now.duration_since(since) >= BUSY_GRACE {
                return Next::Fail;
            }
        } else if transient(error) {
            self.dropped = true;
            self.busy_since = None;
            if now.duration_since(started) >= HEALTHY {
                self.delay = FIRST_DELAY;
            }
        } else if self.persistent && !fatal(error) {
            if code(error) == Some(tonic::Code::ResourceExhausted) {
                floor = RATE_LIMITED;
            }
        } else {
            return Next::Fail;
        }
        let delay = self.delay;
        self.delay = (self.delay * 2).min(MAX_DELAY);
        Next::Retry(jitter(delay).max(floor))
    }

    /// A wait returned normally.
    fn succeeded(&mut self) {
        self.delay = FIRST_DELAY;
        self.busy_since = None;
    }
}

/// Spread reconnects by up to a fifth either way, so agents that lost the same
/// server do not all return at the same moment.
fn jitter(delay: Duration) -> Duration {
    delay.mul_f64(rand::random_range(0.8..=1.2))
}

/// One inbox's (or reply mailbox's) wait, kept open across connection loss.
pub struct MailWait {
    config: Config,
    dir: PathBuf,
    caller: Caller,
    limit: Option<u32>,
    mailbox: Option<String>,
    skip_notices: bool,
    backend: Option<Backend>,
    policy: Policy,
    down: bool,
    report: Box<dyn FnMut(Report<'_>) + Send>,
}

impl MailWait {
    pub fn new(
        config: Config,
        dir: PathBuf,
        caller: Caller,
        limit: Option<u32>,
        mailbox: Option<String>,
    ) -> Self {
        Self {
            config,
            dir,
            caller,
            limit,
            mailbox,
            skip_notices: false,
            backend: None,
            policy: Policy::new(false),
            down: false,
            report: Box::new(|_| {}),
        }
    }

    /// Wait as the headless runner does: retry every refusal not known to be
    /// fatal, and "already running" from the first attempt.
    pub fn persistent(mut self) -> Self {
        self.policy.persistent = true;
        self
    }

    /// Take notices without returning or waking for them (skip-notices.v1).
    pub fn skip_notices(mut self, skip: bool) -> Self {
        self.skip_notices = skip;
        self
    }

    pub fn report(mut self, report: impl FnMut(Report<'_>) + Send + 'static) -> Self {
        self.report = Box::new(report);
        self
    }

    /// The next batch of mail, taken as `read` would. Waits through connection
    /// loss; fails only on an error that retrying cannot fix.
    pub async fn next(&mut self) -> Result<Vec<proto::Message>> {
        loop {
            let started = Instant::now();
            let attempt = async {
                if self.backend.is_none() {
                    let backend =
                        Backend::open(&self.config, &self.dir, self.caller.clone()).await?;
                    self.backend = Some(backend);
                    if std::mem::take(&mut self.down) {
                        (self.report)(Report::Restored);
                    }
                }
                let backend = self.backend.as_mut().expect("opened above");
                backend
                    .wait_for_mail(proto::WaitRequest {
                        limit: self.limit,
                        mailbox: self.mailbox.clone(),
                        skip_notices: self.skip_notices,
                    })
                    .await
            };
            let error = match attempt.await {
                Ok(batch) => {
                    self.policy.succeeded();
                    if batch.is_empty() {
                        continue;
                    }
                    return Ok(batch);
                }
                Err(error) => error,
            };
            let Next::Retry(delay) = self.policy.after_error(&error, started, Instant::now())
            else {
                return Err(error);
            };
            if transient(&error) {
                self.backend = None;
                if !self.down {
                    self.down = true;
                    (self.report)(Report::Lost {
                        error: &error,
                        delay,
                    });
                }
            } else if !busy(&error) {
                (self.report)(Report::Refused {
                    error: &error,
                    delay,
                });
            }
            tokio::time::sleep(delay).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(code: tonic::Code, message: &str) -> anyhow::Error {
        anyhow::Error::new(tonic::Status::new(code, message.to_string()))
            .context(message.to_string())
    }

    fn busy_error() -> anyhow::Error {
        status(
            tonic::Code::FailedPrecondition,
            "another `bbs read --wait` is already running for Mateo",
        )
    }

    #[test]
    fn classifies_codes_without_matching_error_text() {
        use tonic::Code;
        for code in [
            Code::Unavailable,
            Code::DeadlineExceeded,
            Code::Unknown,
            Code::Internal,
            Code::Cancelled,
        ] {
            assert!(transient(&status(code, "permission denied")));
        }
        for code in [
            Code::Unauthenticated,
            Code::PermissionDenied,
            Code::FailedPrecondition,
            Code::Unimplemented,
            Code::NotFound,
            Code::InvalidArgument,
            Code::ResourceExhausted,
            Code::DataLoss,
        ] {
            assert!(!transient(&status(code, "h2 connection lost")));
        }
        assert!(!transient(&anyhow::anyhow!("h2 connection lost")));
        let invalid =
            tonic::transport::Endpoint::from_shared("http://bad host".to_string()).unwrap_err();
        assert!(!transient(&anyhow::Error::new(invalid)));
    }

    #[test]
    fn backoff_doubles_to_a_cap_and_restarts_after_a_healthy_wait() {
        let mut policy = Policy::new(false);
        let reset = status(tonic::Code::Unknown, "error reading a body from connection");
        let t = Instant::now();
        let mut delays = Vec::new();
        for _ in 0..8 {
            let Next::Retry(delay) = policy.after_error(&reset, t, t) else {
                panic!("a dropped connection is retried");
            };
            delays.push(delay);
        }
        let bounds = [1, 2, 4, 8, 16, 30, 30, 30];
        for (delay, base) in delays.iter().zip(bounds) {
            let base = Duration::from_secs(base);
            assert!(
                *delay >= base.mul_f64(0.8) && *delay <= base.mul_f64(1.2),
                "{delay:?} for {base:?}"
            );
        }
        // A wait that stayed open a while worked: start over.
        let Next::Retry(delay) = policy.after_error(&reset, t, t + HEALTHY) else {
            panic!("retried");
        };
        assert!(delay <= FIRST_DELAY.mul_f64(1.2));
    }

    #[test]
    fn refusals_retrying_cannot_fix_end_the_wait() {
        let t = Instant::now();
        // Even a persistent wait ends on these.
        let mut policy = Policy::new(true);
        let incompatible = status(
            tonic::Code::FailedPrecondition,
            "incompatible BBS protocol: this server requires epoch 4",
        );
        assert_eq!(policy.after_error(&incompatible, t, t), Next::Fail);
        let token = status(tonic::Code::Unauthenticated, "unknown or retired token");
        assert_eq!(policy.after_error(&token, t, t), Next::Fail);
        let retired = status(
            tonic::Code::FailedPrecondition,
            "Mateo was retired while waiting",
        );
        assert_eq!(policy.after_error(&retired, t, t), Next::Fail);
        let mailbox = status(tonic::Code::InvalidArgument, "invalid mailbox");
        assert_eq!(policy.after_error(&mailbox, t, t), Next::Fail);
    }

    #[test]
    fn a_persistent_wait_retries_refusals_that_may_pass() {
        let t = Instant::now();
        // The server sends every service error as FailedPrecondition.
        let locked = status(tonic::Code::FailedPrecondition, "database is locked");
        assert_eq!(Policy::new(false).after_error(&locked, t, t), Next::Fail);
        let mut policy = Policy::new(true);
        assert!(matches!(policy.after_error(&locked, t, t), Next::Retry(_)));
        // The limiter asks for a minute.
        let limited = status(
            tonic::Code::ResourceExhausted,
            "too many failed authentications; retry after one minute",
        );
        let Next::Retry(delay) = policy.after_error(&limited, t, t) else {
            panic!("a rate limit passes");
        };
        assert!(delay >= RATE_LIMITED, "{delay:?}");
        assert_eq!(Policy::new(false).after_error(&limited, t, t), Next::Fail);
    }

    #[test]
    fn a_second_waiter_fails_at_once_but_a_dropped_one_waits_out_its_old_slot() {
        let t = Instant::now();
        // Another process holds the inbox: say so at once.
        assert_eq!(
            Policy::new(false).after_error(&busy_error(), t, t),
            Next::Fail
        );

        // After a drop, the server still holds this process's dead wait.
        let mut policy = Policy::new(false);
        let reset = status(tonic::Code::Unavailable, "connection reset");
        assert!(matches!(policy.after_error(&reset, t, t), Next::Retry(_)));
        assert!(matches!(
            policy.after_error(&busy_error(), t, t),
            Next::Retry(_)
        ));
        let later = t + BUSY_GRACE - Duration::from_secs(1);
        assert!(matches!(
            policy.after_error(&busy_error(), later, later),
            Next::Retry(_)
        ));
        let past = t + BUSY_GRACE;
        assert_eq!(policy.after_error(&busy_error(), past, past), Next::Fail);

        // The headless runner retries a busy inbox from the start, for a while.
        let mut policy = Policy::new(true);
        assert!(matches!(
            policy.after_error(&busy_error(), t, t),
            Next::Retry(_)
        ));
        assert_eq!(policy.after_error(&busy_error(), past, past), Next::Fail);
    }

    #[test]
    fn a_new_drop_restarts_the_busy_grace() {
        let t = Instant::now();
        let mut policy = Policy::new(false);
        let reset = status(tonic::Code::Unavailable, "connection reset");
        policy.after_error(&reset, t, t);
        policy.after_error(&busy_error(), t, t);
        let later = t + BUSY_GRACE;
        policy.after_error(&reset, later, later);
        assert!(matches!(
            policy.after_error(&busy_error(), later, later),
            Next::Retry(_)
        ));
    }
}
