//! Asking the programs of the tool disks whether they start.
//!
//! A program of a tool disk is a file in one of the directories the disk
//! carries for the program's search path. The probe starts each of them with
//! `--version` and watches what the loader says. Only a program the loader
//! refused is a failure: a program that ran and refused to answer started, and
//! so did one that took longer than [`PROBE_TIMEOUT`]. What the probe reports
//! is therefore narrow on purpose: a program that is not executable, whose
//! interpreter or shared library is missing, or that was built against
//! another C library.
//!
//! The probe runs where the programs are, in the guest, on the disks of the
//! machine it booted. The host asks for it over the control port and learns
//! what did not start.

// Rust guideline compliant 2026-12-29

use std::fs;
use std::io::{self, Read as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use nix::sys::signal::{killpg, Signal};
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};

use crate::tools::ToolFolders;

/// Longest a program's `--version` may take before it is killed. A program
/// that takes longer has started: it is the loader that refuses a program,
/// not a program that is slow.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Longest the whole probe may take. Every program has its own bound; this
/// one ends a probe of very many programs, so the answer comes in time.
pub const PROBE_DEADLINE: Duration = Duration::from_secs(300);

/// Longest message of the probe: the failures of every program of the tool
/// disks, with what the loader said of each.
pub const MAX_PROBE_MESSAGE_BYTES: usize = 256 * 1024;

/// Most bytes of a program's error output that are read. The loader says what
/// is missing in its first words.
const MAX_STDERR_BYTES: usize = 8 * 1024;

/// Pause between two looks for a program's end.
const POLL: Duration = Duration::from_millis(5);

/// Longest the error output of a program that ended may still be waited for.
/// A program that leaves a child behind holding the pipe open would otherwise
/// hold the probe until that child ends, which may be never.
const STDERR_GRACE: Duration = Duration::from_secs(1);

/// The number of `ENOEXEC` on Linux and macOS: the file is not a program of
/// this machine.
const ENOEXEC: i32 = 8;

/// The number of `ETXTBSY` on Linux and macOS: the file is being written, so
/// the program cannot be started now and is not broken.
const ETXTBSY: i32 = 26;

/// A program of a tool disk that did not start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolProbeFailure {
    /// The tool disk the program is on, named by its image.
    pub tool: String,
    /// The program that did not start.
    pub program: String,
    /// Why it did not start, in words.
    pub reason: String,
    /// The shared library it lacks, or the C library version it was built
    /// for, when the loader named one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library: Option<String>,
}

/// One tool disk the guest probes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolProbeDisk {
    /// The name of the disk, as the host names it.
    pub tool: String,
    /// What the guest mounts from it.
    pub folders: ToolFolders,
}

/// The probe reached its overall deadline before every program was checked.
///
/// Callers must not cache [`Self::failed`] as a complete probe result, since
/// programs from [`Self::program`] onward were not probed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the tool probe reached its deadline before probing {program}")]
pub struct ProbeIncomplete {
    /// The tool disk holding [`Self::program`].
    pub tool: String,
    /// The first program that could not be probed before the deadline.
    pub program: String,
    /// Failures found before the deadline expired.
    pub failed: Vec<ToolProbeFailure>,
}

/// The programs of the folders of `disks` that do not start.
///
/// The programs are started where the folders are, so the loader of the
/// machine that holds the disks decides what starts.
///
/// # Errors
///
/// Returns [`ProbeIncomplete`] when [`PROBE_DEADLINE`] expires before every
/// program has been probed.
pub fn probe_folders(disks: &[ToolProbeDisk]) -> Result<Vec<ToolProbeFailure>, ProbeIncomplete> {
    probe_folders_within(disks, PROBE_DEADLINE)
}

/// The programs of the folders of `disks` that do not start, bounded by
/// `timeout` across the whole probe.
///
/// # Errors
///
/// Returns [`ProbeIncomplete`] when `timeout` expires before every program has
/// been probed, so callers never treat an incomplete run as clean.
pub fn probe_folders_within(
    disks: &[ToolProbeDisk],
    timeout: Duration,
) -> Result<Vec<ToolProbeFailure>, ProbeIncomplete> {
    let mut failed = Vec::new();
    let deadline = Instant::now() + timeout;
    for disk in disks {
        for directory in &disk.folders.bins {
            for program in programs(Path::new(directory)) {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(ProbeIncomplete {
                        tool: disk.tool.clone(),
                        program: program.to_string_lossy().into_owned(),
                        failed,
                    });
                }
                let truncated = remaining < PROBE_TIMEOUT;
                match probe_program(&disk.tool, &program, PROBE_TIMEOUT.min(remaining)) {
                    Some(failure) => failed.push(failure),
                    None if truncated && Instant::now() >= deadline => {
                        return Err(ProbeIncomplete {
                            tool: disk.tool.clone(),
                            program: program.to_string_lossy().into_owned(),
                            failed,
                        });
                    }
                    None => {}
                }
            }
        }
    }
    Ok(failed)
}

/// The files of `directory`, which are the programs of a tool folder.
///
/// Every file counts, and not only the ones that may be run: a file that is
/// not executable is a program the owner cannot run, and the probe says so.
#[must_use]
pub fn programs(directory: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir(directory) else {
        return found;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        // A link is followed: what it leads to is the program.
        match fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() => found.push(path),
            Ok(_not_a_file) => {}
            // A link that leads nowhere is a program the owner cannot run, and
            // is named as missing rather than passed over.
            Err(_missing) if entry.file_type().is_ok_and(|kind| kind.is_symlink()) => {
                found.push(path);
            }
            Err(_missing) => {}
        }
    }
    found.sort();
    found
}

/// Starts `program` with `--version` and tells whether it failed to start.
///
/// `None` means that the program started: it answered, it refused to answer,
/// or it took longer than `timeout` and was killed. Only a program the loader
/// refused is a failure.
#[must_use]
pub fn probe_program(tool: &str, program: &Path, timeout: Duration) -> Option<ToolProbeFailure> {
    let name = program.to_string_lossy().into_owned();
    let mut command = Command::new(program);
    command
        .arg("--version")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    // A program of its own group, so that everything it starts is killed with
    // it: a child of it may hold the error output open after it ended.
    let _group = command.process_group(0);
    let mut child = match command.spawn() {
        Ok(child) => child,
        // A file that is being written is not a broken program.
        Err(error) if error.raw_os_error() == Some(ETXTBSY) => return None,
        Err(error) => return Some(spawn_failure(tool, &name, &error)),
    };
    let said = child.stderr.take().map(|mut pipe| {
        let (sender, receiver) = mpsc::channel();
        let _reader = thread::spawn(move || {
            let mut text = String::new();
            let mut buffer = [0; 1024];
            let mut taken = 0;
            while taken < MAX_STDERR_BYTES {
                match pipe.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        taken += read;
                        text.push_str(&String::from_utf8_lossy(&buffer[..read]));
                    }
                }
            }
            let _sent = sender.send(text);
        });
        receiver
    });
    let deadline = Instant::now() + timeout;
    let ended = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(_error) => break None,
        }
        if Instant::now() >= deadline {
            // It started and took too long: it is not a failure of the loader.
            kill_group(&mut child);
            let _wait = child.wait();
            break None;
        }
        thread::sleep(POLL);
    };
    let text = match said.map(|receiver| receiver.recv_timeout(STDERR_GRACE)) {
        Some(Ok(text)) => text,
        // What a program said is not worth waiting for past its own end.
        Some(Err(_stalled)) => {
            kill_group(&mut child);
            let _wait = child.wait();
            String::new()
        }
        None => String::new(),
    };
    // Only a non-zero exit status can be a loader refusal: a program that
    // exited 0 or was killed by a signal started. Exit 127 is not required yet
    // because daemon VM tests still simulate a missing shared library with a
    // script exiting 1 (#2956).
    ended
        .filter(|status| !status.success() && status.code().is_some())
        .and_then(|_status| loader_failure(tool, &name, &text))
}

/// Kills a program and everything it started.
fn kill_group(child: &mut Child) {
    // The program started in a group of its own, which carries its number.
    if let Ok(group) = i32::try_from(child.id()).map(Pid::from_raw) {
        let _killed = killpg(group, Signal::SIGKILL);
    }
    let _kill = child.kill();
}

/// Why the program could not be started at all.
fn spawn_failure(tool: &str, program: &str, error: &io::Error) -> ToolProbeFailure {
    let reason = match error.kind() {
        io::ErrorKind::PermissionDenied => "the program is not executable".to_owned(),
        io::ErrorKind::NotFound => {
            if Path::new(program).exists() {
                "the interpreter of the program is missing".to_owned()
            } else {
                "the program is missing".to_owned()
            }
        }
        _ if error.raw_os_error() == Some(ENOEXEC) => {
            "the program is not a program of this machine".to_owned()
        }
        _ => format!("the program did not start: {error}"),
    };
    ToolProbeFailure {
        tool: tool.to_owned(),
        program: program.to_owned(),
        reason,
        library: None,
    }
}

/// What the loader said about the program, when it refused to load it.
fn loader_failure(tool: &str, program: &str, said: &str) -> Option<ToolProbeFailure> {
    for line in said.lines() {
        if let Some(failure) = line_failure(tool, program, line) {
            return Some(failure);
        }
    }
    None
}

/// The failure one line of the loader's words names, if it names one.
fn line_failure(tool: &str, program: &str, line: &str) -> Option<ToolProbeFailure> {
    let text = line.trim();
    if text.is_empty() {
        return None;
    }
    // The library the loader could not open, with the name it gives.
    for marker in [
        "error while loading shared libraries:",
        "Error loading shared library",
    ] {
        if let Some(name) = after(text, marker) {
            return Some(failure(
                tool,
                program,
                format!("the shared library {name} is missing"),
                Some(name.to_owned()),
            ));
        }
    }
    // The library a program could not be moved to, which names it as well.
    if text.contains("Error relocating") {
        let name = library(text);
        let reason = match &name {
            Some(name) => format!("the shared library {name} is missing"),
            None => "a shared library is missing".to_owned(),
        };
        return Some(failure(tool, program, reason, name));
    }
    // The name of a library the loader names before it says it is missing.
    if text.contains("cannot open shared object file") {
        let name = library(text)?;
        return Some(failure(
            tool,
            program,
            format!("the shared library {name} is missing"),
            Some(name),
        ));
    }
    // A symbol the program cannot bind, which names its library.
    for marker in ["undefined symbol:", "symbol not found:"] {
        if let Some(symbol) = after(text, marker) {
            return Some(failure(
                tool,
                program,
                format!("the symbol {symbol} is missing"),
                Some(symbol.to_owned()),
            ));
        }
    }
    // The C library the program was built against, and the version it wants.
    if let Some(version) = glibc(text) {
        return Some(failure(
            tool,
            program,
            format!("the C library version {version} is missing"),
            Some(version),
        ));
    }
    None
}

/// The failure of a program the loader refused.
fn failure(tool: &str, program: &str, reason: String, library: Option<String>) -> ToolProbeFailure {
    ToolProbeFailure {
        tool: tool.to_owned(),
        program: program.to_owned(),
        reason,
        library,
    }
}

/// The name after `marker`, up to the next colon.
fn after<'a>(text: &'a str, marker: &str) -> Option<&'a str> {
    let rest = text.split_once(marker)?.1.trim();
    let name = rest.split(':').next().unwrap_or(rest).trim();
    (!name.is_empty()).then_some(name)
}

/// The shared library the line names, as `libfoo.so.1`.
fn library(text: &str) -> Option<String> {
    text.split(':')
        .map(str::trim)
        .find(|part| part.contains(".so"))
        .map(str::to_owned)
}

/// The C library version the line names in glibc's
/// ``version `GLIBC_2.34' not found`` format.
fn glibc(text: &str) -> Option<String> {
    let rest = text.split_once("version `GLIBC_")?.1;
    let suffix: String = rest
        .chars()
        .take_while(|character| {
            character.is_ascii_alphanumeric() || *character == '.' || *character == '_'
        })
        .collect();
    if suffix.is_empty() || !rest[suffix.len()..].starts_with("' not found") {
        return None;
    }
    Some(format!("GLIBC_{suffix}"))
}
