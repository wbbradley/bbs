//! Thread messages the agent still owes a reply (threads.v1). The owner reads
//! a thread, not the activity log, so a turn that ends without a reply is
//! prompted once more, and then its closing text is posted in the thread.

use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::harness::Event;
use crate::backend::Backend;
use crate::config::Config;
use crate::proto;
use crate::service::Caller;
use bbs_core::blocker_limits::MAX_STORED_BODY_BYTES as MAX_REPLY;

/// An error quoted in closing text has no bound of its own.
const MAX_NOTICE: usize = 1024;

/// At most `max` bytes of `text`.
fn cut(text: &str, max: usize) -> &str {
    let mut end = max.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Saved in the runner's state from the message's arrival until the thread has
/// a reply, so that a restart in between does not lose it.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Pending {
    pub thread: i64,
    pub message: i64,
    pub body: String,
    /// The thread's current version when the message's turn started, 0 for
    /// none; None before that, or if the server could not say. A new version
    /// since then is the reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<i64>,
    /// The agent was prompted once more.
    #[serde(default)]
    pub reminded: bool,
    /// The closing text of the message's own turn.
    #[serde(default)]
    pub text: String,
    /// Prompt once more now.
    #[serde(skip)]
    pub due: bool,
    /// The runner stopped before the message was dealt with, so the reminder
    /// repeats it.
    #[serde(skip)]
    pub restarted: bool,
}

impl Pending {
    pub fn new(message: &proto::Message, thread: i64) -> Self {
        Pending {
            thread,
            message: message.id,
            body: message.body.clone(),
            ..Default::default()
        }
    }

    pub fn replied(&self, thread: &proto::Thread) -> bool {
        match self.head {
            Some(head) => head_id(thread) != head,
            None => !thread.waiting,
        }
    }

    /// The prompt of the turn after one that did not reply.
    pub fn reminder(&self, owner: &str) -> String {
        if self.restarted {
            return format!(
                "(Your runner restarted before you replied to this message from {owner}.)\n\n{}\n\n{}",
                self.body,
                note(owner, self)
            );
        }
        let thread = self.thread;
        format!(
            "(You have not replied in thread {thread}, where {owner} is waiting for you. Reply \
             now with bbs_blocker_put and thread {thread}, with needs_answer false unless {owner} \
             must answer something. If the work goes on, say so briefly; you can post there again \
             later. Your plain text in this turn is not sent to {owner}.)"
        )
    }

    /// What to post for the agent: what it said, then why it is posted if
    /// that needs saying.
    pub fn closing(&self, last: &str, notice: Option<&str>, agent: &str) -> String {
        let mut said: Vec<&str> = [self.text.trim(), last.trim()]
            .into_iter()
            .filter(|t| !t.is_empty())
            .collect();
        said.dedup();
        let nothing = format!("{agent} ended its turn without a reply.");
        let notice = notice.or(said.is_empty().then_some(nothing.as_str()));
        let tail = notice.map_or(String::new(), |n| {
            let kept = cut(n, MAX_NOTICE);
            let more = if kept.len() < n.len() { "…" } else { "" };
            format!("\n\n{kept}{more}")
        });
        let mut body = said.join("\n\n");
        if body.len() + tail.len() > MAX_REPLY {
            let mark = format!("\n\n(Cut here; the rest is in {agent}'s activity log.)");
            let room = MAX_REPLY.saturating_sub(tail.len() + mark.len());
            body.truncate(cut(&body, room).len());
            body.push_str(&mark);
        }
        format!("{body}{tail}").trim_start().to_string()
    }
}

/// Added to the prompt of a turn that a thread message started, or the answer
/// to a question there.
pub fn note(owner: &str, pending: &Pending) -> String {
    let thread = pending.thread;
    let so_far = match pending.head {
        Some(head) if head > 0 => format!(" bbs_blocker_get {head} shows the thread so far."),
        _ => String::new(),
    };
    format!(
        "({owner} wrote this in thread {thread}. Reply with bbs_blocker_put and thread {thread}, \
         with needs_answer false unless {owner} must answer something; your plain text in this \
         turn is not sent to {owner}.{so_far})"
    )
}

/// The id of the thread's current version, 0 before the first.
pub fn head_id(thread: &proto::Thread) -> i64 {
    thread.current.as_ref().map_or(0, |c| c.id)
}

/// The thread's current version is a question its human has yet to answer.
pub fn asks(thread: &proto::Thread) -> bool {
    thread
        .current
        .as_ref()
        .is_some_and(|c| !c.informational && c.status() == proto::BlockerStatus::BlockerOpen)
}

pub async fn get(config: &Config, dir: &Path, token: &str, id: i64) -> Result<proto::Thread> {
    let ask = async {
        let caller = Caller {
            token: Some(token.to_string()),
            ..Default::default()
        };
        let mut backend = Backend::open(config, dir, caller).await?;
        backend.get_thread(proto::GetThreadRequest { id }).await
    };
    tokio::time::timeout(Duration::from_secs(10), ask)
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("timed out")))
}

/// The last text of a turn with nothing but tool calls after it.
#[derive(Default)]
pub struct LastText {
    text: String,
    /// A tool call came after it: the next text replaces it.
    ended: bool,
    /// The message ended: the next text is a paragraph of its own.
    message_ended: bool,
}

impl LastText {
    pub fn see(&mut self, event: &Event) {
        match event {
            Event::Text(_, text) => self.push(text),
            Event::TextEnd(_, text) => {
                self.push(text.as_deref().unwrap_or_default());
                self.message_ended = true;
            }
            Event::Tool(..) => self.ended = true,
            _ => {}
        }
    }

    fn push(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if std::mem::take(&mut self.ended) {
            self.text.clear();
        }
        if std::mem::take(&mut self.message_ended) && !self.text.is_empty() {
            self.text.push_str("\n\n");
        }
        // More than fits in a reply is cut there, so it need not be kept.
        if self.text.len() <= MAX_REPLY {
            self.text.push_str(text);
        }
    }

    pub fn take(&mut self) -> String {
        std::mem::take(self).text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(text: &str) -> Event {
        Event::Text(Default::default(), text.into())
    }

    #[test]
    fn the_last_text_is_what_follows_the_last_tool_call_that_text_follows() {
        let mut last = LastText::default();
        for event in [
            text("Looking."),
            Event::Tool("1".into(), Default::default()),
            text("All "),
            text("good."),
            Event::TextEnd(Default::default(), None),
            text("Bye."),
            Event::Tool("2".into(), Default::default()),
        ] {
            last.see(&event);
        }
        assert_eq!(last.take(), "All good.\n\nBye.");
        assert_eq!(last.take(), "");
    }

    #[test]
    fn the_closing_text_fits_a_reply_and_is_never_blank() {
        let mut pending = Pending::default();
        assert_eq!(
            pending.closing(" \n", None, "Zed"),
            "Zed ended its turn without a reply."
        );
        pending.text = "Done.\n".into();
        assert_eq!(pending.closing("Done.", None, "Zed"), "Done.");
        assert_eq!(
            pending.closing("Posted.", Some("Zed's turn failed."), "Zed"),
            "Done.\n\nPosted.\n\nZed's turn failed."
        );
        pending.text = "é".repeat(MAX_REPLY);
        let body = pending.closing("", Some("Zed's turn failed."), "Zed");
        assert!(body.len() <= MAX_REPLY && body.len() > MAX_REPLY - 4);
        assert!(
            body.ends_with("activity log.)\n\nZed's turn failed."),
            "{body}"
        );
        // An error longer than a reply is cut too, with or without text.
        let error = "é".repeat(4500);
        let body = pending.closing("", Some(&error), "Zed");
        assert!(body.len() <= MAX_REPLY, "{}", body.len());
        assert!(body.contains("activity log.)\n\néé") && body.ends_with("é…"));
        let body = Pending::default().closing("", Some(&error), "Zed");
        assert_eq!(body, "é".repeat(MAX_NOTICE / 2) + "…");
    }

    #[test]
    fn a_reply_is_a_version_newer_than_the_turn() {
        let at = |id: i64, waiting| proto::Thread {
            current: (id > 0).then(|| proto::Blocker {
                id,
                ..Default::default()
            }),
            waiting,
            ..Default::default()
        };
        let mut pending = Pending::default();
        assert!(!pending.replied(&at(0, true)));
        assert!(pending.replied(&at(7, false)));
        // An earlier turn's reply, put after this message was written.
        pending.head = Some(7);
        assert!(!pending.replied(&at(7, false)));
        assert!(pending.replied(&at(8, false)));
    }
}
