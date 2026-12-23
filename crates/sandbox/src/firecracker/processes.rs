//! Processes told apart by the time they started, which a reused number is
//! not, and the record of a machine's monitor.
//!
//! An exiting process closes its files before the rest of its process namespace
//! is ended, so a jail's lock can be free while the monitor inside still runs.
//! The record names the monitor's processes, and they are waited for as well.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// The record of the monitor's processes, in the instance directory.
const RECORD: &str = "monitor.json";
/// Pause between two looks at the processes.
const POLL: Duration = Duration::from_millis(5);

/// Names the running boot; process numbers and start times repeat across boots.
const BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";

/// The processes of a monitor and the boot they belong to.
#[derive(Debug, Serialize, Deserialize)]
struct Record {
    boot: String,
    processes: Vec<Identity>,
}

/// One process, named so that another one with its number is not it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Identity {
    pub(super) pid: u32,
    /// When it started, in clock ticks since the boot.
    pub(super) start: u64,
}

struct Status {
    state: char,
    parent: u32,
    threads: u32,
    start: u64,
}

/// What `/proc` says of `pid`, or `None` when there is no such process. A
/// status that cannot be read says nothing about the process, so it is an error.
fn status(pid: u32) -> io::Result<Option<Status>> {
    let text = match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(text) => text,
        // A process that ends between the open and the read is "no such
        // process" rather than "not found".
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                || error.raw_os_error() == Some(rustix::io::Errno::SRCH.raw_os_error()) =>
        {
            return Ok(None)
        }
        Err(error) => return Err(error),
    };
    parse(&text)
        .map(Some)
        .ok_or_else(|| io::Error::other("a process status is not understood"))
}

fn parse(text: &str) -> Option<Status> {
    // The name in parentheses may hold anything; the fields follow the last one.
    let fields: Vec<&str> = text.rsplit_once(')')?.1.split_whitespace().collect();
    Some(Status {
        state: fields.first()?.chars().next()?,
        parent: fields.get(1)?.parse().ok()?,
        threads: fields.get(17)?.parse().ok()?,
        start: fields.get(19)?.parse().ok()?,
    })
}

impl Identity {
    /// The process that has `pid` now.
    pub(super) fn of(pid: u32) -> Option<Self> {
        status(pid).ok().flatten().map(|status| Self {
            pid,
            start: status.start,
        })
    }

    /// Whether this very process has not finished ending.
    ///
    /// The state is the first thread's: it can be a zombie while others still
    /// run and share the files. A zombie with no other thread holds no memory
    /// and no file.
    pub(super) fn runs(self) -> io::Result<bool> {
        Ok(status(self.pid)?.is_some_and(|status| {
            status.start == self.start
                && !(matches!(status.state, 'Z' | 'X') && status.threads <= 1)
        }))
    }
}

/// `root` and every process below it.
fn tree(root: u32) -> io::Result<Vec<Identity>> {
    let mut children: BTreeMap<u32, Vec<Identity>> = BTreeMap::new();
    let mut found = Vec::new();
    for entry in fs::read_dir("/proc")? {
        let Some(pid) = entry?
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        else {
            continue;
        };
        // Another user's process may be unreadable; none of the tree is, and
        // `record` requires its root.
        let Ok(Some(status)) = status(pid) else {
            continue;
        };
        let identity = Identity {
            pid,
            start: status.start,
        };
        if pid == root {
            found.push(identity);
        }
        children.entry(status.parent).or_default().push(identity);
    }
    let mut next = 0;
    while let Some(parent) = found.get(next).map(|identity| identity.pid) {
        found.extend(children.remove(&parent).unwrap_or_default());
        next += 1;
    }
    Ok(found)
}

/// Records the processes of the monitor whose jail is `jail`. Called while the
/// guest waits at the gate, so before it may write a disk.
pub(super) fn record(directory: &Path, jail: u32) -> io::Result<()> {
    let processes = tree(jail)?;
    // A record without the jail's own process would count a running machine as
    // ended.
    if !processes.iter().any(|process| process.pid == jail) {
        return Err(io::Error::other("the monitor's jail is not running"));
    }
    let record = serde_json::to_vec(&Record {
        boot: fs::read_to_string(BOOT_ID)?.trim().to_owned(),
        processes,
    })?;
    super::write_private(&directory.join(RECORD), &record)
}

/// Waits for the recorded processes to end, and returns whether they did.
pub(super) fn wait(directory: &Path, patience: Duration) -> io::Result<bool> {
    let recorded: Record = match fs::read(directory.join(RECORD)) {
        Ok(text) => serde_json::from_slice(&text)?,
        // No guest of this instance was let on.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
    };
    // Nothing of an earlier boot runs.
    if recorded.boot != fs::read_to_string(BOOT_ID)?.trim() {
        return Ok(true);
    }
    let deadline = Instant::now() + patience;
    loop {
        let mut running = false;
        for process in &recorded.processes {
            running |= process.runs()?;
        }
        if !running {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        thread::sleep(POLL);
    }
}
