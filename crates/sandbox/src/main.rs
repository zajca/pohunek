//! `pohunek-sandbox`: the host processes of a sandboxed session.
//!
//! `relay` is its jailed reader of the guest.
//! `host` answers one request of the daemon about this host.
//! `run` is the supervisor the worker starts in its terminal. It never starts
//! a session's agent on the host. The arguments after `--` and the supervisor's
//! own environment are what the guest runs, so neither is written anywhere.

// Rust guideline compliant 2026-12-22

#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use pohunek_sandbox::control::Program;
use pohunek_sandbox::firecracker::Session;
use pohunek_sandbox::InstanceId;

const USAGE: &str =
    "usage: pohunek-sandbox run --state <directory> --instance <id> --stop-grace-ms <ms> \
     [--hook-socket <path>] [--confirm <path>] --cwd <directory> -- <program>...";

fn main() -> ExitCode {
    pohunek_sandbox::retain_build_markers();
    let mut arguments = std::env::args_os().skip(1);
    let parsed = match arguments.next() {
        Some(role) if role == "run" => parse_run(arguments),
        Some(role) if role == "relay" => return relay(arguments),
        Some(role) if role == "host" => return host(),
        // The inside of the import jail.
        Some(role) if role == "import" => return import(arguments),
        // The installer checks each program it copies by this answer.
        Some(role) if role == "--version" => return version(),
        Some(role) if role == "egress" => return egress(arguments),
        // The jailed login HTTP proxy role; its config arrives on stdin.
        #[cfg(feature = "roles")]
        Some(role) if role == "login" => return login(),
        // Lets the provider see that this program starts in a jail that holds
        // nothing else.
        Some(role) if role == "check" => return ExitCode::SUCCESS,
        _ => None,
    };
    let Some((state, instance, session)) = parsed else {
        return fail(USAGE);
    };
    match pohunek_sandbox::firecracker::run(&state, &instance, session) {
        Ok(status) => ExitCode::from(status),
        Err(error) => fail(&error.to_string()),
    }
}

fn import(mut arguments: impl Iterator<Item = OsString>) -> ExitCode {
    let (mut base, mut known, mut git, mut limits) = (None, Vec::new(), None, None);
    while let Some(name) = arguments.next() {
        let Some(value) = arguments.next().and_then(|value| value.into_string().ok()) else {
            return fail(USAGE);
        };
        if name == "--base" {
            base = Some(value);
        } else if name == "--known" {
            known.push(value);
        } else if name == "--git" {
            git = Some(PathBuf::from(value));
        } else if name == "--limits" {
            limits = serde_json::from_str(&value).ok();
        } else {
            return fail(USAGE);
        }
    }
    let (Some(base), Some(git), Some(limits)) = (base, git, limits) else {
        return fail(USAGE);
    };
    let task = pohunek_sandbox::import::worker::Task {
        base,
        known,
        git,
        limits,
    };
    match pohunek_sandbox::import::worker::run(&task) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => fail(&error.to_string()),
    }
}

fn version() -> ExitCode {
    let version = env!("CARGO_PKG_VERSION");
    match writeln!(std::io::stdout(), "pohunek-sandbox {version}") {
        Ok(()) => ExitCode::SUCCESS,
        Err(_closed) => ExitCode::FAILURE,
    }
}

fn host() -> ExitCode {
    match pohunek_sandbox::host_command::serve(std::io::stdin().lock(), std::io::stdout().lock()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => fail(&error.to_string()),
    }
}

fn relay(mut arguments: impl Iterator<Item = OsString>) -> ExitCode {
    let hook_socket = match (arguments.next(), arguments.next()) {
        (None, _) => None,
        (Some(name), Some(path)) if name == "--hook-socket" => Some(PathBuf::from(path)),
        _ => return fail(USAGE),
    };
    match pohunek_sandbox::relay::serve(hook_socket) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => fail(&error.to_string()),
    }
}

fn egress(mut arguments: impl Iterator<Item = OsString>) -> ExitCode {
    let policy = match (arguments.next(), arguments.next()) {
        (Some(name), Some(policy)) if name == "--policy" => policy
            .to_str()
            .and_then(|policy| serde_json::from_str(policy).ok()),
        _ => None,
    };
    let Some(policy) = policy else {
        return fail(USAGE);
    };
    match pohunek_sandbox::egress::serve(&policy) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => fail(&error.to_string()),
    }
}

#[cfg(feature = "roles")]
fn login() -> ExitCode {
    match pohunek_sandbox::login::serve::serve_role() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => fail(&error.to_string()),
    }
}

fn parse_run(
    mut arguments: impl Iterator<Item = OsString>,
) -> Option<(PathBuf, InstanceId, Session)> {
    let text = |value: OsString| value.into_string().ok();
    let (mut state, mut instance, mut cwd) = (None, None, None);
    let (mut hook_socket, mut stop_grace, mut confirm) = (None, None, None);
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
        } else if name == "--hook-socket" {
            hook_socket = Some(PathBuf::from(value));
        } else if name == "--confirm" {
            confirm = Some(PathBuf::from(value));
        } else if name == "--stop-grace-ms" {
            stop_grace = Some(Duration::from_millis(text(value)?.parse().ok()?));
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
    let session = Session {
        program,
        hook_socket,
        stop_grace: stop_grace?,
        confirm,
    };
    Some((state?, instance?, session))
}

fn fail(message: &str) -> ExitCode {
    // A closed standard error leaves only the exit status to report with.
    let _ = writeln!(std::io::stderr(), "pohunek-sandbox: {message}");
    ExitCode::FAILURE
}
