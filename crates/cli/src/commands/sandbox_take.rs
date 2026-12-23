//! `pohunek sandbox take`: a person at a terminal is shown what needs a
//! decision and asked once; a script gives the flags.

// Rust guideline compliant 2026-12-23

use std::process::ExitCode;

use protocol::{
    method, SandboxNames, SandboxTakeOutcome, SandboxTakeParams, SandboxTakeResult, SessionId,
};

use super::{confirm_loss, may_ask, SETUP_RESPONSE_TIMEOUT};
use crate::client::{Client, PinnedHost};
use crate::commands::plugin::sanitize;
use crate::commands::render_json;
use crate::commands::session::resolve_target_pinned;
use crate::error::CliError;
use crate::paths::Paths;
use crate::target::Target;

/// Arguments of `sandbox take`.
#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    /// The session, as `[host/]id-or-name`.
    pub(super) target: Target,
    /// The branch to create or fast-forward; default: the session's own.
    #[arg(long)]
    branch: Option<String>,
    /// Take the uncommitted and untracked files too, as one commit.
    #[arg(long)]
    uncommitted: bool,
    /// Take files that tools run by themselves.
    #[arg(long)]
    accept_auto_run_files: bool,
    /// Emit machine-readable JSON instead of human text.
    #[arg(long)]
    pub(super) json: bool,
}

pub(super) async fn run(host: &str, paths: &Paths, args: Args) -> Result<ExitCode, CliError> {
    let pinned = PinnedHost::resolve(host).await?;
    let target = resolve_target_pinned(&pinned, paths, &args.target).await?;
    // Taking in a large export and fetching it can take minutes.
    let mut client =
        Client::connect_with_request_timeout(host, paths, SETUP_RESPONSE_TIMEOUT).await?;
    let mut params = SandboxTakeParams {
        session_id: SessionId(target.session_id),
        branch: args.branch,
        uncommitted: args.uncommitted,
        accept_auto_run_files: args.accept_auto_run_files,
        preview: false,
        expected: None,
    };
    if may_ask(args.json) && !(params.uncommitted && params.accept_auto_run_files) {
        params.preview = true;
        let seen = client.call::<method::SandboxTake>(params.clone()).await?;
        params.preview = false;
        if seen.outcome == SandboxTakeOutcome::Preview {
            if !ask(&seen, &mut params) {
                eprintln!("Nothing was taken.");
                return Ok(ExitCode::FAILURE);
            }
            params.expected = seen.state;
        }
    }
    let result = client.call::<method::SandboxTake>(params).await?;
    if args.json {
        print!("{}", render_json(&result)?);
    } else {
        report(&result);
    }
    Ok(ExitCode::SUCCESS)
}

/// Asks what `params` leaves open. Returns whether the take goes on.
fn ask(seen: &SandboxTakeResult, params: &mut SandboxTakeParams) -> bool {
    for note in &seen.notes {
        eprintln!("{}", sanitize(note));
    }
    let uncommitted = seen.uncommitted.total();
    if uncommitted > 0 && !params.uncommitted {
        list("Not committed", &seen.uncommitted);
        params.uncommitted = confirm_loss(&format!(
            "{uncommitted} files are not committed; take them too? [y/N] "
        ));
    }
    let flagged = if params.uncommitted {
        &seen.auto_run_uncommitted
    } else {
        &seen.auto_run
    };
    if flagged.total() > 0 && !params.accept_auto_run_files {
        list("Tools run these files by themselves", flagged);
        params.accept_auto_run_files =
            confirm_loss("Take them? Read them with `session diff` first. [y/N] ");
        return params.accept_auto_run_files;
    }
    true
}

fn list(title: &str, names: &SandboxNames) {
    eprintln!("{title}:");
    for name in &names.names {
        eprintln!("  {}", sanitize(&name.name));
    }
    if names.omitted > 0 {
        eprintln!("  and {} more", names.omitted);
    }
}

fn report(result: &SandboxTakeResult) {
    for note in &result.notes {
        eprintln!("{}", sanitize(note));
    }
    let branch = sanitize(&result.branch);
    let commits = result.commits;
    match result.outcome {
        SandboxTakeOutcome::Created => println!("Created branch {branch} ({commits} commits)."),
        SandboxTakeOutcome::FastForwarded => {
            println!("Fast-forwarded branch {branch} ({commits} commits).");
        }
        SandboxTakeOutcome::AlreadyTaken => println!("Branch {branch} already holds the work."),
        SandboxTakeOutcome::Nothing => println!("Nothing to take."),
        SandboxTakeOutcome::Preview | SandboxTakeOutcome::Unknown => {
            println!("Branch {branch}: this client does not know the daemon's answer.");
        }
    }
    let took_them = result.tip.is_some()
        && result
            .state
            .as_ref()
            .is_some_and(|state| state.snapshot.is_some() && state.snapshot == result.tip);
    if result.uncommitted.total() > 0 && !took_them {
        println!(
            "{} uncommitted files are only in the session; `--uncommitted` takes them.",
            result.uncommitted.total()
        );
    }
}
