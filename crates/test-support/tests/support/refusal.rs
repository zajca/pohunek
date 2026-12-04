//! Process trees and the real helper for the reaper refusal tests.

#![cfg(unix)]

use std::fs::{File, OpenOptions};
use std::io::{BufRead as _, BufReader};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};

use pohunek_test_support::owner::{REAPER_HOME_ENV, REAPER_SCOPE_ENV};
use pohunek_test_support::wait::poll_until;
use pohunek_test_support::{reaper_binary, tempdir, workers};
use rustix::fs::{flock, FlockOperation};
use rustix::process::{kill_process, Pid, Signal};

/// Lifetime of a sleep child that a refused sweep must leave alive.
const SLEEPER_SECONDS: &str = "300";

/// A shell under a sweep root and the sleep it spawned.
///
/// Both are in the sweep scope: the shell by its working directory and the
/// sleep as its transitive descendant.
#[derive(Debug)]
pub(crate) struct ProcessTree {
    shell: Child,
    pids: Vec<u32>,
    starts: Vec<String>,
}

impl ProcessTree {
    /// Spawns a shell that starts a sleep child and waits for it.
    pub(crate) fn spawn(dir: &Path) -> Self {
        let mut shell = Command::new("sh")
            .arg("-c")
            .arg(format!("sleep {SLEEPER_SECONDS} & echo $!; wait"))
            .current_dir(dir)
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn the shell under the sweep root");
        let shell_pid = shell.id();
        let mut line = String::new();
        BufReader::new(shell.stdout.take().expect("piped shell stdout"))
            .read_line(&mut line)
            .expect("read the sleep child pid");
        let child_pid: u32 = line
            .trim()
            .parse()
            .expect("the sleep child pid is a number");
        let pids = vec![shell_pid, child_pid];
        let starts = pids
            .iter()
            .map(|pid| poll_until("the process tree to run", || workers::try_start_of(*pid)))
            .collect();
        Self {
            shell,
            pids,
            starts,
        }
    }

    /// Asserts that the shell and every descendant keep their start identity.
    pub(crate) fn assert_all_alive(&mut self, context: &str) {
        assert!(
            self.shell.try_wait().expect("poll the shell").is_none(),
            "{context}: the shell {} was removed",
            self.pids[0]
        );
        for (pid, start) in self.pids.iter().zip(&self.starts) {
            assert_eq!(
                workers::try_start_of(*pid).as_deref(),
                Some(start.as_str()),
                "{context}: the process {pid} lost its start identity"
            );
        }
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        for (pid, start) in self.pids.iter().zip(&self.starts) {
            // Never signal a recycled PID: only the process that still has
            // the start identity this tree spawned may be killed here.
            if workers::try_start_of(*pid).as_deref() == Some(start.as_str()) {
                if let Some(pid) = Pid::from_raw((*pid).cast_signed()) {
                    let _ = kill_process(pid, Signal::KILL);
                }
            }
        }
        let _ = self.shell.wait();
    }
}

/// Creates an owner lock at `path` and returns the open file.
pub(crate) fn create_lock(path: &Path) -> File {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .expect("create the owner lock")
}

/// Holds `lock_path`, runs the real helper on a link to it, releases the lock,
/// and returns the helper's exit status.
///
/// `home` is passed through [`REAPER_HOME_ENV`] and `scope` through
/// [`REAPER_SCOPE_ENV`]; the helper runs with an otherwise empty environment,
/// so those are the only variables it receives. A `scope` restricts the sweep
/// to the processes the test started, so a regression that lets the sweep run
/// cannot signal an unrelated process under the shared temporary directory.
pub(crate) fn reaped_status(
    lock_path: &Path,
    home: Option<&Path>,
    scope: Option<&Path>,
) -> ExitStatus {
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .open(lock_path)
        .expect("open the owner lock");
    flock(&lock, FlockOperation::LockExclusive).expect("take the owner lock");
    // The helper's argument is a link to the lock outside the root, so tests
    // never attribute the helper itself to the root it reaps.
    let link_dir = tempdir().expect("link directory");
    let link = link_dir.path().join("reaper-link");
    std::os::unix::fs::symlink(lock_path, &link).expect("link to the owner lock");

    let mut command = Command::new(reaper_binary());
    command
        .arg(&link)
        .env_clear()
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(home) = home {
        command.env(REAPER_HOME_ENV, home);
    }
    if let Some(scope) = scope {
        command.env(REAPER_SCOPE_ENV, scope);
    }
    let mut reaper = command.spawn().expect("spawn the reaper helper");
    // Releasing the owner lock is the readiness signal the helper waits on.
    drop(lock);

    poll_until("the reaper helper to exit", || {
        reaper.try_wait().expect("poll the reaper")
    })
}
