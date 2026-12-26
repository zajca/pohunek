//! `pohunek sandbox take`: a person at a terminal is shown what needs a
//! decision and asked once; a script gives the flags.

// Rust guideline compliant 2026-12-23

use std::process::ExitCode;

use pohunek_client::ClientError;
use protocol::{
    method, ProtocolError, SandboxNames, SandboxTakeOutcome, SandboxTakeParams, SandboxTakeResult,
    SandboxTakeState, SessionId, SANDBOX_IMPORT_REFUSED_CODE, SANDBOX_TAKE_NEEDS_CONFIRMATION_CODE,
    SANDBOX_WORK_NOT_TAKEN_CODE,
};

use super::{confirm_loss, may_ask, named_from};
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
    /// Take only if the session's work and the branch are still these, as a
    /// refusal prints them.
    #[arg(long, value_name = "COMMIT:SNAPSHOT:BRANCH_AT", value_parser = seen_state)]
    expect: Option<SandboxTakeState>,
    /// Emit machine-readable JSON instead of human text.
    #[arg(long)]
    pub(super) json: bool,
}

pub(super) async fn run(host: &str, paths: &Paths, args: Args) -> Result<ExitCode, CliError> {
    let pinned = PinnedHost::resolve(host).await?;
    let target = resolve_target_pinned(&pinned, paths, &args.target).await?;
    let mut client = Client::connect_pinned(&pinned, paths).await?;
    let mut params = SandboxTakeParams {
        session_id: SessionId(target.session_id),
        branch: args.branch,
        uncommitted: args.uncommitted,
        accept_auto_run_files: args.accept_auto_run_files,
        preview: false,
        expected: args.expect,
    };
    if may_ask(args.json) && !(params.uncommitted && params.accept_auto_run_files) {
        params.preview = true;
        let seen = client
            .call::<method::SandboxTake>(params.clone())
            .await
            .map_err(|error| on_host(error, host, &params.session_id.0))?;
        params.preview = false;
        if seen.outcome == SandboxTakeOutcome::Preview {
            let named = named_from(host, &params.session_id.0);
            if !ask(&seen, &mut params, &named) {
                eprintln!("Nothing was taken.");
                return Ok(ExitCode::FAILURE);
            }
            // What the owner named stays what the take is held to.
            params.expected = params.expected.or(seen.state);
        }
    }
    let result = client
        .call::<method::SandboxTake>(params.clone())
        .await
        .map_err(|error| on_host(error, host, &params.session_id.0))?;
    if args.json {
        print!("{}", render_json(&result)?);
    } else {
        report(&result);
    }
    Ok(ExitCode::SUCCESS)
}

/// The state `--expect` names: the commit, the snapshot and where the branch
/// stood, the last two empty when there is none.
fn seen_state(text: &str) -> Result<SandboxTakeState, String> {
    let is_id =
        |id: &str| matches!(id.len(), 40 | 64) && id.bytes().all(|byte| byte.is_ascii_hexdigit());
    let parts: Vec<&str> = text.split(':').collect();
    let [commit, snapshot, branch_at] = parts.as_slice() else {
        return Err("give it as a refusal prints it".to_owned());
    };
    if !is_id(commit)
        || [snapshot, branch_at]
            .iter()
            .any(|id| !id.is_empty() && !is_id(id))
    {
        return Err("give it as a refusal prints it".to_owned());
    }
    let optional = |id: &str| (!id.is_empty()).then(|| id.to_owned());
    Ok(SandboxTakeState {
        commit: (*commit).to_owned(),
        snapshot: optional(snapshot),
        branch_at: optional(branch_at),
    })
}

/// A refusal of the daemon with the commands of its remedy naming the session
/// as the owner reaches it from here.
pub(crate) fn on_host(mut error: CliError, host: &str, id: &str) -> CliError {
    // A remote daemon's refusal is another variant than the local one.
    if let CliError::Protocol(refusal)
    | CliError::Client(ClientError::RemoteProtocol {
        source: refusal, ..
    }) = &mut error
    {
        remote_commands(refusal, host, id);
    }
    error
}

fn remote_commands(refusal: &mut ProtocolError, host: &str, id: &str) {
    let named = [
        SANDBOX_TAKE_NEEDS_CONFIRMATION_CODE,
        SANDBOX_IMPORT_REFUSED_CODE,
        SANDBOX_WORK_NOT_TAKEN_CODE,
    ];
    if crate::target::is_local_host(host) || !named.contains(&refusal.code.as_str()) {
        return;
    }
    if let Some(remedy) = &mut refusal.recover {
        for command in [
            "session diff",
            "sandbox take",
            "session resume",
            "session stop",
            "session rm --discard-work",
        ] {
            *remedy = remedy.replace(
                &format!("pohunek {command} {id}"),
                &format!("pohunek {command} {host}/{id}"),
            );
        }
    }
}

/// Asks what `params` leaves open. Returns whether the take goes on.
fn ask(seen: &SandboxTakeResult, params: &mut SandboxTakeParams, named: &str) -> bool {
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
        let parts = if params.uncommitted {
            "both parts"
        } else {
            "\"Committed changes\""
        };
        params.accept_auto_run_files = confirm_loss(&format!(
            "Take them? Read them under {parts} of `pohunek session diff {named}` first. [y/N] "
        ));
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
        SandboxTakeOutcome::Replaced => {
            println!("Replaced branch {branch} ({commits} commits).");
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
    let accepted = if took_them {
        &result.auto_run_uncommitted
    } else {
        &result.auto_run
    };
    let written = matches!(
        result.outcome,
        SandboxTakeOutcome::Created
            | SandboxTakeOutcome::FastForwarded
            | SandboxTakeOutcome::Replaced
    );
    if written && accepted.total() > 0 {
        list(
            "It holds these files that tools run by themselves",
            accepted,
        );
    }
    if result.uncommitted.total() > 0 && !took_them {
        println!(
            "{} uncommitted files are only in the session; `--uncommitted` takes them.",
            result.uncommitted.total()
        );
    }
}
