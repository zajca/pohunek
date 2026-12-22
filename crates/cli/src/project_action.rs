//! The `pohunek project` command tree.

// Rust guideline compliant 2026-06-26

use std::path::PathBuf;

use clap::Subcommand;

use crate::commands;
use crate::commands::project_hooks::HooksAction;

#[derive(Debug, Subcommand)]
pub(crate) enum ProjectAction {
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

    /// Review, allow and revoke the hook scripts of a project's repository.
    Hooks {
        #[command(subcommand)]
        action: HooksAction,
    },
}

impl ProjectAction {
    /// Whether the command is a single-shot read.
    pub(crate) fn uses_read_budget(&self) -> bool {
        matches!(self, ProjectAction::List { .. })
    }

    pub(crate) fn wants_json(&self) -> bool {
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
            ProjectAction::Hooks { action } => action.wants_json(),
        }
    }
}
