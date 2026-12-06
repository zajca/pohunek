//! `pohunek` — the CLI control plane.
//!
//! Commands: `doctor`, `daemon start`, `service`, `health`/`status`, `session`,
//! `attach`, `completions`, `integration`, and `host` (discover/list/inspect). The grammar
//! is host-aware
//! (a `--host` flag and `<host>/<session-id>` targets); the *effective host*
//! selects the transport, so local and remote (over the configured overlay) execute
//! through one surface. Local behavior is unchanged from the local-only phase.

#![deny(unsafe_code)]

#[cfg(test)]
pohunek_test_support::hold_image!();

mod client;
mod commands;
mod completion;
mod error;
mod hermes_integration;
mod hosts;
mod overlays;
mod paths;
mod process;
pub mod host_setup {
    //! Bare `pohunek setup` as a library: the plan, then the apply, against the
    //! installation an explicit [`crate::service::Context`] describes.
    pub use crate::commands::setup_assistant::AssistantStep;
    pub use crate::commands::setup_hooks::HookSelection;
    pub use crate::commands::setup_host::{
        apply, plan, plan_selecting, plan_with, AssistantIndex, HostPlan, ReleasePlanner,
        ServiceStep, SetupError, SetupOptions, SetupReport, Verdict,
    };

    /// The assistant package step of `pohunek setup`'s plan against the daemon
    /// that serves the installation `base` describes, with the plugin index at
    /// `index_url` when given.
    pub async fn assistant_plan(
        base: &pohunek_paths::BasePaths,
        index_url: Option<&str>,
    ) -> AssistantStep {
        let paths = crate::paths::Paths::from_base(base);
        let mut client = crate::client::Client::connect(crate::target::LOCAL_HOST, &paths)
            .await
            .ok();
        crate::commands::setup_assistant::plan_with_cause(index_url, client.as_mut(), None)
            .await
            .0
    }
}
pub mod service;
pub mod upgrade_assistant {
    //! The assistant package step of `pohunek service upgrade`, run against the
    //! daemon that serves the installation `base` describes.
    //!
    //! Test seam: the CLI action calls [`reconcile`] right after the engine
    //! commits the upgrade, so the seam is the action minus the engine. The
    //! full binary cannot stage an older-to-newer core change in-process (the
    //! engine's version override is a builder the binary never reaches), and
    //! `tests/release_upgrade.rs` is opt-in on Linux (`POHUNEK_SYSTEMD_E2E=1`),
    //! runs the real command with `--no-assistant-package` and asserts that
    //! row (the opt-out report of an answering daemon). It stages neither an
    //! older assistant package selected before the swap, nor a revoked or
    //! faulted listed digest, nor a stopped daemon after the swap, nor a
    //! loopback plugin index. `tests/assistant_package_upgrade.rs` therefore
    //! drives [`reconcile`] against a daemon of the harness for the Outdated,
    //! unordered and Unchecked rows and the index rows, and runs the real
    //! binary for the rows that need no committed upgrade.
    use crate::paths::Paths;
    use crate::service::report::AssistantPackageReport;

    pub use crate::commands::upgrade_assistant::Options;

    /// Compares the selected assistant package with `core_version`.
    pub async fn state(
        core_version: &str,
        base: &pohunek_paths::BasePaths,
    ) -> AssistantPackageReport {
        crate::commands::service::assistant_state(core_version, Ok(Paths::from_base(base))).await
    }

    /// `report` carrying the assistant package state and the outcome of the
    /// install step, as `service upgrade` finishes it.
    pub async fn reconcile(
        report: crate::service::report::UpgradeReport,
        base: &pohunek_paths::BasePaths,
        options: &Options<'_>,
    ) -> crate::service::report::UpgradeReport {
        crate::commands::upgrade_assistant::reconcile(report, Ok(Paths::from_base(base)), options)
            .await
    }

    /// The text `service upgrade` prints for `report`.
    #[must_use]
    pub fn render_report(report: &crate::service::report::UpgradeReport) -> String {
        crate::commands::service::render_upgrade(report)
    }

    /// The text the upgrade prints for `state`; empty when there is nothing to
    /// tell.
    #[must_use]
    pub fn render(state: &AssistantPackageReport) -> String {
        let mut text = String::new();
        crate::commands::service::render_assistant(&mut text, state);
        text
    }
}
mod target;
#[cfg(test)]
mod test_daemon;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Command, CommandFactory, Parser, Subcommand};
use protocol::{method, Request, SessionReadFormat, SessionReadSource};

use crate::error::CliError;
use crate::paths::Paths;
use crate::target::{Target, LOCAL_HOST};

/// pohunek: durable coding-agent sessions across your own machines.
#[derive(Debug, Parser)]
#[command(name = "pohunek", version, about, long_about = None)]
struct Cli {
    /// Target host for the command. `local` (the default) and this machine's own
    /// overlay name use this machine; a name configured in `hosts.toml` uses the
    /// transport that entry names (an overlay peer, or `ssh <host> pohunek
    /// bridge`); any other name is resolved to a peer of the configured overlay
    /// and dialed over it. A `<host>/<session-id>` target's host overrides this
    /// flag for that command.
    #[arg(long, global = true, default_value = LOCAL_HOST)]
    host: String,

    #[command(subcommand)]
    command: Commands,
}

/// Return the complete `pohunek` clap command tree.
#[must_use]
pub fn command() -> Command {
    Cli::command()
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Attach this terminal to a local or remote session. Press Ctrl-] to detach.
    Attach {
        /// Session target: `session-id` or `<host>/<session-id>`.
        target: Target,
        /// Take the session's ownership (input and geometry) even when another
        /// client currently holds it.
        #[arg(long)]
        take: bool,
    },

    /// Forward this process's standard streams to the local daemon socket.
    ///
    /// This is the remote half of an SSH host: the CLI runs
    /// `ssh -o BatchMode=yes <host> pohunek bridge` and speaks the daemon
    /// protocol over that channel, so the remote daemon sees a local owner
    /// connection. It is purely local and takes no `--host`: it runs on the
    /// machine whose daemon it reaches.
    Bridge,

    /// Generate shell completion for Bash, Zsh, or Fish.
    Completions {
        /// Shell whose completion script should be generated.
        #[arg(value_enum)]
        shell: completion::CompletionShell,
        /// Include bounded runtime host and session-target completion.
        #[arg(long)]
        dynamic: bool,
    },

    /// Print the complete bundled agent skill for coding agents.
    ///
    /// The skill bytes are embedded in this binary: printing them never
    /// contacts a daemon, reads the filesystem, or touches the network, so
    /// the global `--host` flag is accepted and deliberately ignored.
    AgentSkill {
        /// Emit one machine-readable JSON envelope instead of the skill text.
        #[arg(long)]
        json: bool,
    },

    /// Check environment health (binaries, socket/state dir writability).
    Doctor {
        /// Emit machine-readable JSON instead of a table.
        #[arg(long)]
        json: bool,
    },

    /// Manage the host daemon.
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },

    /// Install, upgrade, uninstall, or inspect the daemon as a native login service.
    ///
    /// Purely local: it manages this machine's systemd user unit or launchd
    /// agent, so the global `--host` flag is ignored.
    Service {
        #[command(subcommand)]
        action: commands::service::Action,
    },

    /// Install, inspect, update, and remove runtime packages on this machine.
    ///
    /// Purely local: packages extend what the daemon on this machine may
    /// launch, so a remote `--host` is rejected before anything runs.
    Plugin {
        #[command(subcommand)]
        action: commands::plugin::Action,
    },

    /// Query daemon health over the control socket.
    Health {
        /// Emit machine-readable JSON instead of a table.
        #[arg(long)]
        json: bool,
    },

    /// Alias for `health`: show daemon status.
    Status {
        /// Emit machine-readable JSON instead of a table.
        #[arg(long)]
        json: bool,
    },

    /// Manage local PTY-backed sessions.
    Session {
        #[command(subcommand)]
        action: SessionAction,
    },

    /// Stream daemon events as newline-delimited JSON.
    #[command(hide = true)]
    Subscribe {
        /// Emit machine-readable JSON event lines. The event stream is already
        /// newline-delimited JSON, so this does not change the streamed output;
        /// it is accepted for forward-compat and to keep error rendering in JSON
        /// (via `wants_json`) consistent with the other commands.
        #[arg(long)]
        json: bool,
    },

    /// Manage agent integrations (session-id capture hooks).
    Integration {
        #[command(subcommand)]
        action: IntegrationAction,
    },

    /// Set up this machine to run pohunek: the service, the runtime packages,
    /// the integration hooks and the config.
    ///
    /// With no subcommand this is the one host setup: it previews every change
    /// and asks once, then installs the service, the official runtime packages
    /// and hooks, and writes the missing config files. `--yes` applies without
    /// asking; without a terminal or with `--json` it needs `--yes`.
    /// `--dry-run` prints the plan and changes nothing. `--hooks` limits the
    /// hooks to `none` or to the listed agent homes. Setup never upgrades
    /// an installed service. `setup config` and `setup
    /// completions` only write their own files. `--host` is ignored.
    Setup {
        #[command(subcommand)]
        action: Option<SetupAction>,
        /// Apply the plan without asking (bare `setup`).
        #[arg(long)]
        yes: bool,
        /// Print the plan, as the run would preview it, and change nothing
        /// (bare `setup`).
        #[arg(long, conflicts_with = "yes")]
        dry_run: bool,
        /// Emit machine-readable JSON instead of human text (bare `setup`).
        #[arg(long)]
        json: bool,
        /// Agent homes that get hooks (bare `setup`): `all`, `none`, or a
        /// comma-separated list of `agent` (default home) and `agent:profile`.
        #[arg(long, value_name = "SELECTION", default_value = "all")]
        hooks: commands::setup_hooks::HookSelection,
        /// Plugin index the assistant package is resolved from instead of the
        /// official one (bare `setup`); only `https` URLs and `http` to
        /// `127.0.0.1` or `[::1]` are read. The daemon still verifies the
        /// index signature.
        #[arg(long, value_name = "URL")]
        index_url: Option<String>,
    },

    /// Discover, list, and inspect remote hosts over the configured overlay.
    Host {
        #[command(subcommand)]
        action: HostAction,
    },

    /// List, watch, update, and configure durable agent notifications.
    Notifications {
        #[command(subcommand)]
        action: NotificationsAction,
    },

    /// Render provider prompt templates locally.
    Prompt {
        #[command(subcommand)]
        action: PromptAction,
    },

    /// List, add, show, rename, and forget projects (git-repo awareness) on a host.
    Project {
        #[command(subcommand)]
        action: ProjectAction,
    },

    /// Launch the universal assistant: one capable agent session with a
    /// materialized knowledge bundle and a launch snapshot.
    ///
    /// With no subcommand the intent defaults to `help`; the intent wrappers
    /// (`setup`/`project`/`update`/`debug`/`help`) only steer navigation.
    #[command(disable_help_subcommand = true)]
    Assistant {
        #[command(subcommand)]
        action: Option<AssistantAction>,
        /// Intent for the default form (overridden by an intent subcommand).
        #[arg(long, value_enum)]
        intent: Option<commands::assistant::Intent>,
        #[command(flatten)]
        args: AssistantArgs,
    },
}

/// Options shared by the default `assistant` form and every intent wrapper.
#[derive(Debug, Clone, clap::Args)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "clap flag bag of independent boolean switches; an enum would not model them better"
)]
struct AssistantArgs {
    /// Free-form request for the assistant (joined into one line).
    request: Vec<String>,
    /// Read the free-form request from stdin instead of `REQUEST` words, so it
    /// stays out of the process argv. Surrounding whitespace is trimmed and an
    /// empty request is refused. A remote launch then needs `--yes`, because
    /// stdin no longer answers the confirmation prompt.
    #[arg(long, conflicts_with = "request")]
    request_stdin: bool,
    /// Override the daemon response deadline of the session creation request.
    /// A deadline that expires leaves the creation outcome unknown.
    #[arg(long, value_parser = commands::session::parse_request_timeout_ms)]
    request_timeout_ms: Option<u32>,
    /// Idempotency key of the launch, to resume a launch whose outcome was
    /// unknown: a repeat returns the session the first one created. Without
    /// it a generated key is used when the daemon supports keys.
    #[arg(long, value_name = "id", value_parser = commands::session::parse_request_id)]
    request_id: Option<String>,
    /// Session metadata in key=value form (repeatable), written atomically
    /// with the assistant session. A caller-chosen key finds the session with
    /// `session list --meta-eq` when a creation outcome is unknown.
    #[arg(long = "meta", value_name = "key=value", value_parser = commands::session::parse_meta_pair)]
    meta: Vec<(String, String)>,
    /// Override agent selection with a specific agent name or host profile.
    #[arg(long)]
    agent: Option<String>,
    /// Target project by `<id|label>`. Mutually exclusive with `--repo` (both
    /// name the target repository).
    #[arg(long, conflicts_with = "repo")]
    project: Option<String>,
    /// Repository to bind a worktree for. Mutually exclusive with `--project`.
    #[arg(long)]
    repo: Option<PathBuf>,
    /// Branch to check out in the bound worktree.
    #[arg(long)]
    branch: Option<String>,
    /// Base branch the worktree's branch is created from.
    #[arg(long)]
    base_branch: Option<String>,
    /// Start the worktree from `origin/<branch>` (see `session new --from-remote`).
    #[arg(long, requires = "branch", conflicts_with = "base_branch")]
    from_remote: bool,
    /// With `--from-remote`, keep a diverged local branch as a backup and reset it.
    #[arg(long, requires = "from_remote")]
    reset_diverged: bool,
    /// Skip the remote start confirmation prompt.
    #[arg(long)]
    yes: bool,
    /// Emit machine-readable JSON instead of human text.
    #[arg(long)]
    json: bool,
    /// Print the exact navigational prompt and resolved paths, then exit.
    #[arg(long)]
    print_prompt: bool,
    /// Mark the launch snapshot as not collected; it still holds the launch
    /// metadata and the request.
    #[arg(long)]
    no_snapshot: bool,
    /// Do not auto-start the local daemon if it is down.
    #[arg(long)]
    no_start_daemon: bool,
}

/// Intent wrappers for `assistant`. Each only sets the intent; all share
/// [`AssistantArgs`] and call the same launcher.
#[derive(Debug, Subcommand)]
enum AssistantAction {
    /// Steer the assistant toward host setup.
    Setup {
        #[command(flatten)]
        args: AssistantArgs,
    },
    /// Steer the assistant toward project configuration.
    Project {
        #[command(flatten)]
        args: AssistantArgs,
    },
    /// Steer the assistant toward reconciling an update.
    Update {
        #[command(flatten)]
        args: AssistantArgs,
    },
    /// Steer the assistant toward debugging a failure.
    Debug {
        #[command(flatten)]
        args: AssistantArgs,
    },
    /// Steer the assistant toward general help.
    Help {
        #[command(flatten)]
        args: AssistantArgs,
    },
}

impl AssistantAction {
    /// The intent this wrapper selects and the args it carries.
    fn parts(&self) -> (commands::assistant::Intent, &AssistantArgs) {
        use commands::assistant::Intent;
        match self {
            AssistantAction::Setup { args } => (Intent::Setup, args),
            AssistantAction::Project { args } => (Intent::Project, args),
            AssistantAction::Update { args } => (Intent::Update, args),
            AssistantAction::Debug { args } => (Intent::Debug, args),
            AssistantAction::Help { args } => (Intent::Help, args),
        }
    }
}

#[derive(Debug, Subcommand)]
enum ProjectAction {
    /// List known projects on the target host.
    List {
        /// Exact-match filter in key=value form. May be repeated and filters are
        /// `ANDed`. Supported keys: source, label, id.
        #[arg(long = "filter", value_name = "key=value", value_parser = commands::project::parse_project_filter)]
        filters: Vec<protocol::ProjectListFilter>,
        /// Emit machine-readable JSON instead of a table.
        #[arg(long)]
        json: bool,
    },

    /// Propose repositories on the target host from pohunek sessions and,
    /// when asked, agent history metadata. Read-only: nothing is registered.
    Candidates {
        /// Where to look, comma-separated. `history` reads only the working
        /// directory and modification time of the agent history files the
        /// installed runtime packages declare, and is the consent to do so.
        #[arg(
            long,
            value_delimiter = ',',
            value_name = "SOURCE",
            value_parser = commands::project::candidate_source_parser(),
            default_value = "pohunek"
        )]
        sources: Vec<protocol::CandidateSource>,
        /// Emit machine-readable JSON instead of a table.
        #[arg(long)]
        json: bool,
    },

    /// Register a project by path (on the target host; defaults to the cwd locally).
    Add {
        /// Path to register, valid on the target host. Omit to use the current
        /// directory (local only).
        path: Option<PathBuf>,
        /// Custom display name to set on the project.
        #[arg(long)]
        name: Option<String>,
        /// Default base branch for worktrees created against this project.
        #[arg(long)]
        base_branch: Option<String>,
        /// Emit machine-readable JSON instead of human text.
        #[arg(long)]
        json: bool,
    },

    /// Show a project and its live worktrees.
    Show {
        /// Project reference: `<id|label>` on the target host.
        reference: String,
        /// Emit machine-readable JSON instead of a table.
        #[arg(long)]
        json: bool,
    },

    /// Set a project's custom display name.
    Rename {
        /// Project reference: `<id|label>` on the target host.
        reference: String,
        /// The new display name.
        name: String,
        /// Emit machine-readable JSON instead of human text.
        #[arg(long)]
        json: bool,
    },

    /// Forget a project record (never deletes the repository).
    Rm {
        /// Project reference: `<id|label>` on the target host.
        reference: String,
        /// Also remove the worktrees pohunek created for this project (never the
        /// main checkout or worktrees it did not create).
        #[arg(long)]
        prune_worktrees: bool,
        /// Emit machine-readable JSON instead of human text.
        #[arg(long)]
        json: bool,
    },

    /// Resolve one prompt by name to its template content (which layer wins), or
    /// error if neither the repo's `.pohunek/` nor the host config defines it.
    Prompt {
        /// Project reference: `<id|label>` on the target host.
        reference: String,
        /// The prompt name to resolve (a single path segment).
        name: String,
        /// Emit machine-readable JSON instead of the raw template text.
        #[arg(long)]
        json: bool,
    },

    /// Resolve one action to its full recipe (agent, base branch, branch rule,
    /// prompt name + resolved prompt content). The command the launcher calls.
    Action {
        /// Project reference: `<id|label>` on the target host.
        reference: String,
        /// The action name to resolve.
        name: String,
        /// Emit machine-readable JSON instead of human text.
        #[arg(long)]
        json: bool,
    },

    /// List the actions resolvable for a project (with the template each uses).
    Actions {
        /// Project reference: `<id|label>` on the target host.
        reference: String,
        /// Emit machine-readable JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum HostAction {
    /// Enumerate overlay peers and probe their daemons.
    Discover {
        /// Re-probe peers even when a fresh standalone discovery cache exists.
        #[arg(long)]
        refresh: bool,
        /// Emit machine-readable JSON instead of a table.
        #[arg(long)]
        json: bool,
    },

    /// List known hosts (live overlay peers) with their classification.
    List {
        /// Re-probe peers even when a fresh standalone discovery cache exists.
        #[arg(long)]
        refresh: bool,
        /// Emit machine-readable JSON instead of a table.
        #[arg(long)]
        json: bool,
    },

    /// Inspect one host's live capabilities (a direct daemon query).
    Inspect {
        /// Host name to inspect (an overlay peer name, or `local`).
        host: String,
        /// Emit machine-readable JSON instead of a table.
        #[arg(long)]
        json: bool,
    },

    /// Inspect one host's safe stable identity and governance state.
    Governance {
        #[command(subcommand)]
        action: HostGovernanceAction,
    },

    /// Run commands that installed runtime packages declare on one host.
    Command {
        #[command(subcommand)]
        action: HostCommandAction,
    },
}

#[derive(Debug, Subcommand)]
enum HostCommandAction {
    /// Run one command a package declared, once, and print its stdout.
    ///
    /// The program and its arguments are fixed by the package descriptor the
    /// owner consented to at install; the call carries no argument, environment
    /// variable, working directory or input. Exit statuses: 0 success; 40
    /// daemon without package commands; 41 package not installed; 42 no version
    /// selected; 43 package disabled; 44 command not declared; 45 command not
    /// callable over the overlay; 46 busy; 47 program failed; 48 timed out; 49
    /// output too large; 50 output not UTF-8; 51 unavailable; 1 any other
    /// failure.
    Run {
        /// Host name to run on (an overlay peer name, or `local`).
        host: String,
        /// Package that declares the command, e.g. `acme.fleet-state`.
        package: protocol::PackageId,
        /// Command name from the package descriptor.
        command: protocol::CommandName,
        /// Wall-clock limit in milliseconds; the daemon lowers a larger value
        /// to its maximum (60000). Defaults to that maximum.
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        timeout_ms: Option<u32>,
        /// Largest stdout in bytes; the daemon lowers a larger value to its
        /// maximum. Defaults to that maximum.
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        max_output_bytes: Option<u32>,
        /// Emit the full reply, or the typed error with its details, as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum HostGovernanceAction {
    /// Inspect safe governance state without changing enrollment or ownership.
    Inspect {
        /// Host name to inspect (an overlay peer name, or `local`).
        host: String,
        /// Emit machine-readable JSON instead of human text.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum NotificationsAction {
    /// List attention notifications (`agent_blocked`, `approval_required`) on one
    /// host or across reachable hosts.
    ///
    /// Turn ends are not notifications: wait for them with `pohunek session wait`.
    List {
        /// Include local plus all reachable hosts discovered by the local daemon.
        #[arg(long, conflicts_with = "host")]
        all_hosts: bool,
        /// Alias for `--status unread`.
        #[arg(long, conflicts_with = "status")]
        unread: bool,
        /// Filter by lifecycle status.
        #[arg(long, value_parser = commands::notifications::parse_notification_status)]
        status: Option<protocol::NotificationStatus>,
        /// Filter by notification kind.
        #[arg(long, value_parser = commands::notifications::parse_notification_kind)]
        kind: Option<protocol::NotificationKind>,
        /// Filter by severity.
        #[arg(long, value_parser = commands::notifications::parse_notification_severity)]
        severity: Option<protocol::NotificationSeverity>,
        /// Filter by agent kind. Applied client-side.
        #[arg(long, value_parser = commands::notifications::parse_agent_kind)]
        agent: Option<protocol::RuntimeRef>,
        /// Filter by notification producer provider.
        #[arg(long)]
        provider: Option<String>,
        /// Filter by linked session id.
        #[arg(long)]
        session: Option<String>,
        /// Maximum number of records to return.
        #[arg(long)]
        limit: Option<u32>,
        /// Pagination cursor returned by a previous list call.
        #[arg(long)]
        cursor: Option<String>,
        /// Emit machine-readable JSON instead of a table.
        #[arg(long)]
        json: bool,
    },

    /// Watch notification create/update/delete events.
    ///
    /// Filters apply client-side to each record in a create or update event.
    /// While any filter is set, delete events are dropped: they carry only the
    /// notification id, so they cannot be matched.
    Watch {
        /// Include local plus all reachable hosts discovered by the local daemon.
        #[arg(long, conflicts_with = "host")]
        all_hosts: bool,
        /// Alias for `--status unread`.
        #[arg(long, conflicts_with = "status")]
        unread: bool,
        /// Only records whose status in the event is this lifecycle status
        /// (`deleted` is refused: deletions carry no record to match).
        #[arg(long, value_parser = commands::notifications::parse_watch_status)]
        status: Option<protocol::NotificationStatus>,
        /// Only records of this notification kind.
        #[arg(long, value_parser = commands::notifications::parse_notification_kind)]
        kind: Option<protocol::NotificationKind>,
        /// Only records linked to this session id.
        #[arg(long)]
        session: Option<String>,
        /// Emit machine-readable JSON event lines instead of human text.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum PromptAction {
    /// Render a provider prompt template using context JSON from stdin.
    Render {
        /// Provider context shape to build.
        #[arg(long, value_parser = parse_prompt_provider)]
        provider: pohunek_prompt::Provider,
        /// Provider item identifier (Linear key or GitHub PR number).
        #[arg(long)]
        item_id: String,
        /// Template file to render.
        #[arg(long)]
        template_file: PathBuf,
    },
    /// Print provider link metadata using context JSON from stdin.
    Link {
        /// Provider context shape to read.
        #[arg(long, value_parser = parse_prompt_provider)]
        provider: pohunek_prompt::Provider,
        /// Provider item identifier (Linear key or GitHub PR number).
        #[arg(long)]
        item_id: String,
        /// Provider item URL.
        #[arg(long)]
        url: String,
        /// Emit machine-readable JSON errors instead of human text.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum IntegrationAction {
    /// Install the `SessionStart` hook that captures native session ids for
    /// resume. Without `--agent`, installs for every supported agent present.
    Install {
        /// Restrict installation to a single agent.
        #[arg(long, value_parser = commands::integration::hook_agent_parser())]
        agent: Option<commands::integration::HookAgentArg>,
        #[command(flatten)]
        home: HomeSelectionCliOptions,
        #[command(flatten)]
        hermes: HermesCliOptions,
        /// Also install the bundled Pohunek agent skill into the agent's skill
        /// location, so the agent can drive Pohunek outside Pohunek sessions.
        /// Opt-in per home; a skill Pohunek did not install is never replaced.
        #[arg(long)]
        skill: bool,
        /// Emit machine-readable JSON instead of human text.
        #[arg(long)]
        json: bool,
    },
    /// Inspect local Hermes or daemon-backed Codex/Claude integration status.
    Status {
        /// Restrict status; Hermes requires an explicit local target.
        #[arg(long, value_parser = commands::integration::hook_agent_parser())]
        agent: Option<commands::integration::HookAgentArg>,
        #[command(flatten)]
        home: HomeSelectionCliOptions,
        #[command(flatten)]
        hermes: HermesStatusCliOptions,
        /// Emit machine-readable JSON instead of human text.
        #[arg(long)]
        json: bool,
    },
    /// Diagnose Codex/Claude hooks through the daemon, or run payload-free
    /// diagnostics for the managed Hermes operator plugin.
    Doctor {
        /// Restrict the diagnosis; Hermes requires an explicit local target.
        /// Without `--agent`, diagnoses every installed runtime whose hooks the
        /// daemon manages (Codex and Claude once their packages are installed).
        #[arg(long, value_parser = commands::integration::hook_agent_parser(), requires_if("hermes", HERMES_TARGET_GROUP))]
        agent: Option<commands::integration::HookAgentArg>,
        #[command(flatten)]
        home: HomeSelectionCliOptions,
        #[command(flatten)]
        hermes: HermesDoctorCliOptions,
        /// Emit machine-readable JSON instead of human text.
        #[arg(long)]
        json: bool,
    },
    /// Atomically update the managed Hermes plugin and its policy.
    Update {
        /// Hermes has an update lifecycle of its own; for Codex and Claude,
        /// `--skill` re-installs the home: its hooks and its agent skill.
        #[arg(long, value_parser = commands::integration::hook_agent_parser(), requires_if("hermes", HERMES_TARGET_GROUP))]
        agent: commands::integration::HookAgentArg,
        #[command(flatten)]
        home: HomeSelectionCliOptions,
        #[command(flatten)]
        hermes: HermesUpdateCliOptions,
        /// Install or refresh the hooks and the bundled Pohunek agent skill of a
        /// Codex or Claude home. A modified or foreign skill is left alone and
        /// reported.
        #[arg(long)]
        skill: bool,
        /// Emit machine-readable JSON instead of human text.
        #[arg(long)]
        json: bool,
    },
    /// Remove only the marker-owned Codex/Claude hooks, or the marker-owned
    /// Hermes plugin and its policy.
    Uninstall {
        /// Agent to remove; naming it is required so a removal is never implicit.
        #[arg(long, value_parser = commands::integration::hook_agent_parser(), requires_if("hermes", HERMES_TARGET_GROUP))]
        agent: commands::integration::HookAgentArg,
        #[command(flatten)]
        home: HomeSelectionCliOptions,
        #[command(flatten)]
        hermes: HermesUninstallCliOptions,
        /// Remove only the marker-owned agent skill and leave the hooks. A
        /// skill Pohunek did not install is never removed.
        #[arg(long)]
        skill: bool,
        /// Emit machine-readable JSON instead of human text.
        #[arg(long)]
        json: bool,
    },
}

/// Which config home of a Codex or Claude runtime an integration command acts
/// on; the default is the runtime's own home.
///
/// The Hermes plugin lives in a Hermes home chosen with `--hermes-profile` or
/// `--hermes-home`, so these selectors are refused together with them.
#[derive(Debug, Args)]
struct HomeSelectionCliOptions {
    /// Act on the config home this host profile launches with (the profile's
    /// `[env]` config-home variable), instead of the runtime's own home. Local
    /// daemon only; the profile must extend the selected runtime.
    #[arg(
        long = "profile",
        id = "home_profile",
        value_name = "NAME",
        conflicts_with = "all_profiles"
    )]
    profile: Option<String>,
    /// Act on every distinct config home of the selected runtime: its own and
    /// each host profile's. One transaction per home with no atomicity across
    /// homes; exits non-zero when any home fails. Local daemon only.
    #[arg(long = "all-profiles")]
    all_profiles: bool,
}

impl From<HomeSelectionCliOptions> for commands::integration::HomeSelectionArgs {
    fn from(value: HomeSelectionCliOptions) -> Self {
        Self {
            profile: value.profile,
            all_profiles: value.all_profiles,
        }
    }
}

/// Explicit local inputs for one Hermes operator-plugin lifecycle command.
#[derive(Debug, Args)]
struct HermesCliOptions {
    /// Select the default or one named Hermes profile.
    #[arg(long, conflicts_with = "hermes_home")]
    hermes_profile: Option<String>,
    /// Select one absolute, owner-private Hermes home.
    #[arg(long)]
    hermes_home: Option<PathBuf>,
    /// Use one absolute Hermes executable instead of a bounded absolute PATH lookup.
    #[arg(long)]
    hermes_bin: Option<PathBuf>,
    /// Use one absolute Pohunek executable in the generated policy.
    #[arg(long)]
    pohunek_bin: Option<PathBuf>,
    /// Explicit plugin tool access mode for install or a policy replacement update.
    #[arg(long, value_enum)]
    access_mode: Option<commands::integration::AccessModeArg>,
    /// Explicit host allowed by the generated or replacement policy; repeatable.
    #[arg(long = "allow-host")]
    allow_host: Vec<String>,
    /// Bound one plugin tool invocation in milliseconds.
    #[arg(long)]
    tool_timeout_ms: Option<u32>,
    /// Bound one session-creation daemon response wait in milliseconds.
    #[arg(long)]
    request_timeout_ms: Option<u32>,
    /// Bound one plugin tool result in bytes.
    #[arg(long)]
    max_output_bytes: Option<u32>,
    /// Bound one rendered terminal screen in bytes.
    #[arg(long)]
    max_screen_bytes: Option<u32>,
    /// Bound concurrent plugin tool invocations.
    #[arg(long)]
    max_concurrency: Option<u8>,
    /// Acknowledge a newly supplied wildcard host entry.
    #[arg(long)]
    confirm_wildcard: bool,
    /// Acknowledge a modified managed plugin before update or uninstall.
    #[arg(long)]
    confirm_modified: bool,
}

impl From<HermesCliOptions> for commands::integration::HermesOptions {
    fn from(value: HermesCliOptions) -> Self {
        Self {
            profile: value.hermes_profile,
            home: value.hermes_home,
            hermes_bin: value.hermes_bin,
            pohunek_bin: value.pohunek_bin,
            access_mode: value.access_mode,
            allowed_hosts: value.allow_host,
            tool_timeout_ms: value.tool_timeout_ms,
            request_timeout_ms: value.request_timeout_ms,
            max_output_bytes: value.max_output_bytes,
            max_screen_bytes: value.max_screen_bytes,
            max_concurrency: value.max_concurrency,
            confirm_wildcard: value.confirm_wildcard,
            confirm_modified: value.confirm_modified,
        }
    }
}

/// Clap group id of the Hermes target selectors; `--agent hermes` requires one.
const HERMES_TARGET_GROUP: &str = "hermes_required_target";

/// One explicit target for a Hermes lifecycle verb.
///
/// The group is optional at the clap level because Codex and Claude take no
/// Hermes target; `--agent hermes` requires it through `requires_if`.
#[derive(Debug, Args)]
#[group(id = "hermes_required_target", required = false, multiple = false)]
struct HermesRequiredTarget {
    /// Select the default or one named Hermes profile.
    #[arg(long)]
    hermes_profile: Option<String>,
    /// Select one absolute, owner-private Hermes home.
    #[arg(long)]
    hermes_home: Option<PathBuf>,
}

/// Read-only Hermes status options.
#[derive(Debug, Args)]
struct HermesStatusCliOptions {
    /// Select the default or one named Hermes profile.
    #[arg(long = "hermes-profile", conflicts_with = "home")]
    profile: Option<String>,
    /// Select one absolute, owner-private Hermes home.
    #[arg(long = "hermes-home")]
    home: Option<PathBuf>,
    /// Use one absolute Hermes executable instead of a bounded absolute PATH lookup.
    #[arg(long = "hermes-bin")]
    binary: Option<PathBuf>,
}

impl From<HermesStatusCliOptions> for commands::integration::HermesOptions {
    fn from(value: HermesStatusCliOptions) -> Self {
        Self {
            profile: value.profile,
            home: value.home,
            hermes_bin: value.binary,
            pohunek_bin: None,
            access_mode: None,
            allowed_hosts: vec![],
            tool_timeout_ms: None,
            request_timeout_ms: None,
            max_output_bytes: None,
            max_screen_bytes: None,
            max_concurrency: None,
            confirm_wildcard: false,
            confirm_modified: false,
        }
    }
}

/// Read-only Hermes doctor options.
#[derive(Debug, Args)]
struct HermesDoctorCliOptions {
    #[command(flatten)]
    target: HermesRequiredTarget,
    /// Use one absolute Hermes executable instead of a bounded absolute PATH lookup.
    #[arg(long)]
    hermes_bin: Option<PathBuf>,
}

impl From<HermesDoctorCliOptions> for commands::integration::HermesOptions {
    fn from(value: HermesDoctorCliOptions) -> Self {
        Self {
            profile: value.target.hermes_profile,
            home: value.target.hermes_home,
            hermes_bin: value.hermes_bin,
            pohunek_bin: None,
            access_mode: None,
            allowed_hosts: vec![],
            tool_timeout_ms: None,
            request_timeout_ms: None,
            max_output_bytes: None,
            max_screen_bytes: None,
            max_concurrency: None,
            confirm_wildcard: false,
            confirm_modified: false,
        }
    }
}

/// Hermes update options, including optional policy replacements.
#[derive(Debug, Args)]
struct HermesUpdateCliOptions {
    #[command(flatten)]
    target: HermesRequiredTarget,
    /// Use one absolute Hermes executable instead of a bounded absolute PATH lookup.
    #[arg(long)]
    hermes_bin: Option<PathBuf>,
    /// Replace the fixed Pohunek executable in the installed policy.
    #[arg(long)]
    pohunek_bin: Option<PathBuf>,
    /// Replace the installed plugin access mode.
    #[arg(long, value_enum)]
    access_mode: Option<commands::integration::AccessModeArg>,
    /// Replace the host allowlist; repeatable.
    #[arg(long = "allow-host")]
    allow_host: Vec<String>,
    /// Replace the per-tool timeout in milliseconds.
    #[arg(long)]
    tool_timeout_ms: Option<u32>,
    /// Replace the session-creation response timeout in milliseconds.
    #[arg(long)]
    request_timeout_ms: Option<u32>,
    /// Replace the maximum tool-result size in bytes.
    #[arg(long)]
    max_output_bytes: Option<u32>,
    /// Replace the maximum rendered-screen size in bytes.
    #[arg(long)]
    max_screen_bytes: Option<u32>,
    /// Replace the maximum concurrent plugin tool count.
    #[arg(long)]
    max_concurrency: Option<u8>,
    /// Acknowledge a newly supplied wildcard host entry.
    #[arg(long)]
    confirm_wildcard: bool,
    /// Acknowledge modified managed assets before replacement.
    #[arg(long)]
    confirm_modified: bool,
}

impl From<HermesUpdateCliOptions> for commands::integration::HermesOptions {
    fn from(value: HermesUpdateCliOptions) -> Self {
        Self {
            profile: value.target.hermes_profile,
            home: value.target.hermes_home,
            hermes_bin: value.hermes_bin,
            pohunek_bin: value.pohunek_bin,
            access_mode: value.access_mode,
            allowed_hosts: value.allow_host,
            tool_timeout_ms: value.tool_timeout_ms,
            request_timeout_ms: value.request_timeout_ms,
            max_output_bytes: value.max_output_bytes,
            max_screen_bytes: value.max_screen_bytes,
            max_concurrency: value.max_concurrency,
            confirm_wildcard: value.confirm_wildcard,
            confirm_modified: value.confirm_modified,
        }
    }
}

/// Hermes uninstall options.
#[derive(Debug, Args)]
struct HermesUninstallCliOptions {
    #[command(flatten)]
    target: HermesRequiredTarget,
    /// Use one absolute Hermes executable instead of a bounded absolute PATH lookup.
    #[arg(long)]
    hermes_bin: Option<PathBuf>,
    /// Acknowledge modified managed assets before removal.
    #[arg(long)]
    confirm_modified: bool,
}

impl From<HermesUninstallCliOptions> for commands::integration::HermesOptions {
    fn from(value: HermesUninstallCliOptions) -> Self {
        Self {
            profile: value.target.hermes_profile,
            home: value.target.hermes_home,
            hermes_bin: value.hermes_bin,
            pohunek_bin: None,
            access_mode: None,
            allowed_hosts: vec![],
            tool_timeout_ms: None,
            request_timeout_ms: None,
            max_output_bytes: None,
            max_screen_bytes: None,
            max_concurrency: None,
            confirm_wildcard: false,
            confirm_modified: value.confirm_modified,
        }
    }
}

#[derive(Debug, Subcommand)]
enum SetupAction {
    /// Install shell completion in the conventional per-user directory.
    Completions {
        /// Shell whose completion script should be installed.
        #[arg(value_enum)]
        shell: completion::CompletionShell,
        /// Include bounded runtime host and session-target completion.
        #[arg(long)]
        dynamic: bool,
        /// Emit machine-readable JSON instead of human text.
        #[arg(long)]
        json: bool,
    },

    /// Write a default `attach.conf` and prompt templates (never overwrites
    /// existing files unless `--force`).
    Config {
        /// Overwrite existing config files instead of skipping them.
        #[arg(long)]
        force: bool,
        /// Emit machine-readable JSON instead of human text.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum DaemonAction {
    /// Start the host daemon (foreground by default).
    ///
    /// Runs the installed daemon with `--service-config` from
    /// `pohunek service install`. `--dev-subprocess` instead runs the daemon
    /// next to this CLI with subprocess workers, for development and tests.
    Start {
        /// Run the daemon in the background instead of the foreground.
        #[arg(long)]
        detach: bool,
        /// Run workers as plain subprocesses instead of native service jobs
        /// (development and tests only; needs no `service.toml`).
        #[arg(long)]
        dev_subprocess: bool,
    },
}

#[derive(Debug, Subcommand)]
enum SessionAction {
    /// Start a new session.
    New {
        /// Agent name to start: an installed runtime (the built-in `shell`, or a package runtime such as `codex`, `claude` or `hermes`) or a host
        /// profile, resolved daemon-side on the target host.
        #[arg(long, default_value = "shell")]
        agent: String,
        /// Owner-set display name for the session (cosmetic). Shown in
        /// `session list` and other clients; the daemon trims it and rejects a control
        /// character or an over-long name.
        #[arg(long)]
        name: Option<String>,
        /// Directory the session starts in (an existing directory on the target
        /// host; with --project or --repo it may lie outside the checkout).
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Initial terminal width in columns.
        #[arg(long, default_value_t = 80)]
        cols: u16,
        /// Initial terminal height in rows.
        #[arg(long, default_value_t = 24)]
        rows: u16,
        /// Project to run in, by `<id|label>` on the target host (resolved
        /// daemon-side). The everyday way to target a host without sending a
        /// filesystem path; required for a remote host (with `--repo` as the
        /// first-introduction alternative). Mutually exclusive with `--repo`.
        #[arg(long, conflicts_with = "repo")]
        project: Option<String>,
        /// Git repository to bind a dedicated worktree for (with `--branch`), or
        /// to run in-place / register as a project (without `--branch`). Mutually
        /// exclusive with `--project` (both name the target repository).
        #[arg(long)]
        repo: Option<PathBuf>,
        /// Branch to check out in a dedicated bound worktree. Requires a source
        /// repository: either an explicit `--repo` or a resolvable `--project`
        /// (whose checkout is used). Without it the session runs in-place.
        #[arg(long)]
        branch: Option<String>,
        /// Base branch the worktree's branch is created from. Requires
        /// `--branch`; falls back to the project's configured default base
        /// branch, then the repository's HEAD, when missing.
        #[arg(long)]
        base_branch: Option<String>,
        /// Fetch `origin/<branch>` and start the worktree from it instead of
        /// from a possibly stale local branch: a local branch that is behind is
        /// fast-forwarded, one that is ahead is used as it is (with a warning),
        /// and a diverged one is refused unless `--reset-diverged` is given.
        /// Requires `--branch`; excludes `--base-branch`.
        #[arg(long, requires = "branch", conflicts_with = "base_branch")]
        from_remote: bool,
        /// With `--from-remote`, keep a diverged local branch as
        /// `backup/<branch>-<short-sha>` and reset the branch to the remote head.
        #[arg(long, requires = "from_remote")]
        reset_diverged: bool,
        /// Fetch one extra ref from `origin` into the worktree's repository
        /// without checking it out, pinned under
        /// `refs/pohunek/sessions/<session_id>/fetched` until the worktree
        /// binding is dropped. Requires `--branch` and `--fetch-commit`.
        /// The GitHub pull-request example is `--fetch-ref refs/pull/<n>/head`.
        /// Needs a daemon that advertises `session_new_fetch_ref_supported`.
        #[arg(
            long,
            value_name = "REF",
            requires = "branch",
            requires = "fetch_commit"
        )]
        fetch_ref: Option<String>,
        /// The full lowercase hex commit id (40 or 64 digits) the fetched ref
        /// must peel to. Requires `--fetch-ref`.
        #[arg(long, value_name = "SHA", requires = "fetch_ref")]
        fetch_commit: Option<String>,
        /// Choose one choice of an option the agent profile declares, as
        /// `OPTION=CHOICE`; repeat for several options, each at most once.
        /// An option not named takes the profile's default. `pohunek plugin
        /// profile show <NAME>` lists the options. Needs a daemon that
        /// advertises `session_new_agent_options_supported`.
        #[arg(
            long = "opt",
            value_name = "OPTION=CHOICE",
            value_parser = commands::session::parse_agent_option
        )]
        opt: Vec<(String, String)>,
        /// Run none of the checkout's own hooks (`.pohunek/hooks/<event>` and
        /// the legacy `.pohunek/setup`) for any lifecycle event of this
        /// session, for its whole life; the host's hooks still run. For a
        /// checkout whose content you do not trust, such as a pull-request
        /// head. A `[hooks] required` event the host has no script for fails
        /// the start with `hook_required_skipped`. Git's own hooks (the hooks
        /// directory and the hooks the configuration names) and its fsmonitor
        /// hook are off for the session too: for the daemon's git commands, for
        /// the agent and for the host hook scripts. The daemon's git also
        /// applies no filter driver (a Git LFS file stays a pointer file); the
        /// agent's git still does. An agent environment that sets
        /// `GIT_CONFIG_PARAMETERS` or a non-numeric `GIT_CONFIG_COUNT`, or in
        /// which git cannot list the configured hooks, fails the start with
        /// `git_hooks_env_conflict`.
        /// Not inherited by later sessions in the same checkout. Needs a
        /// daemon that advertises `session_new_skip_repo_hooks_supported`.
        #[arg(long)]
        no_repo_hooks: bool,
        /// Initial text to inject into the session after the PTY is spawned.
        #[arg(long, group = "initial_input")]
        input: Option<String>,
        /// Read initial text from stdin. Alias: `--stdin`.
        #[arg(long = "input-stdin", alias = "stdin", group = "initial_input")]
        input_stdin: bool,
        /// Wait up to this many milliseconds (1..=8000) for the agent to start
        /// working on the initial input and report whether it did
        /// (`prompt_delivered`). Requires `--input` or `--input-stdin`.
        #[arg(
            long,
            value_name = "ms",
            requires = "initial_input",
            value_parser = commands::session::parse_input_ack_timeout_ms
        )]
        input_ack_timeout_ms: Option<u32>,
        /// Override the daemon response timeout for this creation request.
        #[arg(long, value_parser = commands::session::parse_request_timeout_ms)]
        request_timeout_ms: Option<u32>,
        /// Idempotency key of this creation: a repeat of the same request with
        /// the same key returns the session the first one created
        /// (`replayed: true`) instead of creating another. Use it to retry a
        /// creation whose outcome is unknown.
        #[arg(long, value_name = "id", value_parser = commands::session::parse_request_id)]
        request_id: Option<String>,
        /// Session metadata in key=value form (repeatable). Split on the first
        /// `=` only, so a value may itself contain `=`. Each key may be set at
        /// most once; the daemon enforces size limits on the values. The
        /// reserved `pohunek.attention.children=isolate` pair isolates
        /// descendants' attention from the owner; it needs a daemon that
        /// advertises `session_attention_isolation_supported`.
        #[arg(long = "meta", value_name = "key=value", value_parser = commands::session::parse_meta_pair)]
        meta: Vec<(String, String)>,
        /// Skip the confirmation prompt when starting a session on a remote
        /// host. Required on the `--json` path for a remote host (the machine
        /// path must not block on a prompt). Ignored for local sessions.
        #[arg(long)]
        yes: bool,
        /// Emit machine-readable JSON instead of human text.
        #[arg(long)]
        json: bool,
    },

    /// List known sessions.
    List {
        /// Emit machine-readable JSON instead of a table.
        #[arg(long)]
        json: bool,
        /// Emit only session ids, one per line.
        #[arg(short = 'q', long = "quiet", conflicts_with = "json")]
        quiet: bool,
        /// Exact-match filter in key=value form. May be repeated and filters
        /// are `ANDed`. Supported keys: state, activity, agent, id, project.
        #[arg(long = "filter", value_name = "key=value", value_parser = commands::session::parse_list_filter)]
        filters: Vec<commands::session::ListFilter>,
        /// Match metadata with an exact value. May be repeated; filters are `ANDed`.
        /// Split at the first `=`; empty keys and values are allowed.
        #[arg(long = "meta-eq", value_name = "key=value", value_parser = commands::session::parse_metadata_eq_filter)]
        metadata_eq: Vec<(String, String)>,
        /// Match metadata by key presence, including keys with an empty value.
        /// May be repeated; filters are `ANDed`.
        #[arg(long = "meta-has", value_name = "key")]
        metadata_has: Vec<String>,
        /// Match the sessions that the given session spawned: the daemon
        /// recorded its id from the request origin when it created them.
        /// `ANDed` with the other filters.
        #[arg(long = "spawned-by", value_name = "session-id", value_parser = commands::session::parse_spawned_by_filter)]
        spawned_by: Option<String>,
        /// Match only top-level sessions: sessions with no `spawned_by`, or
        /// whose spawner is gone (an orphan). `ANDed` with the other
        /// filters; child counts stay computed over the unfiltered list.
        #[arg(long = "top-level")]
        top_level: bool,
        /// Render the listed sessions as an indented tree in human output.
        /// Parents render before their children; orphans render as roots.
        /// The tree needs the unfiltered list, so it conflicts with every
        /// filter and with the flat `--json` and `--quiet` outputs.
        #[arg(
            long = "tree",
            conflicts_with = "json",
            conflicts_with = "quiet",
            conflicts_with = "filters",
            conflicts_with = "metadata_eq",
            conflicts_with = "metadata_has",
            conflicts_with = "spawned_by",
            conflicts_with = "top_level"
        )]
        tree: bool,
        /// Query `local` and every discovered peer in one process, each under
        /// the configured read deadline. One JSON entry per host; a host that
        /// does not answer carries its `error_code` instead of failing the
        /// command. Conflicts with `--host`, `--tree` and `--quiet`.
        #[arg(long = "all-hosts", conflicts_with = "tree", conflicts_with = "quiet")]
        all_hosts: bool,
    },

    /// Inspect one session.
    Inspect {
        /// Session target: `session-id` or `local/session-id`.
        target: Target,
        /// Emit machine-readable JSON instead of a table.
        #[arg(long)]
        json: bool,
    },

    /// Stop one session.
    Stop {
        /// Session target: `session-id` or `local/session-id`.
        target: Target,
        /// Emit machine-readable JSON instead of human text.
        #[arg(long)]
        json: bool,
    },

    /// Remove one session from the daemon, stopping it first if still live.
    Rm {
        /// Session target: `session-id` or `local/session-id`.
        target: Target,
        /// Remove the session even when same-user processes with unreadable
        /// environments prevent proving its runtime gone. Those candidates
        /// are not signalled and may keep running unsupervised after the
        /// worktree, logs and record are deleted. Applies to this call only;
        /// without it the removal is refused.
        #[arg(long)]
        accept_unconfirmed_cleanup: bool,
        /// Remove the session together with its descendants, deepest first.
        /// A kept or refused descendant keeps its ancestors. Needs a daemon
        /// that advertises `session_remove_tree_supported`.
        #[arg(long)]
        with_children: bool,
        /// Emit machine-readable JSON instead of human text.
        #[arg(long)]
        json: bool,
    },

    /// Send text to one session.
    Input {
        /// Session target: `session-id` or `local/session-id`.
        target: Target,
        /// Text to inject into the session.
        #[arg(
            required_unless_present = "input_stdin",
            conflicts_with = "input_stdin"
        )]
        text: Option<String>,
        /// Read text from stdin instead of argv. Alias: `--input-stdin`.
        #[arg(long = "stdin", alias = "input-stdin")]
        input_stdin: bool,
        /// Agent activities that complete the input wait (repeatable).
        #[arg(long = "until", value_parser = commands::session::parse_activity_filter)]
        wait_until: Vec<protocol::AgentActivity>,
        /// Bounded input-wait duration in milliseconds.
        #[arg(long = "timeout", value_parser = commands::session::parse_input_timeout_ms)]
        timeout_ms: Option<u32>,
        /// Emit machine-readable JSON instead of human text.
        #[arg(long)]
        json: bool,
    },

    /// Read the current rendered terminal screen.
    Screen {
        target: Target,
        #[arg(long)]
        json: bool,
    },

    /// Preview the active detection manifest regions.
    Detection {
        target: Target,
        #[arg(long)]
        json: bool,
    },

    /// Read a bounded terminal capture.
    Read {
        /// Session target: `session-id` or `local/session-id`.
        target: Target,
        /// Capture source. Defaults to the current visible screen.
        #[arg(long, value_parser = commands::session::parse_read_source)]
        source: Option<SessionReadSource>,
        /// Maximum returned lines.
        #[arg(long, value_parser = commands::session::parse_read_lines)]
        lines: Option<u32>,
        /// Capture encoding.
        #[arg(long, value_parser = commands::session::parse_read_format)]
        format: Option<SessionReadFormat>,
        /// Emit machine-readable JSON instead of human text.
        #[arg(long)]
        json: bool,
    },

    /// Read bounded retained terminal output.
    Output {
        target: Target,
        #[arg(long, alias = "runtime-id", requires = "runtime_generation")]
        worker_instance_id: Option<String>,
        #[arg(long, requires = "worker_instance_id")]
        runtime_generation: Option<u64>,
        #[arg(long)]
        after_offset: Option<u64>,
        #[arg(long, default_value_t = commands::session::DEFAULT_OUTPUT_BYTES, value_parser = commands::session::parse_output_bytes)]
        max_bytes: u32,
        #[arg(long)]
        wait_ms: Option<u32>,
        #[arg(long)]
        json: bool,
    },

    /// Search the retained output rings of live sessions.
    Search {
        /// Regex pattern applied to each selected session's retained output.
        pattern: String,
        /// Session targets to search: `session-id` or `host/session-id`.
        /// Without any, the target daemon searches every live session.
        #[arg(long = "session", value_name = "TARGET", conflicts_with = "all_hosts")]
        sessions: Vec<Target>,
        /// Overall hit cap across the search.
        #[arg(long, value_parser = commands::session::parse_search_hit_cap)]
        max_hits: Option<u32>,
        /// Per-session hit cap.
        #[arg(long, value_parser = commands::session::parse_search_hit_cap)]
        max_hits_per_session: Option<u32>,
        /// Bounded search deadline in milliseconds.
        #[arg(long, value_parser = commands::session::parse_search_timeout_ms)]
        timeout_ms: Option<u32>,
        /// Search the sessions of every host the CLI can reach, one daemon at
        /// a time. Conflicts with `--session` and with `--host`.
        #[arg(long)]
        all_hosts: bool,
        /// Emit machine-readable JSON instead of human text.
        #[arg(long)]
        json: bool,
    },

    /// Wait for the next turn event of sessions, or for one bounded session change.
    ///
    /// Turn mode, the default (also with no flags at all): waits until one of
    /// the targets, all on one host, records a `turn_completed`,
    /// `turn_error`, `agent_blocked`, `approval_required`, or `exited` event newer than
    /// `--after` (or newer than the call), or until `--timeout` elapses (daemon
    /// default when omitted). Every result prints the per-target progress and
    /// the next cursor to pass as `--after`.
    ///
    /// Legacy mode, selected by any of `--state`, `--activity`,
    /// `--after-updated-at`, `--after-terminal-watermark`,
    /// `--after-output-offset`, `--worker-instance-id`, `--runtime-generation`,
    /// or `--timeout-ms`: waits up to 8000 ms for one target to match the
    /// predicates. It takes exactly one target and requires `--timeout-ms`.
    ///
    /// Both modes exit 0 for every completion reason, including a timeout, except a
    /// legacy wait the daemon ended for a reason this client does not know.
    #[command(group(
        clap::ArgGroup::new("legacy_wait")
            .multiple(true)
            .args([
                "worker_instance_id",
                "runtime_generation",
                "after_updated_at",
                "after_terminal_watermark",
                "after_output_offset",
                "states",
                "activities",
                "timeout_ms",
            ])
    ))]
    Wait {
        /// Session targets: `session-id`, a display name, or `host/session-id`.
        /// Every target must be on the same host; legacy mode takes one.
        #[arg(required = true, value_name = "TARGET")]
        target: Vec<Target>,
        /// Turn event kinds that end the wait, as a comma list or repeated
        /// flag. Defaults to every kind.
        #[arg(
            long,
            value_enum,
            value_delimiter = ',',
            value_name = "KIND",
            conflicts_with = "legacy_wait"
        )]
        until: Vec<commands::session::TurnKindArg>,
        /// Cursor of an earlier turn-mode result; only newer events end the wait.
        #[arg(
            long,
            value_name = "CURSOR",
            value_parser = commands::session::parse_turn_cursor,
            conflicts_with = "legacy_wait"
        )]
        after: Option<protocol::SessionTurnCursor>,
        /// Turn-mode wait duration with a unit: `ms`, `s`, `m`, or `h`, for
        /// example `90s` or `5m`. Omitted means the daemon default.
        #[arg(
            long,
            value_name = "DURATION",
            value_parser = commands::session::parse_turn_timeout,
            conflicts_with = "legacy_wait"
        )]
        timeout: Option<u32>,
        #[arg(
            long,
            alias = "runtime-id",
            requires_all = ["runtime_generation", "timeout_ms"]
        )]
        worker_instance_id: Option<String>,
        #[arg(long, requires_all = ["worker_instance_id", "timeout_ms"])]
        runtime_generation: Option<u64>,
        #[arg(long, requires = "timeout_ms")]
        after_updated_at: Option<String>,
        #[arg(long, requires = "timeout_ms")]
        after_terminal_watermark: Option<u64>,
        #[arg(long, requires = "timeout_ms")]
        after_output_offset: Option<u64>,
        #[arg(long = "state", value_parser = commands::session::parse_state_filter, requires = "timeout_ms")]
        states: Vec<protocol::SessionState>,
        #[arg(long = "activity", value_parser = commands::session::parse_activity_filter, requires = "timeout_ms")]
        activities: Vec<protocol::AgentActivity>,
        /// Legacy-mode wait duration in milliseconds, 1 to 8000.
        #[arg(long, value_parser = commands::session::parse_wait_timeout_ms)]
        timeout_ms: Option<u32>,
        #[arg(long)]
        json: bool,
    },

    /// Resume a stopped logical session.
    Resume {
        target: Target,
        /// Relaunch under the session's current host profile although the
        /// profile changed since the session was launched. Honored by the
        /// local daemon only.
        #[arg(long)]
        accept_profile_change: bool,
        #[arg(long)]
        json: bool,
    },

    /// Resize a managed session terminal.
    Resize {
        target: Target,
        #[arg(long)]
        cols: u16,
        #[arg(long)]
        rows: u16,
        #[arg(long)]
        json: bool,
    },

    /// Merge or clear owner-controlled session metadata.
    Metadata {
        target: Target,
        #[arg(long = "set", value_name = "key=value", value_parser = commands::session::parse_meta_pair)]
        set: Vec<(String, String)>,
        #[arg(long = "clear", value_name = "key")]
        clear: Vec<String>,
        #[arg(long)]
        json: bool,
    },

    /// Set or clear a session's display name.
    Rename {
        /// Session target: `session-id` or `local/session-id`.
        target: Target,
        /// New display name. Omit together with `--clear` to clear the name.
        #[arg(required_unless_present = "clear", conflicts_with = "clear")]
        name: Option<String>,
        /// Clear the display name instead of setting one.
        #[arg(long)]
        clear: bool,
        /// Emit machine-readable JSON instead of human text.
        #[arg(long)]
        json: bool,
    },

    /// Give a session a new parent. Owner only: a process inside a session
    /// gets `owner_only`. Needs a daemon that advertises
    /// `session_adopt_supported`.
    Adopt {
        /// The session that gets a new parent: `session-id` or
        /// `local/session-id`.
        target: Target,
        /// The session that becomes its parent, on the same host.
        new_parent: Target,
        /// Emit machine-readable JSON instead of human text.
        #[arg(long)]
        json: bool,
    },

    /// Show a unified diff of a session's worktree against its base.
    Diff {
        /// Session target: `session-id` or `local/session-id`.
        target: Target,
        /// Explicit base ref to diff against. Defaults to the worktree
        /// binding's recorded base branch, then the repository default.
        #[arg(long)]
        base: Option<String>,
        /// Emit the structured result as JSON instead of raw diff text.
        #[arg(long)]
        json: bool,
    },

    /// Run session retention maintenance.
    Retention {
        #[command(subcommand)]
        action: SessionRetentionAction,
    },
}

#[derive(Debug, Subcommand)]
enum SessionRetentionAction {
    /// Run one retention sweep now, applying the current policy TTLs.
    ///
    /// A manual sweep works whether or not automatic sweeps are enabled, and
    /// never exceeds the policy's own per-sweep removal cap.
    #[command(group(
        clap::ArgGroup::new("session_retention_mode")
            .required(true)
            .args(["dry_run", "apply"])
    ))]
    Sweep {
        /// Report the sessions the policy selects without removing them.
        #[arg(long, group = "session_retention_mode")]
        dry_run: bool,
        /// Remove the selected sessions, including their owned worktrees.
        #[arg(long, group = "session_retention_mode")]
        apply: bool,
        /// Maximum sessions to remove, capped by the policy limit.
        #[arg(long, value_name = "COUNT")]
        limit: Option<u32>,
        /// Sweep only the direct children of this session, including
        /// orphans that still name it. Needs a daemon that advertises
        /// `session_retention_selector_supported`.
        #[arg(long, value_name = "SESSION-ID", conflicts_with = "session")]
        spawned_by: Option<String>,
        /// Sweep only this session, by id. Repeatable. Needs a daemon that
        /// advertises `session_retention_selector_supported`.
        #[arg(long, value_name = "SESSION-ID", conflicts_with = "spawned_by")]
        session: Vec<String>,
        /// Emit machine-readable JSON instead of human text.
        #[arg(long)]
        json: bool,
    },
}

impl Commands {
    /// Whether the active command requested machine-readable `--json` output.
    ///
    /// Lets the top-level error sink render a failure in the same mode the
    /// command would have used on success. `attach` (raw stream) and `daemon
    /// start` (process control) have no `--json` and always report `false`.
    fn wants_json(&self) -> bool {
        match self {
            Commands::Doctor { json } | Commands::Health { json } | Commands::Status { json } => {
                *json
            }
            Commands::Session { action } => action.wants_json(),
            Commands::Integration { action } => action.wants_json(),
            Commands::Service { action } => action.wants_json(),
            Commands::Plugin { action } => action.wants_json(),
            Commands::Setup { action, json, .. } => {
                action.as_ref().map_or(*json, SetupAction::wants_json)
            }
            Commands::Host { action } => action.wants_json(),
            Commands::Notifications { action } => action.wants_json(),
            Commands::Project { action } => action.wants_json(),
            Commands::Assistant { action, args, .. } => {
                action.as_ref().map_or(args.json, |a| a.parts().1.json)
            }
            Commands::Subscribe { json } | Commands::AgentSkill { json } => *json,
            Commands::Prompt { action } => action.wants_json(),
            Commands::Attach { .. }
            | Commands::Bridge
            | Commands::Completions { .. }
            | Commands::Daemon { .. } => false,
        }
    }

    /// Whether the active command is a single-shot read, the only command class
    /// the read connect budget and the read deadline belong to.
    ///
    /// The own-overlay-name check runs before dispatch, so it spends the read
    /// budget only for these commands; every other command that names a host
    /// keeps the client defaults and is never cut at the read budget.
    fn uses_read_budget(&self) -> bool {
        match self {
            Commands::Health { .. } | Commands::Status { .. } => true,
            Commands::Session { action } => action.uses_read_budget(),
            Commands::Host { action } => action.uses_read_budget(),
            Commands::Notifications { action } => action.uses_read_budget(),
            Commands::Project { action } => action.uses_read_budget(),
            Commands::Attach { .. }
            | Commands::Bridge
            | Commands::Completions { .. }
            | Commands::AgentSkill { .. }
            | Commands::Doctor { .. }
            | Commands::Daemon { .. }
            | Commands::Service { .. }
            | Commands::Plugin { .. }
            | Commands::Subscribe { .. }
            | Commands::Integration { .. }
            | Commands::Setup { .. }
            | Commands::Prompt { .. }
            | Commands::Assistant { .. } => false,
        }
    }

    fn uses_all_hosts(&self) -> bool {
        match self {
            Commands::Notifications { action } => action.uses_all_hosts(),
            Commands::Session { action } => action.uses_all_hosts(),
            Commands::Attach { .. }
            | Commands::Bridge
            | Commands::Completions { .. }
            | Commands::AgentSkill { .. }
            | Commands::Doctor { .. }
            | Commands::Daemon { .. }
            | Commands::Service { .. }
            | Commands::Plugin { .. }
            | Commands::Health { .. }
            | Commands::Status { .. }
            | Commands::Subscribe { .. }
            | Commands::Integration { .. }
            | Commands::Setup { .. }
            | Commands::Host { .. }
            | Commands::Prompt { .. }
            | Commands::Project { .. }
            | Commands::Assistant { .. } => false,
        }
    }
}

impl SessionAction {
    /// Whether the command targets every reachable daemon instead of one.
    fn uses_all_hosts(&self) -> bool {
        match self {
            SessionAction::List { all_hosts, .. } | SessionAction::Search { all_hosts, .. } => {
                *all_hosts
            }
            _ => false,
        }
    }

    /// Whether the command is a single-shot read.
    fn uses_read_budget(&self) -> bool {
        matches!(
            self,
            SessionAction::List { .. }
                | SessionAction::Inspect { .. }
                | SessionAction::Screen { .. }
                | SessionAction::Detection { .. }
        )
    }
}

impl ProjectAction {
    /// Whether the command is a single-shot read.
    fn uses_read_budget(&self) -> bool {
        matches!(self, ProjectAction::List { .. })
    }

    fn wants_json(&self) -> bool {
        match self {
            ProjectAction::List { json, .. }
            | ProjectAction::Candidates { json, .. }
            | ProjectAction::Add { json, .. }
            | ProjectAction::Show { json, .. }
            | ProjectAction::Rename { json, .. }
            | ProjectAction::Rm { json, .. }
            | ProjectAction::Prompt { json, .. }
            | ProjectAction::Action { json, .. }
            | ProjectAction::Actions { json, .. } => *json,
        }
    }
}

impl SetupAction {
    fn wants_json(&self) -> bool {
        match self {
            SetupAction::Completions { json, .. } | SetupAction::Config { json, .. } => *json,
        }
    }
}

impl HostAction {
    fn wants_json(&self) -> bool {
        match self {
            HostAction::Discover { json, .. }
            | HostAction::List { json, .. }
            | HostAction::Inspect { json, .. }
            | HostAction::Command {
                action: HostCommandAction::Run { json, .. },
            } => *json,
            HostAction::Governance { action } => action.wants_json(),
        }
    }

    /// Whether the command is a single-shot read.
    fn uses_read_budget(&self) -> bool {
        matches!(
            self,
            HostAction::Inspect { .. }
                | HostAction::Governance {
                    action: HostGovernanceAction::Inspect { .. },
                }
        )
    }
}

impl HostGovernanceAction {
    fn wants_json(&self) -> bool {
        match self {
            Self::Inspect { json, .. } => *json,
        }
    }
}

impl NotificationsAction {
    fn wants_json(&self) -> bool {
        match self {
            NotificationsAction::List { json, .. } | NotificationsAction::Watch { json, .. } => {
                *json
            }
        }
    }

    fn uses_all_hosts(&self) -> bool {
        match self {
            NotificationsAction::List { all_hosts, .. }
            | NotificationsAction::Watch { all_hosts, .. } => *all_hosts,
        }
    }

    /// Whether the command is a single-shot read.
    fn uses_read_budget(&self) -> bool {
        matches!(self, NotificationsAction::List { .. })
    }
}

impl SessionAction {
    fn wants_json(&self) -> bool {
        match self {
            SessionAction::New { json, .. }
            | SessionAction::List { json, .. }
            | SessionAction::Inspect { json, .. }
            | SessionAction::Stop { json, .. }
            | SessionAction::Rm { json, .. }
            | SessionAction::Input { json, .. }
            | SessionAction::Screen { json, .. }
            | SessionAction::Detection { json, .. }
            | SessionAction::Read { json, .. }
            | SessionAction::Output { json, .. }
            | SessionAction::Search { json, .. }
            | SessionAction::Wait { json, .. }
            | SessionAction::Resume { json, .. }
            | SessionAction::Resize { json, .. }
            | SessionAction::Metadata { json, .. }
            | SessionAction::Rename { json, .. }
            | SessionAction::Adopt { json, .. }
            | SessionAction::Diff { json, .. } => *json,
            SessionAction::Retention { action } => action.wants_json(),
        }
    }
}

impl SessionRetentionAction {
    fn wants_json(&self) -> bool {
        match self {
            SessionRetentionAction::Sweep { json, .. } => *json,
        }
    }
}

impl IntegrationAction {
    fn wants_json(&self) -> bool {
        match self {
            IntegrationAction::Install { json, .. }
            | IntegrationAction::Status { json, .. }
            | IntegrationAction::Doctor { json, .. }
            | IntegrationAction::Update { json, .. }
            | IntegrationAction::Uninstall { json, .. } => *json,
        }
    }
}

fn run_integration_hermes_action(
    action: commands::integration::HermesAction,
    agent: commands::integration::HookAgentArg,
    options: &commands::integration::HermesOptions,
    json: bool,
) -> Result<ExitCode, CliError> {
    if agent != commands::integration::HookAgentArg::Hermes {
        return Err(commands::integration::unsupported_action(Some(agent)));
    }
    let healthy = commands::integration::run_hermes(action, options, json)?;
    Ok(if healthy {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

impl PromptAction {
    fn wants_json(&self) -> bool {
        match self {
            PromptAction::Render { .. } => false,
            PromptAction::Link { json, .. } => *json,
        }
    }
}

pub async fn run_cli() -> ExitCode {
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
    // Box the large dispatch future so this entrypoint future stays small.
    match Box::pin(run(cli)).await {
        Ok(code) => code,
        Err(err) => {
            error::render(&err, json);
            error::failure_exit_code(&err)
        }
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "flat one-arm-per-subcommand dispatch match; splitting would only scatter it"
)]
async fn run(cli: Cli) -> Result<ExitCode, CliError> {
    let global_host = cli.host;

    match cli.command {
        Commands::Attach { target, take } => {
            let paths = Paths::resolve()?;
            let host = effective_host(&global_host, Some(&target));
            // Box the large attach future to keep this dispatch arm small.
            Box::pin(commands::attach::run_attach(&host, &paths, &target, take)).await?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Bridge => {
            // The bridge is local by definition; a remote `--host` would make
            // this machine's socket answer for another one.
            if !crate::target::is_local_host(&global_host) {
                return Err(crate::error::CliError::LocalOnlyCommand {
                    command: "bridge",
                    host: global_host.clone(),
                });
            }
            let paths = Paths::resolve()?;
            commands::bridge::run(&paths).await?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Completions { shell, dynamic } => {
            completion::run(shell, dynamic)?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::AgentSkill { json } => {
            // Purely local and host-independent: the skill bytes are embedded at
            // compile time, so the global `--host` flag is deliberately ignored
            // and nothing is resolved from disk or the network.
            commands::agent_skill::run(json)?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Doctor { json } => {
            // Doctor is purely a local environment check; it ignores `--host`.
            let paths = Paths::resolve()?;
            let healthy = commands::doctor::run(&paths, json).await?;
            Ok(if healthy {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        Commands::Daemon { action } => match action {
            // Starting the daemon is inherently local (this machine's process).
            DaemonAction::Start {
                detach,
                dev_subprocess,
            } => {
                let mode = if dev_subprocess {
                    commands::daemon::Mode::DevSubprocess
                } else {
                    commands::daemon::Mode::Service
                };
                commands::daemon::start(detach, mode)?;
                Ok(ExitCode::SUCCESS)
            }
        },
        Commands::Service { action } => {
            // Service management is inherently local; `--host` is ignored.
            commands::service::run(action).await
        }
        Commands::Plugin { action } => {
            // Package lifecycle is local-only; the global `--host` is checked,
            // not ignored.
            commands::plugin::run(action, &global_host).await
        }
        Commands::Health { json } | Commands::Status { json } => {
            let paths = Paths::resolve()?;
            let host = effective_host(&global_host, None);
            commands::health::run(&host, &paths, json).await?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Session { action } => {
            let paths = Paths::resolve()?;
            // A retention sweep can complete with a partial failure, which only a
            // non-zero status makes visible to a cron job or health check.
            let mut exit = ExitCode::SUCCESS;
            match action {
                SessionAction::New {
                    agent,
                    name,
                    cwd,
                    cols,
                    rows,
                    project,
                    repo,
                    branch,
                    base_branch,
                    from_remote,
                    reset_diverged,
                    fetch_ref,
                    fetch_commit,
                    opt,
                    no_repo_hooks,
                    input,
                    input_stdin,
                    input_ack_timeout_ms,
                    request_timeout_ms,
                    request_id,
                    meta,
                    yes,
                    json,
                } => {
                    let host = effective_host(&global_host, None);
                    let input = if input_stdin {
                        commands::session::require_confirmation_for_stdin_input(&host, yes)?;
                        Some(commands::session::read_stdin_input()?)
                    } else {
                        input
                    };
                    commands::session::run_new(
                        &host,
                        &paths,
                        commands::session::NewArgs {
                            agent,
                            name,
                            cwd,
                            cols,
                            rows,
                            project,
                            repo,
                            branch,
                            base_branch,
                            from_remote,
                            reset_diverged,
                            // Clap `requires` enforces the pair, so a missing half
                            // can only mean neither flag was passed.
                            fetch_ref: fetch_ref.zip(fetch_commit).map(|(source_ref, commit)| {
                                protocol::FetchRefRequest { source_ref, commit }
                            }),
                            // Checked before any connection is dialed.
                            agent_options: commands::session::agent_option_map(opt)?,
                            skip_repo_hooks: no_repo_hooks,
                            input,
                            input_ack_timeout_ms,
                            request_timeout_ms,
                            request_id,
                            meta,
                        },
                        json,
                        yes,
                    )
                    .await?;
                }
                SessionAction::List {
                    json,
                    quiet,
                    mut filters,
                    metadata_eq,
                    metadata_has,
                    spawned_by,
                    top_level,
                    tree,
                    all_hosts,
                } => {
                    filters.extend(spawned_by.map(commands::session::ListFilter::SpawnedBy));
                    filters.extend(top_level.then_some(commands::session::ListFilter::TopLevel));
                    filters.extend(metadata_eq.into_iter().map(|(key, value)| {
                        commands::session::ListFilter::MetadataEq { key, value }
                    }));
                    filters.extend(
                        metadata_has
                            .into_iter()
                            .map(|key| commands::session::ListFilter::MetadataHas { key }),
                    );
                    let host = effective_host(&global_host, None);
                    let output_mode = if quiet {
                        commands::session::ListOutputMode::Quiet
                    } else if json {
                        commands::session::ListOutputMode::Json
                    } else if tree {
                        commands::session::ListOutputMode::Tree
                    } else {
                        commands::session::ListOutputMode::Human
                    };
                    commands::session::run_list(&host, &paths, &filters, output_mode, all_hosts)
                        .await?;
                }
                SessionAction::Inspect { target, json } => {
                    let host = effective_host(&global_host, Some(&target));
                    let host = client::PinnedHost::resolve_read(&host, &paths).await?;
                    let target =
                        commands::session::resolve_target_pinned_read(&host, &paths, &target)
                            .await?;
                    commands::session::run_inspect(&host, &paths, &target, json).await?;
                }
                SessionAction::Stop { target, json } => {
                    let host = effective_host(&global_host, Some(&target));
                    let host = client::PinnedHost::resolve(&host).await?;
                    let target =
                        commands::session::resolve_target_pinned(&host, &paths, &target).await?;
                    commands::session::ensure_lifecycle_allowed(&host, &paths, &target, "stop")
                        .await?;
                    commands::session::run_stop(&host, &paths, &target, json).await?;
                }
                SessionAction::Rm {
                    target,
                    accept_unconfirmed_cleanup,
                    with_children,
                    json,
                } => {
                    let host = effective_host(&global_host, Some(&target));
                    let host = client::PinnedHost::resolve(&host).await?;
                    let target =
                        commands::session::resolve_target_pinned(&host, &paths, &target).await?;
                    commands::session::ensure_lifecycle_allowed(&host, &paths, &target, "remove")
                        .await?;
                    if !commands::session::run_remove(
                        &host,
                        &paths,
                        &target,
                        accept_unconfirmed_cleanup,
                        with_children,
                        json,
                    )
                    .await?
                    {
                        exit = ExitCode::FAILURE;
                    }
                }
                SessionAction::Input {
                    target,
                    text,
                    input_stdin,
                    wait_until,
                    timeout_ms,
                    json,
                } => {
                    let host = effective_host(&global_host, Some(&target));
                    let text = if input_stdin {
                        commands::session::read_stdin_input()?
                    } else {
                        text.expect("clap requires positional text or --stdin")
                    };
                    let host = client::PinnedHost::resolve(&host).await?;
                    let target =
                        commands::session::resolve_target_pinned(&host, &paths, &target).await?;
                    commands::session::run_input(
                        &host,
                        &paths,
                        &target,
                        &text,
                        &wait_until,
                        timeout_ms,
                        json,
                    )
                    .await?;
                }
                SessionAction::Screen { target, json } => {
                    let host = effective_host(&global_host, Some(&target));
                    let host = client::PinnedHost::resolve_read(&host, &paths).await?;
                    let target =
                        commands::session::resolve_target_pinned_read(&host, &paths, &target)
                            .await?;
                    commands::session::run_screen(&host, &paths, &target, json).await?;
                }
                SessionAction::Detection { target, json } => {
                    let host = effective_host(&global_host, Some(&target));
                    let host = client::PinnedHost::resolve_read(&host, &paths).await?;
                    let target =
                        commands::session::resolve_target_pinned_read(&host, &paths, &target)
                            .await?;
                    commands::session::run_detection(&host, &paths, &target, json).await?;
                }
                SessionAction::Read {
                    target,
                    source,
                    lines,
                    format,
                    json,
                } => {
                    let host = effective_host(&global_host, Some(&target));
                    let host = client::PinnedHost::resolve(&host).await?;
                    let target =
                        commands::session::resolve_target_pinned(&host, &paths, &target).await?;
                    commands::session::run_read(
                        &host,
                        &paths,
                        &target,
                        commands::session::ReadArgs {
                            source,
                            lines,
                            format,
                        },
                        json,
                    )
                    .await?;
                }
                SessionAction::Output {
                    target,
                    worker_instance_id,
                    runtime_generation,
                    after_offset,
                    max_bytes,
                    wait_ms,
                    json,
                } => {
                    let host = effective_host(&global_host, Some(&target));
                    commands::session::run_output(
                        &host,
                        &paths,
                        &target,
                        commands::session::OutputArgs {
                            worker_instance_id,
                            runtime_generation,
                            after_offset,
                            max_bytes,
                            wait_ms,
                        },
                        json,
                    )
                    .await?;
                }
                SessionAction::Search {
                    pattern,
                    sessions,
                    max_hits,
                    max_hits_per_session,
                    timeout_ms,
                    all_hosts,
                    json,
                } => {
                    commands::session::run_search(
                        &global_host,
                        &paths,
                        &pattern,
                        sessions,
                        commands::session::SearchArgs {
                            max_hits,
                            max_hits_per_session,
                            timeout_ms,
                        },
                        all_hosts,
                        json,
                    )
                    .await?;
                }
                SessionAction::Wait {
                    target,
                    until,
                    after,
                    timeout,
                    worker_instance_id,
                    runtime_generation,
                    after_updated_at,
                    after_terminal_watermark,
                    after_output_offset,
                    states,
                    activities,
                    timeout_ms,
                    json,
                } => {
                    // `run_cli` already rejected targets on different hosts, so
                    // the first target selects the host of every target.
                    let host = effective_host(&global_host, target.first());
                    // Every legacy flag requires `--timeout-ms`, so its presence
                    // alone selects legacy mode.
                    if let Some(timeout_ms) = timeout_ms {
                        // `run_cli` rejects this as a usage error first; the
                        // check keeps the dispatch total without a panic.
                        let [target] = target.as_slice() else {
                            return Err(CliError::InvalidObservation {
                                detail: LEGACY_WAIT_SINGLE_TARGET.to_owned(),
                            });
                        };
                        commands::session::run_wait(
                            &host,
                            &paths,
                            target,
                            commands::session::WaitArgs {
                                worker_instance_id,
                                runtime_generation,
                                after_updated_at,
                                after_terminal_watermark,
                                after_output_offset,
                                states,
                                activities,
                                timeout_ms,
                            },
                            json,
                        )
                        .await?;
                    } else {
                        commands::session::run_wait_turn(
                            &host,
                            &paths,
                            &target,
                            commands::session::TurnWaitArgs {
                                until,
                                after,
                                timeout_ms: timeout,
                            },
                            json,
                        )
                        .await?;
                    }
                }
                SessionAction::Resume {
                    target,
                    accept_profile_change,
                    json,
                } => {
                    let host = effective_host(&global_host, Some(&target));
                    let host = client::PinnedHost::resolve(&host).await?;
                    let target =
                        commands::session::resolve_target_pinned(&host, &paths, &target).await?;
                    commands::session::run_resume(
                        &host,
                        &paths,
                        &target,
                        accept_profile_change,
                        json,
                    )
                    .await?;
                }
                SessionAction::Resize {
                    target,
                    cols,
                    rows,
                    json,
                } => {
                    let host = effective_host(&global_host, Some(&target));
                    let host = client::PinnedHost::resolve(&host).await?;
                    let target =
                        commands::session::resolve_target_pinned(&host, &paths, &target).await?;
                    commands::session::run_resize(&host, &paths, &target, cols, rows, json).await?;
                }
                SessionAction::Metadata {
                    target,
                    set,
                    clear,
                    json,
                } => {
                    let host = effective_host(&global_host, Some(&target));
                    let host = client::PinnedHost::resolve(&host).await?;
                    let target =
                        commands::session::resolve_target_pinned(&host, &paths, &target).await?;
                    let mut metadata = std::collections::BTreeMap::new();
                    for (key, value) in set {
                        if metadata.insert(key.clone(), Some(value)).is_some() {
                            return Err(CliError::DuplicateMetaKey { key });
                        }
                    }
                    for key in clear {
                        if metadata.insert(key.clone(), None).is_some() {
                            return Err(CliError::DuplicateMetaKey { key });
                        }
                    }
                    commands::session::run_metadata(&host, &paths, &target, metadata, json).await?;
                }
                SessionAction::Rename {
                    target,
                    name,
                    clear,
                    json,
                } => {
                    let host = effective_host(&global_host, Some(&target));
                    let host = client::PinnedHost::resolve(&host).await?;
                    let target =
                        commands::session::resolve_target_pinned(&host, &paths, &target).await?;
                    // `--clear` (or no name) clears it; a positional name sets it.
                    let new_name = if clear { None } else { name };
                    commands::session::run_rename(&host, &paths, &target, new_name, json).await?;
                }
                SessionAction::Adopt {
                    target,
                    new_parent,
                    json,
                } => {
                    let host = effective_host(&global_host, Some(&target));
                    let host = client::PinnedHost::resolve(&host).await?;
                    let target =
                        commands::session::resolve_target_pinned(&host, &paths, &target).await?;
                    let new_parent =
                        commands::session::resolve_target_pinned(&host, &paths, &new_parent)
                            .await?;
                    commands::session::run_adopt(&host, &paths, &target, &new_parent, json).await?;
                }
                SessionAction::Diff { target, base, json } => {
                    let host = effective_host(&global_host, Some(&target));
                    let host = client::PinnedHost::resolve(&host).await?;
                    let target =
                        commands::session::resolve_target_pinned(&host, &paths, &target).await?;
                    commands::session::run_diff(&host, &paths, &target, base, json).await?;
                }
                SessionAction::Retention { action } => match action {
                    SessionRetentionAction::Sweep {
                        dry_run,
                        apply,
                        limit,
                        spawned_by,
                        session,
                        json,
                    } => {
                        let host = effective_host(&global_host, None);
                        if !commands::session::run_retention_sweep(
                            &host,
                            &paths,
                            commands::session::SweepArgs {
                                dry_run,
                                apply,
                                limit,
                                spawned_by,
                                session,
                            },
                            json,
                        )
                        .await?
                        {
                            exit = ExitCode::FAILURE;
                        }
                    }
                },
            }
            Ok(exit)
        }
        Commands::Subscribe { .. } => {
            // `json` is intentionally not read here: the daemon's event stream is
            // already NDJSON, so success output is the same with or without the
            // flag. It still governs error rendering through `wants_json` above.
            let paths = Paths::resolve()?;
            let host = effective_host(&global_host, None);
            let client = crate::client::Client::connect(&host, &paths).await?;
            let request = Request::new(
                commands::request_id(method::SUBSCRIBE),
                method::SUBSCRIBE,
                serde_json::Value::Null,
            )
            .map_err(pohunek_client::ClientError::from)?;
            let mut subscription = client.into_sdk().subscribe(&request).await?;
            while let Some(line) = subscription.next_line().await? {
                println!("{line}");
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::Integration { action } => {
            match action {
                IntegrationAction::Install {
                    agent,
                    home,
                    hermes,
                    skill,
                    json,
                } => {
                    let home = commands::integration::HomeSelectionArgs::from(home);
                    let hermes = commands::integration::HermesOptions::from(hermes);
                    match agent {
                        Some(commands::integration::HookAgentArg::Hermes) => {
                            if skill {
                                return Err(commands::integration::skill_unsupported_for_hermes());
                            }
                            home.refuse_for_hermes()?;
                            commands::integration::run_hermes(
                                commands::integration::HermesAction::Install,
                                &hermes,
                                json,
                            )?;
                        }
                        _ if hermes.is_explicit() => {
                            return Err(commands::integration::hermes_options_require_hermes());
                        }
                        agent => {
                            // Codex and Claude hook installation remains a local daemon
                            // operation and retains its existing request and output shape.
                            let paths = Paths::resolve()?;
                            let installed = commands::integration::run_install(
                                &paths, agent, &home, skill, json,
                            )
                            .await?;
                            if !installed {
                                return Ok(ExitCode::FAILURE);
                            }
                        }
                    }
                }
                IntegrationAction::Status {
                    agent,
                    home,
                    hermes,
                    json,
                } => {
                    let home = commands::integration::HomeSelectionArgs::from(home);
                    let hermes = commands::integration::HermesOptions::from(hermes);
                    if agent == Some(commands::integration::HookAgentArg::Hermes) {
                        home.refuse_for_hermes()?;
                        return run_integration_hermes_action(
                            commands::integration::HermesAction::Status,
                            commands::integration::HookAgentArg::Hermes,
                            &hermes,
                            json,
                        );
                    }
                    if hermes.is_explicit() {
                        return Err(commands::integration::hermes_options_require_hermes());
                    }
                    let paths = Paths::resolve()?;
                    let host = effective_host(&global_host, None);
                    commands::integration::run_status(&host, &paths, agent, &home, json).await?;
                    return Ok(ExitCode::SUCCESS);
                }
                IntegrationAction::Doctor {
                    agent,
                    home,
                    hermes,
                    json,
                } => {
                    let home = commands::integration::HomeSelectionArgs::from(home);
                    let hermes = commands::integration::HermesOptions::from(hermes);
                    if agent == Some(commands::integration::HookAgentArg::Hermes) {
                        home.refuse_for_hermes()?;
                        return run_integration_hermes_action(
                            commands::integration::HermesAction::Doctor,
                            commands::integration::HookAgentArg::Hermes,
                            &hermes,
                            json,
                        );
                    }
                    if hermes.is_explicit() {
                        return Err(commands::integration::hermes_options_require_hermes());
                    }
                    let paths = Paths::resolve()?;
                    let host = effective_host(&global_host, None);
                    let healthy =
                        commands::integration::run_doctor(&host, &paths, agent, &home, json)
                            .await?;
                    return Ok(if healthy {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::FAILURE
                    });
                }
                IntegrationAction::Update {
                    agent,
                    home,
                    hermes,
                    skill,
                    json,
                } => {
                    let home = commands::integration::HomeSelectionArgs::from(home);
                    if agent == commands::integration::HookAgentArg::Hermes {
                        if skill {
                            return Err(commands::integration::skill_unsupported_for_hermes());
                        }
                        home.refuse_for_hermes()?;
                        return run_integration_hermes_action(
                            commands::integration::HermesAction::Update,
                            agent,
                            &hermes.into(),
                            json,
                        );
                    }
                    if !skill {
                        return Err(commands::integration::unsupported_action(Some(agent)));
                    }
                    // Refreshing the skill rewrites this machine's agent homes, so
                    // it is a local daemon operation regardless of `--host`; a
                    // re-install is idempotent for the hooks of the same home.
                    let paths = Paths::resolve()?;
                    let installed =
                        commands::integration::run_install(&paths, Some(agent), &home, true, json)
                            .await?;
                    if !installed {
                        return Ok(ExitCode::FAILURE);
                    }
                }
                IntegrationAction::Uninstall {
                    agent,
                    home,
                    hermes,
                    skill,
                    json,
                } => {
                    let home = commands::integration::HomeSelectionArgs::from(home);
                    let hermes = commands::integration::HermesOptions::from(hermes);
                    if agent == commands::integration::HookAgentArg::Hermes {
                        if skill {
                            return Err(commands::integration::skill_unsupported_for_hermes());
                        }
                        home.refuse_for_hermes()?;
                        return run_integration_hermes_action(
                            commands::integration::HermesAction::Uninstall,
                            agent,
                            &hermes,
                            json,
                        );
                    }
                    if hermes.is_explicit() {
                        return Err(commands::integration::hermes_options_require_hermes());
                    }
                    // Removing hooks edits this machine's agent config dirs, so it
                    // is always a local daemon operation regardless of `--host`.
                    let paths = Paths::resolve()?;
                    let removed =
                        commands::integration::run_uninstall(&paths, agent, &home, skill, json)
                            .await?;
                    if !removed {
                        return Ok(ExitCode::FAILURE);
                    }
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::Setup {
            action,
            yes,
            json,
            dry_run,
            hooks,
            index_url,
        } => {
            // Setup is purely local: it configures this machine. It ignores `--host`.
            let paths = Paths::resolve()?;
            match action {
                None => {
                    commands::setup_host::run(yes, json, dry_run, &hooks, index_url.as_deref())
                        .await?;
                }
                Some(SetupAction::Completions {
                    shell,
                    dynamic,
                    json,
                }) => {
                    completion::install(&paths, shell, dynamic, json)?;
                }
                Some(SetupAction::Config { force, json }) => {
                    commands::setup::run_config(&paths, force, json)?;
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::Host { action } => match action {
            // Discovery is local overlay state plus the CLI cache; no local
            // daemon connection is needed.
            HostAction::Discover { refresh, json } => {
                commands::host::run_discover(refresh, json).await?;
                Ok(ExitCode::SUCCESS)
            }
            HostAction::List { refresh, json } => {
                commands::host::run_list(refresh, json).await?;
                Ok(ExitCode::SUCCESS)
            }
            HostAction::Inspect { host, json } => {
                // `inspect` uses its positional host arg, not the global flag.
                let paths = Paths::resolve()?;
                commands::host::run_inspect(&host, &paths, json).await?;
                Ok(ExitCode::SUCCESS)
            }
            HostAction::Governance {
                action: HostGovernanceAction::Inspect { host, json },
            } => {
                let paths = Paths::resolve()?;
                commands::host::run_governance_inspect(&host, &paths, json).await?;
                Ok(ExitCode::SUCCESS)
            }
            HostAction::Command {
                action:
                    HostCommandAction::Run {
                        host,
                        package,
                        command,
                        timeout_ms,
                        max_output_bytes,
                        json,
                    },
            } => {
                let paths = Paths::resolve()?;
                let params = protocol::CommandRunParams {
                    package,
                    command,
                    timeout_ms,
                    max_output_bytes,
                };
                commands::host::run_command(&host, params, &paths, json).await
            }
        },
        Commands::Notifications { action } => {
            let paths = Paths::resolve()?;
            let host = effective_host(&global_host, None);
            match action {
                NotificationsAction::List {
                    all_hosts,
                    unread,
                    status,
                    kind,
                    severity,
                    agent,
                    provider,
                    session,
                    limit,
                    cursor,
                    json,
                } => {
                    commands::notifications::run_list(
                        &host,
                        &paths,
                        commands::notifications::ListFilters {
                            unread,
                            status,
                            kind,
                            severity,
                            provider,
                            agent,
                            session,
                            limit,
                            cursor,
                        },
                        all_hosts,
                        json,
                    )
                    .await?;
                }
                NotificationsAction::Watch {
                    all_hosts,
                    unread,
                    status,
                    kind,
                    session,
                    json,
                } => {
                    commands::notifications::run_watch(
                        &host,
                        &paths,
                        commands::notifications::WatchFilters {
                            unread,
                            status,
                            kind,
                            session,
                        },
                        all_hosts,
                        json,
                    )
                    .await?;
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::Prompt { action } => {
            match action {
                PromptAction::Render {
                    provider,
                    item_id,
                    template_file,
                } => {
                    let rendered =
                        commands::prompt::render_prompt(provider, &item_id, &template_file)?;
                    print!("{rendered}");
                }
                PromptAction::Link {
                    provider,
                    item_id,
                    url,
                    ..
                } => {
                    let output = commands::prompt::link_metadata(provider, &item_id, &url)?;
                    print!("{output}");
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::Project { action } => {
            // Projects are per-host; references resolve daemon-side, so the whole
            // surface routes through the effective host like `session`.
            let paths = Paths::resolve()?;
            let host = effective_host(&global_host, None);
            match action {
                ProjectAction::List { filters, json } => {
                    commands::project::run_list(&host, &paths, &filters, json).await?;
                }
                ProjectAction::Candidates { sources, json } => {
                    commands::project::run_candidates(&host, &paths, sources, json).await?;
                }
                ProjectAction::Add {
                    path,
                    name,
                    base_branch,
                    json,
                } => {
                    commands::project::run_add(&host, &paths, path, name, base_branch, json)
                        .await?;
                }
                ProjectAction::Show { reference, json } => {
                    commands::project::run_show(&host, &paths, &reference, json).await?;
                }
                ProjectAction::Rename {
                    reference,
                    name,
                    json,
                } => {
                    commands::project::run_rename(&host, &paths, &reference, &name, json).await?;
                }
                ProjectAction::Rm {
                    reference,
                    prune_worktrees,
                    json,
                } => {
                    commands::project::run_rm(&host, &paths, &reference, prune_worktrees, json)
                        .await?;
                }
                ProjectAction::Prompt {
                    reference,
                    name,
                    json,
                } => {
                    commands::project::run_prompt(&host, &paths, &reference, &name, json).await?;
                }
                ProjectAction::Action {
                    reference,
                    name,
                    json,
                } => {
                    commands::project::run_action(&host, &paths, &reference, &name, json).await?;
                }
                ProjectAction::Actions { reference, json } => {
                    commands::project::run_actions(&host, &paths, &reference, json).await?;
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::Assistant {
            action,
            intent,
            args,
        } => {
            let paths = Paths::resolve()?;
            let opts = resolve_assistant_options(&global_host, action.as_ref(), intent, args)?;
            commands::assistant::run(opts, &paths).await?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// Collapse the assistant CLI surface (default form or intent wrapper) into the
/// single internal launch model. Wrappers only set the intent; the default form
/// uses `--intent` (defaulting to `help`).
/// Resolve the launch options of one `assistant` invocation.
///
/// A `--request-stdin` request is read here, before the target is validated
/// or any daemon is started or dialed, so a refused request touches nothing.
///
/// # Errors
///
/// Returns [`CliError`] for an empty or invalid stdin request and for a
/// repeated `--meta` key.
fn resolve_assistant_options(
    global_host: &str,
    action: Option<&AssistantAction>,
    intent: Option<commands::assistant::Intent>,
    default_args: AssistantArgs,
) -> Result<commands::assistant::AssistantOptions, CliError> {
    use commands::assistant::Intent;

    let (intent, args) = match action {
        Some(wrapper) => {
            let (intent, args) = wrapper.parts();
            (intent, args.clone())
        }
        None => (intent.unwrap_or(Intent::Help), default_args),
    };

    let request = if args.request_stdin {
        Some(commands::assistant::read_stdin_request()?)
    } else if args.request.is_empty() {
        None
    } else {
        Some(args.request.join(" "))
    };

    Ok(commands::assistant::AssistantOptions {
        intent,
        request,
        request_from_stdin: args.request_stdin,
        request_timeout_ms: args.request_timeout_ms,
        request_id: args.request_id,
        metadata: commands::session::parse_meta_pairs(&args.meta)?,
        agent: args.agent,
        host: effective_host(global_host, None),
        project: args.project,
        repo: args.repo,
        branch: args.branch,
        base_branch: args.base_branch,
        from_remote: args.from_remote,
        reset_diverged: args.reset_diverged,
        yes: args.yes,
        json: args.json,
        print_prompt: args.print_prompt,
        no_snapshot: args.no_snapshot,
        no_start_daemon: args.no_start_daemon,
    })
}

/// Resolve the effective host for a command.
///
/// A positional [`Target`]'s host (when present) wins over the global `--host`
/// flag; otherwise the global flag is used. `None` (no target) means "use the
/// global flag" (commands that take only the flag). The returned string is the
/// host name the transport selects on (`local`, or an overlay peer name).
#[must_use]
fn effective_host(global: &str, target: Option<&Target>) -> String {
    match target.and_then(|t| t.host.as_deref()) {
        Some(host) => host.to_owned(),
        None => global.to_owned(),
    }
}

/// Every host the parsed command will select: the effective host of each
/// target, a positional host, or the global `--host` flag where the command
/// reads it. A flag that the command ignores, or that each explicit target
/// host overrides, contributes nothing.
fn command_line_hosts(cli: &Cli) -> Vec<&str> {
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
        | Commands::Health { .. }
        | Commands::Status { .. }
        | Commands::Subscribe { .. }
        | Commands::Integration { .. }
        | Commands::Notifications { .. }
        | Commands::Project { .. }
        | Commands::Assistant { .. } => vec![global],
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

/// The host `target` selects: its own host, or the global `--host`.
fn target_host<'a>(target: &'a Target, global: &'a str) -> &'a str {
    target.host.as_deref().unwrap_or(global)
}

/// Usage message for a legacy `session wait` with several targets.
const LEGACY_WAIT_SINGLE_TARGET: &str = "a legacy `session wait` (any of --state, --activity, \
     --after-updated-at, --after-terminal-watermark, --after-output-offset, \
     --worker-instance-id, --runtime-generation, --timeout-ms) takes exactly one target; \
     drop the legacy flags to wait for turn events of several sessions";

/// Rejects the `session wait` target lists clap cannot express, before any
/// request: several targets in legacy mode, and targets on different hosts.
///
/// A turn wait is one daemon request, so all of its targets must resolve to
/// the same effective host; waiting across hosts is a client-side concern.
fn session_wait_usage_error(cli: &Cli) -> Option<clap::Error> {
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
fn setup_dry_run_usage_error(cli: &Cli) -> Option<clap::Error> {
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
fn usage_conflict(message: impl std::fmt::Display) -> clap::Error {
    clap::Error::raw(
        clap::error::ErrorKind::ArgumentConflict,
        format!("{message}\n"),
    )
}

fn parse_prompt_provider(value: &str) -> Result<pohunek_prompt::Provider, String> {
    value
        .parse()
        .map_err(|err: pohunek_prompt::Error| err.to_string())
}

fn args_request_host(args: &[std::ffi::OsString]) -> bool {
    let host_flag = std::ffi::OsStr::new("--host");
    let end_of_opts = std::ffi::OsStr::new("--");
    args.iter()
        .skip(1)
        .take_while(|arg| arg.as_os_str() != end_of_opts)
        .any(|arg| arg.as_os_str() == host_flag || arg.to_string_lossy().starts_with("--host="))
}

#[cfg(test)]
mod tests {
    use crate as pohunek_cli;

    use super::*;

    #[test]
    fn command_tree_is_internally_consistent() {
        // clap validates `conflicts_with`/`requires` id references (and other
        // structural invariants) in `debug_assert`; a typo'd reference panics
        // here rather than at runtime.
        pohunek_cli::command().debug_assert();
    }

    #[test]
    fn integration_parses_explicit_hermes_install_policy() {
        let cli = Cli::try_parse_from([
            "pohunek",
            "integration",
            "install",
            "--agent",
            "hermes",
            "--hermes-profile",
            "default",
            "--access-mode",
            "read_only",
            "--allow-host",
            "local",
            "--tool-timeout-ms",
            "8000",
            "--max-output-bytes",
            "262144",
            "--max-screen-bytes",
            "65536",
            "--max-concurrency",
            "1",
            "--json",
        ])
        .expect("parse explicit Hermes install");

        match cli.command {
            Commands::Integration {
                action:
                    IntegrationAction::Install {
                        agent: Some(commands::integration::HookAgentArg::Hermes),
                        hermes,
                        json,
                        ..
                    },
            } => {
                assert_eq!(hermes.hermes_profile.as_deref(), Some("default"));
                assert_eq!(hermes.allow_host, ["local"]);
                assert_eq!(hermes.tool_timeout_ms, Some(8_000));
                assert_eq!(hermes.max_output_bytes, Some(262_144));
                assert_eq!(hermes.max_screen_bytes, Some(65_536));
                assert_eq!(hermes.max_concurrency, Some(1));
                assert!(json);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn integration_parses_explicit_hermes_update_policy_bounds() {
        let cli = Cli::try_parse_from([
            "pohunek",
            "integration",
            "update",
            "--agent",
            "hermes",
            "--hermes-profile",
            "default",
            "--tool-timeout-ms",
            "8000",
            "--max-output-bytes",
            "262144",
            "--max-screen-bytes",
            "65536",
            "--max-concurrency",
            "1",
        ])
        .expect("parse explicit Hermes update bounds");

        match cli.command {
            Commands::Integration {
                action:
                    IntegrationAction::Update {
                        agent: commands::integration::HookAgentArg::Hermes,
                        hermes,
                        json: false,
                        ..
                    },
            } => {
                assert_eq!(hermes.tool_timeout_ms, Some(8_000));
                assert_eq!(hermes.max_output_bytes, Some(262_144));
                assert_eq!(hermes.max_screen_bytes, Some(65_536));
                assert_eq!(hermes.max_concurrency, Some(1));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn integration_rejects_hermes_policy_bounds_for_other_actions() {
        for action in ["status", "doctor", "uninstall"] {
            for (flag, value) in [
                ("--tool-timeout-ms", "8000"),
                ("--max-output-bytes", "262144"),
                ("--max-screen-bytes", "65536"),
                ("--max-concurrency", "1"),
            ] {
                let error = Cli::try_parse_from([
                    "pohunek",
                    "integration",
                    action,
                    "--agent",
                    "hermes",
                    "--hermes-profile",
                    "default",
                    flag,
                    value,
                ])
                .expect_err("policy bound must be rejected for this action");
                assert_eq!(error.kind(), clap::error::ErrorKind::UnknownArgument);
            }
        }
    }

    /// Every consent flag that unlocks a destructive or trust-changing action
    /// stays off unless the operator passes it explicitly.
    #[test]
    fn consent_flags_default_to_refusal_and_are_opt_in() {
        type Extract = fn(Commands) -> Option<bool>;
        let rows: [(&str, &[&str], &str, Extract); 4] = [
            (
                "session rm",
                &["session", "rm", "s-1"],
                "--accept-unconfirmed-cleanup",
                |command| match command {
                    Commands::Session {
                        action:
                            SessionAction::Rm {
                                accept_unconfirmed_cleanup,
                                ..
                            },
                    } => Some(accept_unconfirmed_cleanup),
                    _ => None,
                },
            ),
            (
                "session resume",
                &["session", "resume", "s-1"],
                "--accept-profile-change",
                |command| match command {
                    Commands::Session {
                        action:
                            SessionAction::Resume {
                                accept_profile_change,
                                ..
                            },
                    } => Some(accept_profile_change),
                    _ => None,
                },
            ),
            (
                "session new",
                &["session", "new"],
                "--yes",
                |command| match command {
                    Commands::Session {
                        action: SessionAction::New { yes, .. },
                    } => Some(yes),
                    _ => None,
                },
            ),
            (
                "project rm",
                &["project", "rm", "ui"],
                "--prune-worktrees",
                |command| match command {
                    Commands::Project {
                        action:
                            ProjectAction::Rm {
                                prune_worktrees, ..
                            },
                    } => Some(prune_worktrees),
                    _ => None,
                },
            ),
        ];
        for (name, argv, flag, extract) in rows {
            let parse = |extra: Option<&str>| {
                let cli = Cli::try_parse_from(
                    std::iter::once("pohunek")
                        .chain(argv.iter().copied())
                        .chain(extra),
                )
                .unwrap_or_else(|error| panic!("{name}: {error}"));
                extract(cli.command).unwrap_or_else(|| panic!("{name}: unexpected command"))
            };
            assert!(!parse(None), "{name} must refuse without {flag}");
            assert!(parse(Some(flag)), "{name} must accept {flag}");
        }
    }

    /// A `<host>/<id>` target's host wins over the global `--host`; a bare
    /// target or no target falls back to the global flag.
    #[test]
    fn effective_host_prefers_the_target_host_over_the_global_flag() {
        for (row, global, target, expected) in [
            ("no target, local global", LOCAL_HOST, None, "local"),
            ("no target, remote global", "host-b", None, "host-b"),
            ("qualified target", "host-b", Some(Some("host-c")), "host-c"),
            (
                "explicit local target",
                "host-b",
                Some(Some("local")),
                "local",
            ),
            ("bare target, remote global", "host-b", Some(None), "host-b"),
            ("bare target, local global", LOCAL_HOST, Some(None), "local"),
        ] {
            let target = target.map(|host: Option<&str>| Target {
                host: host.map(str::to_owned),
                session_id: "s-1".to_owned(),
            });
            assert_eq!(effective_host(global, target.as_ref()), expected, "{row}");
        }
    }
}
