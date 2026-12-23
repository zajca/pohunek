//! The supervisor's short list of what egress refused, kept in the instance
//! directory for `session inspect`.
//!
//! Egress reads what a guest writes, so its reports are taken as untrusted:
//! lines are bounded, parsed strictly and capped.

// Rust guideline compliant 2026-12-23

use std::io::{BufRead as _, BufReader, Read};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use crate::egress::{Refused, MAX_REFUSED_LINE_BYTES};

/// The list, in the instance's directory.
pub(super) const RECORD: &str = "refusals.json";
/// How many refusals are kept, the newest last.
const KEPT: usize = 16;
/// Longest time between two writes of the list, however fast a guest asks.
const WRITE_PAUSE: Duration = Duration::from_millis(250);
/// Reports waiting for the writer; further ones are dropped.
const WAITING: usize = 64;
/// How long the last write may take after egress ended.
const FINISH_DEADLINE: Duration = Duration::from_secs(2);

/// The threads that write the list of one egress process.
#[derive(Debug)]
pub(super) struct Keeper {
    done: Receiver<()>,
}

impl Keeper {
    /// Waits for what egress reported before it ended to be written.
    pub(super) fn finish(self) {
        // A list that cannot be written in time is left as it is.
        let _ = self.done.recv_timeout(FINISH_DEADLINE);
    }
}

/// Writes what `reports` says to the file at `record` until it ends.
pub(super) fn keep(reports: impl Read + Send + 'static, record: PathBuf) -> Keeper {
    let (report, reported) = mpsc::sync_channel(WAITING);
    let (finished, done) = mpsc::channel();
    thread::spawn(move || {
        let mut reports = BufReader::new(reports);
        let limit = u64::try_from(MAX_REFUSED_LINE_BYTES).unwrap_or(u64::MAX);
        let mut line = Vec::new();
        loop {
            line.clear();
            match (&mut reports).take(limit).read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            if let Some(refused) = Refused::from_line(&line) {
                // A full queue drops the report and never stalls egress.
                let _ = report.try_send(refused);
            }
        }
    });
    thread::spawn(move || {
        let mut kept: Vec<Refused> = Vec::new();
        while let Ok(first) = reported.recv() {
            add(&mut kept, first);
            thread::sleep(WRITE_PAUSE);
            while let Ok(next) = reported.try_recv() {
                add(&mut kept, next);
            }
            // The list explains a refusal; nothing depends on it.
            let _ = super::write_json(&record, &kept);
        }
        let _ = finished.send(());
    });
    Keeper { done }
}

/// Adds `refused` as the newest entry; a repeat moves to the end.
fn add(kept: &mut Vec<Refused>, refused: Refused) {
    kept.retain(|known| *known != refused);
    kept.push(refused);
    if kept.len() > KEPT {
        kept.remove(0);
    }
}
