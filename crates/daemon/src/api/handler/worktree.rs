//! `worktree.*` methods.

use protocol::{Request, Response, WorktreeRemoveParams};

use super::util::error_value;

use super::caller_rule::{removal_error, tree_of};
use super::util::{ok_value, parse_params};
use super::{caller_class, DaemonState};

/// `worktree.remove`: remove a single pohunek-owned worktree by path. Fail-closed
/// — refuses an external (unowned) worktree (`worktree_not_owned`) and one a live
/// session still uses (`worktree_in_use`); never touches the main checkout. A
/// session's process tree reaches only the worktrees of its own descendants.
pub(super) async fn handle_worktree_remove(request: &Request, state: &DaemonState) -> Response {
    let params = match parse_params::<WorktreeRemoveParams>(request) {
        Ok(params) => params,
        Err(err) => return error_value(request, err),
    };
    let class = caller_class(state).await;
    let tree = match tree_of(request, state, &class).await {
        Ok(tree) => tree,
        Err(err) => return error_value(request, err),
    };
    match state.sessions.remove_worktree_for(&params.path, tree).await {
        Ok(result) => ok_value(request, &result),
        Err(err) => error_value(request, removal_error(request, state, &class, err)),
    }
}
