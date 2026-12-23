//! `pohunek move allow-to` and `allow-from`: which hosts sessions may go to
//! and come from.
//!
//! The person names a host as `pohunek host list` does. The list records the
//! overlay's identity of that host together with the stable id its daemon
//! reports.

// Rust guideline compliant 2026-06-26

use std::path::Path;
use std::process::ExitCode;

use protocol::{
    method, repository_identity, HostRecord, MoveAllowSourceParams, MoveAllowTargetParams,
    MovePeer, ProjectListParams, SessionListParams, SessionMovePolicy,
};

use super::plugin::sanitize;
use super::session_labels::{Effect, Screen};
use crate::client::{map_client_error, Client};
use crate::error::CliError;
use crate::paths::Paths;
use crate::target::is_local_host;

/// The command line's spelling of [`SessionMovePolicy`].
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub(crate) enum SessionMoveChoice {
    /// The owner approves each request.
    Ask,
    /// A request is carried out without approval.
    Allow,
}

/// The `move` subcommands.
#[derive(Debug, clap::Subcommand)]
pub(crate) enum MoveAction {
    /// Let sessions of a repository move to a host.
    AllowTo {
        /// Host, as `pohunek host list` names it.
        #[arg(value_name = "HOST")]
        to: String,
        /// Repository as `host/owner/name` or its origin URL; the one of this
        /// directory when absent. Repeatable.
        #[arg(long = "project", value_name = "REPOSITORY")]
        projects: Vec<String>,
        /// Whether a session's own request to move there takes your approval;
        /// kept as it is when absent, `ask` for a new host.
        #[arg(long, value_enum, value_name = "POLICY")]
        session_may_move: Option<SessionMoveChoice>,
        /// Send the work of these repositories' sessions there after each
        /// finished turn, ahead of a move. Off unless asked for.
        #[arg(long)]
        prepare: bool,
        /// Stop sending it ahead.
        #[arg(long, conflicts_with = "prepare")]
        no_prepare: bool,
    },
    /// Accept sessions a host moves here.
    AllowFrom {
        /// Host, as `pohunek host list` names it.
        #[arg(value_name = "HOST")]
        from: String,
    },
}

impl MoveAction {
    /// Carries out the command.
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] when a daemon or an overlay cannot be asked.
    pub(crate) async fn run(self, host: &str, paths: &Paths) -> Result<ExitCode, CliError> {
        // Each list is this machine's own consent, so no other host's is
        // written from here.
        if !is_local_host(host) {
            eprintln!(
                "Nothing changed: who may move where is decided on the host itself.\n  run this on \
                 {host}, without --host"
            );
            return Ok(ExitCode::FAILURE);
        }
        match self {
            Self::AllowTo {
                to,
                projects,
                session_may_move,
                prepare,
                no_prepare,
            } => {
                let prepare = (prepare || no_prepare).then_some(prepare);
                let policy = session_may_move.map(|choice| match choice {
                    SessionMoveChoice::Ask => SessionMovePolicy::Ask,
                    SessionMoveChoice::Allow => SessionMovePolicy::Allow,
                });
                run_allow_to(&to, paths, projects, policy, prepare).await
            }
            Self::AllowFrom { from } => run_allow_from(&from, paths).await,
        }
    }
}

/// The name this machine has on the overlay `overlay`, or on any when `None`.
pub(crate) async fn own_name(overlay: Option<&str>) -> Option<String> {
    let records = records(false).await.ok()?;
    records
        .into_iter()
        .filter(|record| record.local)
        .filter(|record| overlay.is_none_or(|overlay| record.overlay == overlay))
        .find_map(|record| record.name)
        .map(|name| sanitize(&name))
}

async fn records(refresh: bool) -> Result<Vec<HostRecord>, CliError> {
    let cache = Paths::cache_dir_only()?;
    super::host::fetch_records(&cache, refresh).await
}

/// The overlay and daemon identity of the host named `host`, or what to do
/// when there is none.
async fn pin(host: &str, paths: &Paths) -> Result<Result<MovePeer, Screen>, CliError> {
    let mut named: Vec<HostRecord> = records(true)
        .await?
        .into_iter()
        .filter(|record| !record.local)
        .filter(|record| {
            record
                .name
                .as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case(host))
        })
        .collect();
    let (record, rest) = (named.pop(), named);
    let Some(record) = record else {
        return Ok(Err(Screen::says(format!(
            "Nothing changed: no overlay lists a host named {host}. Moves go over an overlay."
        ))
        .step(
            "see the names",
            Effect::Inspect,
            "pohunek host list".to_owned(),
        )));
    };
    if !rest.is_empty() {
        return Ok(Err(Screen::says(format!(
            "Nothing changed: several overlay hosts are named {host}."
        ))
        .step("see them", Effect::Inspect, "pohunek host list".to_owned())));
    }
    let Some(peer_id) = record.peer_id else {
        return Ok(Err(Screen::says(format!(
            "Nothing changed: the overlay gives no identity for {host}, so it cannot be \
             recorded."
        ))
        .step("see why", Effect::Inspect, "pohunek doctor".to_owned())));
    };
    let mut client = Client::connect(host, paths).await?.into_sdk();
    let status = client
        .call::<method::HostGovernanceInspect>(())
        .await
        .map_err(map_client_error)?;
    Ok(Ok(MovePeer {
        host_id: status.host_id().to_string(),
        overlay: record.overlay,
        peer_id,
    }))
}

/// The origin of the repository the person stands in, as the daemon knows it.
/// It may carry credentials, so it is handed to the daemon and never printed.
async fn origin_here(client: &mut pohunek_client::Client) -> Result<Option<String>, CliError> {
    let Ok(here) = std::env::current_dir() else {
        return Ok(None);
    };
    let projects = client
        .call::<method::ProjectList>(ProjectListParams::default())
        .await
        .map_err(map_client_error)?;
    let sessions = client
        .call::<method::SessionList>(SessionListParams::default())
        .await
        .map_err(map_client_error)?;
    let worktree_of = sessions
        .iter()
        .find(|session| {
            session
                .worktree_path
                .as_deref()
                .is_some_and(|worktree| here.starts_with(worktree))
        })
        .and_then(|session| session.project_id.as_deref());
    Ok(projects
        .into_iter()
        .find(|project| {
            worktree_of == Some(project.id.as_str()) || holds(&project.repo_root, here.as_path())
        })
        .and_then(|project| project.origin_url))
}

fn holds(root: &Path, directory: &Path) -> bool {
    directory.starts_with(root)
}

/// What the list of this host holds for a target after it was widened.
pub(crate) struct Allowed {
    /// Every repository whose sessions may move there.
    pub(crate) projects: Vec<String>,
    /// This machine's name on the overlay the target is reached over.
    pub(crate) own: String,
    /// The repositories that are no longer sent ahead because it was asked.
    stopped: Vec<String>,
    /// The repositories named or added whose sessions are now sent ahead.
    prepared: Vec<String>,
    /// The hosts that are no longer sent some of those, with which.
    switched: Vec<(String, Vec<String>)>,
}

/// Adds `added` to the repositories whose sessions may move to `host`, keeping
/// what the entry already holds.
///
/// # Errors
///
/// Returns [`CliError`] when a daemon or an overlay cannot be asked; a refusal
/// the person can act on is the inner error.
pub(super) async fn allow_to(
    host: &str,
    paths: &Paths,
    added: Vec<String>,
    policy: Option<SessionMovePolicy>,
    prepare: Option<bool>,
) -> Result<Result<Allowed, Screen>, CliError> {
    let peer = match pin(host, paths).await? {
        Ok(peer) => peer,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let mut client = Client::connect(crate::target::LOCAL_HOST, paths)
        .await?
        .into_sdk();
    let mut added = added;
    if added.is_empty() {
        let Some(origin) = origin_here(&mut client).await? else {
            return Ok(Err(Screen::says(
                "Nothing changed: which repository is meant cannot be told from this \
                 directory.\n  name it with --project: see pohunek move allow-to --help",
            )));
        };
        added.push(origin);
    }
    // The call replaces the entry, so what it holds is carried over.
    let listed = client
        .call::<method::MovePeers>(())
        .await
        .map_err(map_client_error)?;
    let held = listed.send.iter().find(|entry| entry.peer == peer);
    // The list names repositories by identity, which an origin URL is not.
    let named: Vec<String> = added
        .iter()
        .filter_map(|repository| repository_identity(repository))
        .collect();
    // Stopping never widens what may move.
    let stops = prepare == Some(false);
    let stopped: Vec<String> = held.map_or_else(Vec::new, |entry| {
        let ahead = entry.prepare.iter();
        ahead
            .filter(|project| stops && named.contains(project))
            .cloned()
            .collect()
    });
    if stops && stopped.is_empty() {
        return Ok(Err(Screen::says(format!(
            "Nothing changed: {} not sent ahead to {host}.",
            if named.len() == 1 {
                format!("{} is", sanitize(&named[0]))
            } else {
                "those repositories are".to_owned()
            }
        ))));
    }
    let mut all = held
        .as_ref()
        .map_or_else(Vec::new, |entry| entry.projects.clone());
    if !stops {
        all.extend(added.iter().cloned());
    }
    let mut ahead = held.map_or_else(Vec::new, |entry| entry.prepare.clone());
    if prepare == Some(true) {
        ahead.extend(named.iter().cloned());
    }
    ahead.retain(|project| !stopped.contains(project));
    let written = client
        .call::<method::MoveAllowTarget>(MoveAllowTargetParams {
            peer: peer.clone(),
            projects: all,
            session_may_move: policy
                .or_else(|| held.as_ref().map(|entry| entry.session_may_move))
                .unwrap_or_default(),
            on_lid_close: held.is_some_and(|entry| entry.on_lid_close),
            prepare: ahead,
        })
        .await
        .map_err(map_client_error)?;
    let entry = written.send.iter().find(|entry| entry.peer == peer);
    let projects = readable(entry.map_or(&[], |entry| entry.projects.as_slice()));
    let prepared = readable(entry.map_or(&[], |entry| entry.prepare.as_slice()));
    let mut switched = Vec::new();
    for other in listed.send.iter().filter(|other| other.peer != peer) {
        let lost: Vec<String> = other
            .prepare
            .iter()
            .filter(|project| entry.is_some_and(|entry| entry.prepare.contains(project)))
            .cloned()
            .collect();
        if !lost.is_empty() {
            switched.push((name_of(&other.peer).await, readable(&lost)));
        }
    }
    let own = own_name(Some(&peer.overlay))
        .await
        .unwrap_or_else(|| "<this host>".to_owned());
    Ok(Ok(Allowed {
        stopped: readable(&stopped),
        projects,
        own,
        prepared,
        switched,
    }))
}

/// The repository identities as they are shown.
fn readable(projects: &[String]) -> Vec<String> {
    let mut shown: Vec<String> = projects.iter().map(|project| sanitize(project)).collect();
    shown.sort();
    shown.dedup();
    shown
}

/// The overlay's name of `peer`, when it still lists it.
async fn name_of(peer: &MovePeer) -> String {
    records(false)
        .await
        .ok()
        .into_iter()
        .flatten()
        .find(|record| {
            record.overlay == peer.overlay && record.peer_id.as_deref() == Some(&peer.peer_id)
        })
        .and_then(|record| record.name)
        .map_or_else(|| "another host".to_owned(), |name| sanitize(&name))
}

/// Lets sessions of `projects`, or of the repository here, move to `host`.
async fn run_allow_to(
    host: &str,
    paths: &Paths,
    projects: Vec<String>,
    policy: Option<SessionMovePolicy>,
    prepare: Option<bool>,
) -> Result<ExitCode, CliError> {
    match allow_to(host, paths, projects, policy, prepare).await? {
        Ok(allowed) if !allowed.stopped.is_empty() => {
            println!(
                "No longer sent ahead to {host}: {}\n  their sessions can still move there",
                allowed.stopped.join(", ")
            );
            Ok(ExitCode::SUCCESS)
        }
        Ok(allowed) => {
            println!(
                "Sessions may move to {host} from: {}\n  once, on {host}: pohunek move allow-from {}",
                allowed.projects.join(", "),
                allowed.own
            );
            if !allowed.prepared.is_empty() {
                println!(
                    "Sent ahead to {host}: {}\n  after each finished turn of their sessions: \
                     the conversation and the work its repository does not hold there, \
                     uncommitted files included, so a move sends less\n  stop it: pohunek \
                     move allow-to {host} --no-prepare",
                    allowed.prepared.join(", ")
                );
            }
            for (other, projects) in &allowed.switched {
                println!("No longer sent ahead to {other}: {}", projects.join(", "));
            }
            Ok(ExitCode::SUCCESS)
        }
        Err(refusal) => {
            eprintln!("{}", refusal.text());
            Ok(ExitCode::FAILURE)
        }
    }
}

/// Accepts sessions `host` moves here.
async fn run_allow_from(host: &str, paths: &Paths) -> Result<ExitCode, CliError> {
    let peer = match pin(host, paths).await? {
        Ok(peer) => peer,
        Err(refusal) => {
            eprintln!("{}", refusal.text());
            return Ok(ExitCode::FAILURE);
        }
    };
    let mut client = Client::connect(crate::target::LOCAL_HOST, paths)
        .await?
        .into_sdk();
    client
        .call::<method::MoveAllowSource>(MoveAllowSourceParams { peer })
        .await
        .map_err(map_client_error)?;
    println!("Sessions from {host} are accepted here.");
    Ok(ExitCode::SUCCESS)
}
