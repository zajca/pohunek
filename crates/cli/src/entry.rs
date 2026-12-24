//! Process entry point: argument parsing, usage errors, and the choice
//! between running a command on the calling thread and on an async runtime.

use std::process::ExitCode;

use clap::Parser as _;

use super::{
    args_request_host, command_line_hosts, commands, completion, error, run,
    session_wait_usage_error, setup_dry_run_usage_error, usage_conflict, Cli, CliError, Commands,
    DaemonAction,
};

/// Longest wait for blocking tasks when the runtime shuts down: a write to a
/// terminal or pipe that takes no output must not keep the process alive after
/// the command finished.
const RUNTIME_SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// Runs the command line and returns the process exit code.
///
/// Completion, argument parsing, usage errors and the commands that only touch
/// local state run on the calling thread. The async runtime is built only for
/// commands that talk to a daemon.
#[must_use]
pub fn run_cli() -> ExitCode {
    completion::complete_env();

    // Parse manually (not `Cli::parse`) so a clap usage error can be rendered as a
    // structured `--json` document instead of clap's human text + hard process
    // exit. We keep the raw argv to recover the `--json` intent: parsing fails
    // before a typed `Cli` exists, so `wants_json` is unavailable on that path.
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let cli = match Cli::try_parse_from(&args) {
        Ok(cli) => cli,
        Err(err) => return error::render_clap_error(&err, error::args_request_json(&args)),
    };
    if cli.command.uses_all_hosts() && args_request_host(&args) {
        let err = usage_conflict("--host cannot be used together with --all-hosts");
        return error::render_clap_error(&err, error::args_request_json(&args));
    }
    if let Some(err) = setup_dry_run_usage_error(&cli) {
        return error::render_clap_error(&err, error::args_request_json(&args));
    }
    // Capture whether the active command requested `--json` before `run` consumes
    // `cli`, so a failure is rendered in the same mode a success would have been.
    let json = cli.command.wants_json();
    if cli.command.is_synchronous() {
        return render_outcome(run_synchronous(&cli.command), json);
    }
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("pohunek: cannot build the async runtime: {err}");
            return ExitCode::FAILURE;
        }
    };
    // Box the large entrypoint future so the top-level task stays small.
    let code = runtime.block_on(Box::pin(run_async(cli, args, json)));
    runtime.shutdown_timeout(RUNTIME_SHUTDOWN_TIMEOUT);
    code
}

fn render_outcome(outcome: Result<ExitCode, CliError>, json: bool) -> ExitCode {
    match outcome {
        Ok(code) => code,
        Err(err) => {
            error::render(&err, json);
            error::failure_exit_code(&err)
        }
    }
}

async fn run_async(cli: Cli, args: Vec<std::ffi::OsString>, json: bool) -> ExitCode {
    // Resolved before any host check, so this machine's own overlay name is
    // `local` everywhere the command looks. Only a single-shot read spends the
    // read budget here.
    let name_budget = if cli.command.uses_read_budget() {
        crate::target::NameCheckBudget::Read
    } else {
        crate::target::NameCheckBudget::Default
    };
    if let Err(err) =
        crate::target::prime_local_aliases(command_line_hosts(&cli), name_budget).await
    {
        error::render(&err, json);
        return ExitCode::FAILURE;
    }
    if let Some(err) = session_wait_usage_error(&cli) {
        return error::render_clap_error(&err, error::args_request_json(&args));
    }
    if let Commands::Session {
        action: super::SessionAction::Recovery(action),
    } = &cli.command
    {
        if let Some(message) = action.mixed_host_error(&cli.host) {
            return error::render_clap_error(
                &usage_conflict(message),
                error::args_request_json(&args),
            );
        }
    }
    // Box the large dispatch future so this entrypoint future stays small.
    // The host of a `host:session` target counts like `--host`.
    let remote = command_line_hosts(&cli)
        .into_iter()
        .find(|host| !crate::target::is_local_host(host))
        .map(str::to_owned);
    let (outcome, notes) = pohunek_client::collect_resolution_notes(Box::pin(run(cli))).await;
    let outcome = match remote {
        Some(host) => outcome.map_err(|err| error::for_host(err, &host)),
        None => outcome,
    };
    let code = render_outcome(outcome, json);
    // A host name that resolved while another overlay failed names that overlay,
    // after the command's own output.
    for note in notes {
        eprintln!("note: {note}");
    }
    code
}

/// Runs a command that never awaits. These commands ignore `--host`, so they
/// skip the overlay name check that precedes every networked command.
pub(super) fn run_synchronous(command: &Commands) -> Result<ExitCode, CliError> {
    match command {
        Commands::Completions { shell, dynamic } => {
            completion::run(*shell, *dynamic)?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::AgentSkill { json } => {
            // Purely local and host-independent: the skill bytes are embedded at
            // compile time, so the global `--host` flag is deliberately ignored
            // and nothing is resolved from disk or the network.
            commands::agent_skill::run(*json)?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Daemon {
            action:
                DaemonAction::Start {
                    detach,
                    dev_subprocess,
                },
        } => {
            // Starting the daemon is inherently local (this machine's process).
            let mode = if *dev_subprocess {
                commands::daemon::Mode::DevSubprocess
            } else {
                commands::daemon::Mode::Service
            };
            commands::daemon::start(*detach, mode)?;
            Ok(ExitCode::SUCCESS)
        }
        _ => unreachable!("`is_synchronous` admits only the commands handled above"),
    }
}
