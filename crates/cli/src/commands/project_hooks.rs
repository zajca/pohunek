//! `pohunek project hooks` — review, allow and revoke the hook scripts of a
//! project's repository.
//!
//! The scripts are files of this host, so every subcommand serves the local
//! daemon only. `allow` shows each script and sends the digests of the bytes it
//! showed; the daemon reads no file for it.

// Rust guideline compliant 2026-06-26

use std::fmt::Write as _;
use std::io::{self, IsTerminal as _};
use std::path::{Path, PathBuf};

use clap::Subcommand;
use pohunek_service_config::repo_hooks::{self, Script};
use protocol::{
    method, ErrorClass, HostInspectParams, ProjectAllowHooksParams, ProjectInfo, ProjectListParams,
    ProjectRevokeHooksParams, ProjectShowParams, ProtocolError, RepoHookKind, RepoHookScript,
};
use serde::Serialize;

use crate::client::Client;
use crate::error::CliError;
use crate::paths::Paths;
use crate::target::is_local_host;

/// Question asked after the scripts, on the terminal's error stream.
const CONFIRM_PROMPT: &str = "Allow these scripts? [y/N] ";

/// The subcommands of `project hooks`.
#[derive(Debug, Subcommand)]
pub(crate) enum HooksAction {
    /// Show the repository hook scripts and whether each one is allowed.
    List {
        /// Project reference: `<id|label>`. Omit to cover every project whose
        /// main checkout has hook scripts.
        project: Option<String>,
        /// Read the scripts of this checkout instead of the main one.
        #[arg(long, value_name = "DIR", requires = "project")]
        checkout: Option<PathBuf>,
        /// Emit machine-readable JSON instead of a table.
        #[arg(long)]
        json: bool,
    },

    /// Show a project's hook scripts and, once confirmed, let them run.
    Allow {
        /// Project reference: `<id|label>`.
        project: String,
        /// Read the scripts of this checkout instead of the main one.
        #[arg(long, value_name = "DIR")]
        checkout: Option<PathBuf>,
        /// Allow the shown scripts without asking.
        #[arg(long)]
        yes: bool,
        /// Emit machine-readable JSON; the scripts are shown on stderr.
        #[arg(long, requires = "yes")]
        json: bool,
    },

    /// Stop every repository hook script of a project from running.
    Revoke {
        /// Project reference: `<id|label>`.
        project: String,
        /// Emit machine-readable JSON instead of human text.
        #[arg(long)]
        json: bool,
    },
}

impl HooksAction {
    pub(crate) fn wants_json(&self) -> bool {
        match self {
            Self::List { json, .. } | Self::Allow { json, .. } | Self::Revoke { json, .. } => *json,
        }
    }
}

/// Run a `project hooks` subcommand against the daemon for `host`.
pub(crate) async fn run(host: &str, paths: &Paths, action: HooksAction) -> Result<(), CliError> {
    if !is_local_host(host) {
        return Err(refusal(
            "local_only_method",
            "hook scripts are files of the daemon host",
            "run the command on that host",
        ));
    }
    match action {
        HooksAction::List {
            project,
            checkout,
            json,
        } => list(host, paths, project, checkout, json).await,
        HooksAction::Allow {
            project,
            checkout,
            yes,
            json,
        } => allow(host, paths, project, checkout, yes, json).await,
        HooksAction::Revoke { project, json } => {
            let mut client = connect(host, paths).await?;
            let info = client
                .call::<method::ProjectRevokeHooks>(ProjectRevokeHooksParams { reference: project })
                .await?;
            if json {
                print!("{}", crate::commands::render_json(&info)?);
            } else {
                println!("No repository hook script of {} runs now.", info.label);
            }
            Ok(())
        }
    }
}

/// Connects to a daemon that runs repository scripts only when allowed.
async fn connect(host: &str, paths: &Paths) -> Result<Client, CliError> {
    let mut client = Client::connect(host, paths).await?;
    let capabilities = client
        .host_inspect_with(HostInspectParams {
            skip_runtime_probes: Some(true),
        })
        .await?;
    if !capabilities.project_hooks_supported {
        return Err(refusal(
            "project_hooks_unsupported",
            "the daemon runs every repository hook script and holds no permission for them",
            "upgrade the daemon",
        ));
    }
    Ok(client)
}

fn refusal(code: &str, msg: &str, recover: &str) -> CliError {
    CliError::Protocol(ProtocolError::new(
        ErrorClass::Configuration,
        code,
        msg.to_owned(),
        Some(recover.to_owned()),
    ))
}

async fn show(client: &mut Client, reference: String) -> Result<ProjectInfo, CliError> {
    Ok(client
        .call::<method::ProjectShow>(ProjectShowParams { reference })
        .await?
        .project)
}

/// The directory the scripts are read from.
fn checkout_of(project: &ProjectInfo, checkout: Option<PathBuf>) -> Result<PathBuf, CliError> {
    let directory = match checkout {
        Some(directory) => directory,
        None if project.is_bare => {
            return Err(refusal(
                "hooks_checkout_required",
                "a bare repository has no main checkout to read scripts from",
                "pass --checkout DIR",
            ));
        }
        None => project.repo_root.clone(),
    };
    let directory = std::fs::canonicalize(&directory).map_err(|error| {
        refusal(
            "hooks_checkout_unreadable",
            &format!(
                "{} cannot be read: {error}",
                escaped(directory.as_os_str().as_encoded_bytes())
            ),
            "pass a checkout of the project with --checkout",
        )
    })?;
    Ok(directory)
}

/// One script of a project, as `list` reports it.
#[derive(Debug, Serialize)]
struct Listed {
    project_id: String,
    event: &'static str,
    path: String,
    /// `allowed`, `changed` (the permission names other content for the event)
    /// or `off`.
    state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
    /// Why the script can never run.
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

fn listed(project: &ProjectInfo, event: RepoHookKind, script: Script) -> Option<Listed> {
    let allowed = |sha256: &str| {
        project
            .allowed_hooks
            .iter()
            .any(|hook| hook.event == event && hook.sha256 == sha256)
    };
    let (path, state, sha256, reason) = match script {
        Script::Absent => return None,
        Script::Ready { path, sha256, .. } => {
            let state = if allowed(&sha256) {
                "allowed"
            } else if project.allowed_hooks.iter().any(|hook| hook.event == event) {
                "changed"
            } else {
                "off"
            };
            (path, state, Some(sha256), None)
        }
        Script::Unusable { path, reason } => (path, "off", None, Some(reason.to_string())),
    };
    Some(Listed {
        project_id: project.id.clone(),
        event: event.as_str(),
        path: path.display().to_string(),
        state,
        sha256,
        reason,
    })
}

async fn list(
    host: &str,
    paths: &Paths,
    reference: Option<String>,
    checkout: Option<PathBuf>,
    json: bool,
) -> Result<(), CliError> {
    let mut client = connect(host, paths).await?;
    let mut scripts = Vec::new();
    if let Some(reference) = reference {
        let project = show(&mut client, reference).await?;
        let directory = checkout_of(&project, checkout)?;
        scripts.extend(
            repo_hooks::scripts(&directory, &project.repo_root)
                .into_iter()
                .filter_map(|(event, script)| listed(&project, event, script)),
        );
    } else {
        let projects = client
            .call::<method::ProjectList>(ProjectListParams::default())
            .await?;
        for project in projects.iter().filter(|project| !project.is_bare) {
            scripts.extend(
                repo_hooks::scripts(&project.repo_root, &project.repo_root)
                    .into_iter()
                    .filter_map(|(event, script)| listed(project, event, script)),
            );
        }
    }
    if json {
        print!("{}", crate::commands::render_json(&scripts)?);
        return Ok(());
    }
    if scripts.is_empty() {
        println!("No repository hook scripts.");
        return Ok(());
    }
    for script in scripts {
        let mut line = format!(
            "{}  {:<13}  {:<7}  {}",
            script.project_id,
            script.event,
            script.state,
            escaped(script.path.as_bytes())
        );
        if let Some(reason) = script.reason {
            // Writing to a `String` cannot fail.
            let _ = write!(line, " ({reason})");
        }
        println!("{line}");
    }
    Ok(())
}

/// `bytes` with every character a terminal would act on written as an escape;
/// a byte outside UTF-8 is written as `\xNN`.
fn escaped(bytes: &[u8]) -> String {
    let mut text = String::new();
    for chunk in bytes.utf8_chunks() {
        text.push_str(&crate::commands::plugin::sanitize(chunk.valid()));
        for byte in chunk.invalid() {
            // Writing to a `String` cannot fail.
            let _ = write!(text, "\\x{byte:02x}");
        }
    }
    text
}

/// A script that can be allowed, as `allow` shows and names it.
#[derive(Debug)]
struct Shown {
    event: RepoHookKind,
    path: PathBuf,
    bytes: Vec<u8>,
    sha256: String,
}

/// Every script as the owner reads it before allowing: path, digest and full
/// text.
fn review(scripts: &[Shown]) -> String {
    let mut text = String::new();
    for Shown {
        event,
        path,
        bytes,
        sha256,
    } in scripts
    {
        // Writing to a `String` cannot fail.
        let _ = writeln!(
            text,
            "{}  {}\nsha256 {sha256}",
            event.as_str(),
            escaped(path.as_os_str().as_encoded_bytes())
        );
        let body = bytes.strip_suffix(b"\n").unwrap_or(bytes);
        for line in body.split(|byte| *byte == b'\n') {
            let _ = writeln!(text, "    {}", escaped(line));
        }
        text.push('\n');
    }
    text
}

/// The scripts of `directory` to allow.
///
/// # Errors
///
/// Refuses when any script can never run, naming each with its reason.
fn allowable(directory: &Path, repo_root: &Path) -> Result<Vec<Shown>, CliError> {
    let mut ready = Vec::new();
    let mut unusable = Vec::new();
    for (event, script) in repo_hooks::scripts(directory, repo_root) {
        match script {
            Script::Absent => {}
            Script::Ready {
                path,
                bytes,
                sha256,
            } => ready.push(Shown {
                event,
                path,
                bytes,
                sha256,
            }),
            Script::Unusable { path, reason } => unusable.push(format!(
                "{} {reason}",
                escaped(path.as_os_str().as_encoded_bytes())
            )),
        }
    }
    if unusable.is_empty() {
        Ok(ready)
    } else {
        Err(refusal(
            "hooks_not_allowable",
            &format!("nothing was allowed: {}", unusable.join("; ")),
            "fix the named scripts and run the command again",
        ))
    }
}

async fn allow(
    host: &str,
    paths: &Paths,
    reference: String,
    checkout: Option<PathBuf>,
    yes: bool,
    json: bool,
) -> Result<(), CliError> {
    let mut client = connect(host, paths).await?;
    let project = show(&mut client, reference).await?;
    let directory = checkout_of(&project, checkout)?;
    let scripts = allowable(&directory, &project.repo_root)?;
    if scripts.is_empty() {
        return Err(refusal(
            "hooks_not_found",
            &format!(
                "{} has no hook scripts",
                escaped(directory.as_os_str().as_encoded_bytes())
            ),
            "pass the checkout that holds them with --checkout",
        ));
    }
    if json {
        eprint!("{}", review(&scripts));
    } else {
        print!("{}", review(&scripts));
    }
    if !yes {
        // The question is asked only where the scripts were seen.
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Err(refusal(
                "hooks_consent_required",
                "allowing scripts needs your consent; nothing was changed",
                "run the command in a terminal, or pass --yes",
            ));
        }
        eprintln!("These scripts will run on this host as your user.");
        if !crate::commands::setup_host::confirm(CONFIRM_PROMPT)? {
            return Err(refusal(
                "hooks_declined",
                "the scripts were not confirmed; nothing was changed",
                "run the command again to review them",
            ));
        }
    }
    let hooks = scripts
        .into_iter()
        .map(|Shown { event, sha256, .. }| RepoHookScript { event, sha256 })
        .collect();
    let info = client
        .call::<method::ProjectAllowHooks>(ProjectAllowHooksParams {
            reference: project.id,
            hooks,
        })
        .await?;
    if json {
        print!("{}", crate::commands::render_json(&info)?);
    } else {
        println!(
            "Allowed for {}. A changed script needs a new permission. post-create does not run \
             for worktrees that already exist.",
            info.label
        );
    }
    Ok(())
}
