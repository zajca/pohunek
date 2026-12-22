//! `pohunek-sandbox`: the host processes of a sandboxed session.
//!
//! `run` is the supervisor the worker starts in its terminal. It never starts
//! a session's agent on the host. The arguments after `--` and the supervisor's
//! own environment are what the guest runs, so neither is written anywhere.

// Rust guideline compliant 2026-12-22

#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;

use pohunek_sandbox::control::Program;
use pohunek_sandbox::InstanceId;

const USAGE: &str =
    "usage: pohunek-sandbox run --state <directory> --instance <id> --cwd <directory> -- <program>...";

fn main() -> ExitCode {
    let mut arguments = std::env::args_os().skip(1);
    let parsed = match arguments.next() {
        Some(role) if role == "run" => parse_run(arguments),
        _ => None,
    };
    let Some((state, instance, program)) = parsed else {
        return fail(USAGE);
    };
    match pohunek_sandbox::firecracker::run(&state, &instance, program) {
        Ok(status) => ExitCode::from(status),
        Err(error) => fail(&error.to_string()),
    }
}

fn parse_run(
    mut arguments: impl Iterator<Item = OsString>,
) -> Option<(PathBuf, InstanceId, Program)> {
    let text = |value: OsString| value.into_string().ok();
    let (mut state, mut instance, mut cwd) = (None, None, None);
    loop {
        let name = arguments.next()?;
        if name == "--" {
            break;
        }
        let value = arguments.next()?;
        if name == "--state" {
            state = Some(PathBuf::from(value));
        } else if name == "--instance" {
            instance = Some(InstanceId::new(text(value)?).ok()?);
        } else if name == "--cwd" {
            cwd = Some(text(value)?);
        } else {
            return None;
        }
    }
    let argv = arguments.map(text).collect::<Option<Vec<_>>>()?;
    let env = std::env::vars_os()
        .map(|(name, value)| Some((text(name)?, text(value)?)))
        .collect::<Option<Vec<_>>>()?;
    let program = Program {
        argv,
        env,
        cwd: cwd?,
    };
    Some((state?, instance?, program))
}

fn fail(message: &str) -> ExitCode {
    // A closed standard error leaves only the exit status to report with.
    let _ = writeln!(std::io::stderr(), "pohunek-sandbox: {message}");
    ExitCode::FAILURE
}
