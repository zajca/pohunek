//! The request of `pohunek session new`: the parameters the command sends.

use protocol::{BranchSource, OnDiverged, SessionNewParams};

use super::session::{parse_meta_pairs, NewArgs};
use crate::error::CliError;

/// Builds the parameters of `session new` from the arguments of the command.
///
/// Every parameter of the request is set here, so a new field of
/// [`SessionNewParams`] is a line of this function and not a silent default.
pub(crate) fn new_params(args: &NewArgs) -> Result<SessionNewParams, CliError> {
    Ok(SessionNewParams {
        client_request_id: args.request_id.clone(),
        agent: args.agent.clone(),
        name: args.name.clone(),
        cwd: args.cwd.clone(),
        cols: args.cols,
        rows: args.rows,
        project: args.project.clone(),
        repo: args.repo.clone(),
        branch: args.branch.clone(),
        base_branch: args.base_branch.clone(),
        input: args.input.clone(),
        extended_input_ready_wait: None,
        branch_source: args.from_remote.then_some(BranchSource::Remote),
        on_diverged: args.reset_diverged.then_some(OnDiverged::BackupReset),
        input_ack_timeout_ms: args.input_ack_timeout_ms,
        metadata: parse_meta_pairs(&args.meta)?,
        secret_env: protocol::SessionSecretEnv::default(),
        context_package_digest: None,
        fetch_ref: args.fetch_ref.clone(),
        agent_options: args.agent_options.clone(),
        skip_repo_hooks: args.skip_repo_hooks,
        sandbox: args.sandbox,
        sandbox_login: args.sandbox_login.clone(),
    })
}
