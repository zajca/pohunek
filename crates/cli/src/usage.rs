//! The usage errors clap cannot express by itself.

// Rust guideline compliant 2026-12-23

use crate::target::{effective_host, target_host, Target, LOCAL_HOST};
use crate::{
    commands, Cli, Commands, HostAction, HostCommandAction, HostGovernanceAction,
    IntegrationAction, SessionAction, LEGACY_WAIT_SINGLE_TARGET,
};

/// Rejects the `session wait` target lists clap cannot express, before any
/// request: several targets in legacy mode, and targets on different hosts.
///
/// A turn wait is one daemon request, so all of its targets must resolve to
/// the same effective host; waiting across hosts is a client-side concern.
pub(crate) fn session_wait_usage_error(cli: &Cli) -> Option<clap::Error> {
    let Commands::Session {
        action: SessionAction::Wait {
            target, timeout_ms, ..
        },
    } = &cli.command
    else {
        return None;
    };
    if timeout_ms.is_some() && target.len() > 1 {
        return Some(usage_conflict(LEGACY_WAIT_SINGLE_TARGET));
    }
    let host_of = |entry: &Target| {
        let host = effective_host(&cli.host, Some(entry));
        if crate::target::is_local_host(&host) {
            LOCAL_HOST.to_owned()
        } else {
            host
        }
    };
    let first = target.first().map(host_of)?;
    let other = target.iter().map(host_of).find(|host| *host != first)?;
    Some(usage_conflict(format!(
        "`session wait` targets must all be on one host, got `{first}` and `{other}`; \
         run one wait per host"
    )))
}

/// `--dry-run` and a `--hooks` selection other than `all` apply to bare `pohunek setup` only. A subcommand
/// writes its own files, so the flags never ride along unnoticed: the pair is
/// refused.
pub(crate) fn setup_dry_run_usage_error(cli: &Cli) -> Option<clap::Error> {
    match &cli.command {
        Commands::Setup {
            action: Some(_),
            dry_run: true,
            ..
        } => Some(usage_conflict(
            "--dry-run previews bare `pohunek setup` only and cannot be used with a setup subcommand",
        )),
        Commands::Setup {
            action: Some(_),
            hooks,
            ..
        } if *hooks != commands::setup_hooks::HookSelection::All => Some(usage_conflict(
            "--hooks selects the hooks of bare `pohunek setup` only and cannot be used with a setup subcommand",
        )),
        Commands::Setup {
            action: Some(_),
            index_url: Some(_),
            ..
        } => Some(usage_conflict(
            "--index-url selects the index of bare `pohunek setup` only and cannot be used with a setup subcommand",
        )),
        _ => None,
    }
}

/// A usage error for arguments that conflict, rendered like clap's own.
///
/// A raw clap message is printed verbatim, so the newline that ends clap's own
/// messages is part of it; the JSON form trims it.
pub(crate) fn usage_conflict(message: impl std::fmt::Display) -> clap::Error {
    clap::Error::raw(
        clap::error::ErrorKind::ArgumentConflict,
        format!("{message}\n"),
    )
}

pub(crate) fn args_request_host(args: &[std::ffi::OsString]) -> bool {
    let host_flag = std::ffi::OsStr::new("--host");
    let end_of_opts = std::ffi::OsStr::new("--");
    args.iter()
        .skip(1)
        .take_while(|arg| arg.as_os_str() != end_of_opts)
        .any(|arg| arg.as_os_str() == host_flag || arg.to_string_lossy().starts_with("--host="))
}

/// Every host the parsed command will select: the effective host of each
/// target, a positional host, or the global `--host` flag where the command
/// reads it. A flag that the command ignores, or that each explicit target
/// host overrides, contributes nothing.
pub(crate) fn command_line_hosts(cli: &Cli) -> Vec<&str> {
    let global = cli.host.as_str();
    match &cli.command {
        Commands::Bridge
        | Commands::Completions { .. }
        | Commands::AgentSkill { .. }
        | Commands::Doctor { .. }
        | Commands::Daemon { .. }
        | Commands::Service { .. }
        | Commands::Setup { .. }
        | Commands::Prompt { .. }
        | Commands::Integration {
            action:
                IntegrationAction::Install { .. }
                | IntegrationAction::Update { .. }
                | IntegrationAction::Uninstall { .. }
                | IntegrationAction::Status {
                    agent: Some(commands::integration::HookAgentArg::Hermes),
                    ..
                }
                | IntegrationAction::Doctor {
                    agent: Some(commands::integration::HookAgentArg::Hermes),
                    ..
                },
        }
        | Commands::Host {
            action: HostAction::Discover { .. } | HostAction::List { .. },
        } => Vec::new(),
        Commands::Host {
            action:
                HostAction::Inspect { host, .. }
                | HostAction::Governance {
                    action: HostGovernanceAction::Inspect { host, .. },
                }
                | HostAction::Command {
                    action: HostCommandAction::Run { host, .. },
                },
        } => vec![host.as_str()],
        Commands::Attach { target, .. } => vec![target_host(target, global)],
        Commands::Session { action } => session_action_hosts(action, global),
        Commands::Plugin { .. }
        | Commands::Sandbox { .. }
        | Commands::Health { .. }
        | Commands::Status { .. }
        | Commands::Subscribe { .. }
        | Commands::Integration { .. }
        | Commands::Notifications { .. }
        | Commands::Project { .. }
        | Commands::Assistant { .. }
        | Commands::Move { .. } => vec![global],
    }
}

/// The hosts one `session` subcommand selects: each target's effective host,
/// or the global `--host` for a subcommand without targets.
fn session_action_hosts<'a>(action: &'a SessionAction, global: &'a str) -> Vec<&'a str> {
    match action {
        SessionAction::Inspect { target, .. }
        | SessionAction::Stop { target, .. }
        | SessionAction::Rm { target, .. }
        | SessionAction::Input { target, .. }
        | SessionAction::Screen { target, .. }
        | SessionAction::Detection { target, .. }
        | SessionAction::Read { target, .. }
        | SessionAction::Output { target, .. }
        | SessionAction::Resume { target, .. }
        | SessionAction::Resize { target, .. }
        | SessionAction::Metadata { target, .. }
        | SessionAction::Rename { target, .. }
        | SessionAction::Adopt { target, .. }
        | SessionAction::Diff { target, .. } => vec![target_host(target, global)],
        SessionAction::Moving(action) => action.hosts(global),
        SessionAction::Recovery(action) => action.hosts(global),
        SessionAction::Wait { target, .. } if !target.is_empty() => target
            .iter()
            .map(|target| target_host(target, global))
            .collect(),
        SessionAction::Search { sessions, .. } if !sessions.is_empty() => sessions
            .iter()
            .map(|target| target_host(target, global))
            .collect(),
        _ => vec![global],
    }
}
