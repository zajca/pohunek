//! `pohunek-sandbox`: the host processes of a sandboxed session.
//!
//! `run` is the supervisor the worker starts in its terminal. It never starts
//! a session's agent on the host.

// Rust guideline compliant 2026-12-22

#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;

use pohunek_sandbox::InstanceId;

const USAGE: &str = "usage: pohunek-sandbox run --state <directory> --instance <id>";

fn main() -> ExitCode {
    let mut arguments = std::env::args_os().skip(1);
    let parsed = match arguments.next() {
        Some(role) if role == "run" => parse_run(arguments),
        _ => None,
    };
    let Some((state, instance)) = parsed else {
        return fail(USAGE);
    };
    match pohunek_sandbox::firecracker::run(&state, &instance) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => fail(&error.to_string()),
    }
}

fn parse_run(mut arguments: impl Iterator<Item = OsString>) -> Option<(PathBuf, InstanceId)> {
    let (mut state, mut instance) = (None, None);
    while let Some(name) = arguments.next() {
        let value = arguments.next()?;
        if name == "--state" {
            state = Some(PathBuf::from(value));
        } else if name == "--instance" {
            instance = Some(InstanceId::new(value.into_string().ok()?).ok()?);
        } else {
            return None;
        }
    }
    Some((state?, instance?))
}

fn fail(message: &str) -> ExitCode {
    // A closed standard error leaves only the exit status to report with.
    let _ = writeln!(std::io::stderr(), "pohunek-sandbox: {message}");
    ExitCode::FAILURE
}
