//! What a `bbs headless run` and its fake harness report, as they report it:
//! the runner's log records and its reports to the board, traced on its
//! stderr, and the rows a fake writes to a FIFO. Tests wait on these instead
//! of polling.
#![allow(dead_code)]

use std::collections::HashMap;
use std::future::Future;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{ChildStderr, Command};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::sync::watch;

/// How long a wait may take before the test fails.
pub const WAIT: Duration = Duration::from_secs(20);

/// The `BBS_LOG` filter under which a runner traces what `Feed::runner` reads.
pub const TRACE: &str =
    "bbs::headless::log=trace,bbs::headless::side=debug,bbs::headless::effort=debug";

/// Rows by source: "log" for the runner's log records, "traced" for the rest
/// it traces (its reports to the board), or a FIFO's file name.
type Rows = HashMap<String, Vec<Value>>;

/// Release a fake blocked reading the FIFO at `path`. Opening a FIFO to
/// write blocks until its reader opens it, so this fails the test after
/// `WAIT` rather than hanging if the fake never gets there.
pub fn release(path: &Path) {
    let (tx, rx) = std::sync::mpsc::channel();
    let path = path.to_path_buf();
    std::thread::spawn(move || {
        std::fs::write(path, "go").unwrap();
        let _ = tx.send(());
    });
    rx.recv_timeout(WAIT)
        .expect("the fake opened the FIFO to wait on it");
}

#[derive(Clone)]
pub struct Feed(Arc<watch::Sender<Rows>>);

impl Default for Feed {
    fn default() -> Self {
        Feed(Arc::new(watch::Sender::new(Rows::new())))
    }
}

impl Feed {
    fn add(&self, source: &str, row: Value) {
        self.0
            .send_modify(|rows| rows.entry(source.into()).or_default().push(row));
    }

    /// Make a FIFO at `path` for a fake to append JSON rows to; its rows go
    /// under its file name.
    pub fn fifo(&self, path: &Path) {
        assert!(Command::new("mkfifo").arg(path).status().unwrap().success());
        // Also open for writing, so reading never ends between writers.
        let fifo = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        let source = path.file_name().unwrap().to_str().unwrap().to_string();
        let feed = self.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(fifo).lines() {
                let Ok(line) = line else { return };
                if let Ok(row) = serde_json::from_str(&line) {
                    feed.add(&source, row);
                }
            }
        });
    }

    /// Read the stderr of a runner started with `BBS_LOG_STDERR=1` and
    /// `BBS_LOG` set to `TRACE`. Other lines pass through to the test's own.
    pub fn runner(&self, stderr: ChildStderr) {
        let feed = self.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines() {
                let Ok(line) = line else { return };
                // A record that doesn't parse passes through, so the test
                // fails on what it waited for, with the line in its output.
                let record = line
                    .split_once(" bbs::headless::log: ")
                    .and_then(|(_, record)| serde_json::from_str(record).ok());
                if let Some(record) = record {
                    feed.add("log", record);
                } else if let Some((_, traced)) = line.split_once(" bbs::headless::") {
                    feed.add("traced", traced.into());
                } else {
                    eprintln!("{line}");
                }
            }
        });
    }

    pub fn rows(&self, source: &str) -> Vec<Value> {
        self.0.borrow().get(source).cloned().unwrap_or_default()
    }

    /// Whether `source`'s rows come to satisfy `predicate` within `WAIT`.
    pub async fn reached(&self, source: &str, predicate: impl Fn(&[Value]) -> bool) -> bool {
        let mut rx = self.0.subscribe();
        let done = rx.wait_for(|rows| predicate(rows.get(source).map_or(&[], Vec::as_slice)));
        tokio::time::timeout(WAIT, done).await.is_ok()
    }

    /// Wait until `source`'s rows satisfy `predicate`.
    pub async fn wait(&self, source: &str, predicate: impl Fn(&[Value]) -> bool) {
        if !self.reached(source, predicate).await {
            panic!("timed out waiting on {source}: {:#?}", self.rows(source));
        }
    }

    /// Check `f` now and after each new row, until it returns `Some`.
    pub async fn until<T, F: Future<Output = Option<T>>>(
        &self,
        what: &str,
        mut f: impl FnMut() -> F,
    ) -> T {
        let mut rx = self.0.subscribe();
        let done = async {
            loop {
                rx.borrow_and_update();
                if let Some(v) = f().await {
                    return v;
                }
                rx.changed().await.unwrap();
            }
        };
        tokio::time::timeout(WAIT, done)
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
    }
}
