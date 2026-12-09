//! The commands that never await run on the process's only thread: no async
//! runtime, and so no worker threads, exists while they print.
//!
//! The CLI's stdout is a pipe shrunk to one page, so a command that prints more
//! than that blocks inside its write. The test reads one byte, which proves the
//! command reached its output, and counts the process's threads while the rest
//! of the output is still queued behind the full pipe.

#![cfg(target_os = "linux")]

use std::fs;
use std::io::Read as _;
use std::process::{Command, Stdio};

/// Capacity the stdout pipe is shrunk to; the kernel rounds it up to one page.
const STDOUT_PIPE_BYTES: usize = 4096;

/// Runs `pohunek <args>` against a full stdout pipe and returns its thread
/// count at the moment it is blocked in its first large write.
fn thread_count_while_printing(args: &[&str]) -> usize {
    let (read, write) = rustix::pipe::pipe().expect("create the stdout pipe");
    rustix::pipe::fcntl_setpipe_size(&read, STDOUT_PIPE_BYTES).expect("shrink the stdout pipe");
    let capacity = rustix::pipe::fcntl_getpipe_size(&read).expect("read the pipe capacity");

    let mut child = Command::new(pohunek_test_support::bin_exe("pohunek"))
        .env_clear()
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(write))
        .spawn()
        .expect("spawn pohunek");
    let mut reader = fs::File::from(read);

    let mut first = [0_u8; 1];
    reader
        .read_exact(&mut first)
        .expect("the command prints its output");
    let threads = fs::read_dir(format!("/proc/{}/task", child.id()))
        .expect("the command still runs while its output is queued")
        .count();

    let mut rest = Vec::new();
    reader
        .read_to_end(&mut rest)
        .expect("drain the command output");
    assert!(
        rest.len() >= capacity,
        "{args:?} printed {} bytes, which does not fill the {capacity}-byte pipe, so the \
         thread count above was not taken while the command was still running",
        rest.len() + 1,
    );
    let status = child.wait().expect("wait for pohunek");
    assert!(status.success(), "pohunek {args:?} failed: {status}");
    threads
}

#[test]
fn agent_skill_runs_without_runtime_threads() {
    assert_eq!(thread_count_while_printing(&["agent-skill"]), 1);
}

#[test]
fn completions_run_without_runtime_threads() {
    assert_eq!(thread_count_while_printing(&["completions", "bash"]), 1);
}

#[test]
fn version_and_help_succeed_without_a_daemon() {
    for args in [["--version"], ["--help"]] {
        let output = Command::new(pohunek_test_support::bin_exe("pohunek"))
            .env_clear()
            .args(args)
            .output()
            .expect("spawn pohunek");
        assert!(output.status.success(), "pohunek {args:?} failed");
        assert!(
            !output.stdout.is_empty(),
            "pohunek {args:?} printed nothing"
        );
    }
}
