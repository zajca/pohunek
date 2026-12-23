//! The repository hook permission of the binder scenarios.

// Rust guideline compliant 2026-06-26

use super::{WorktreeManager, WorktreeRequest};

/// `req` for a project of its repository that allows the hook scripts the
/// main checkout holds now.
pub(super) fn allowing(mgr: &WorktreeManager, mut req: WorktreeRequest) -> WorktreeRequest {
    let allowed_hooks = pohunek_service_config::repo_hooks::scripts(&req.repo, &req.repo)
        .into_iter()
        .filter_map(|(event, script)| match script {
            pohunek_service_config::repo_hooks::Script::Ready { sha256, .. } => {
                Some(protocol::RepoHookScript { event, sha256 })
            }
            _ => None,
        })
        .collect();
    let repo = crate::worktree::canonical_or_original(&req.repo);
    let record = crate::store::ProjectRecord {
        git_common_dir: repo.join(".git"),
        repo_root: repo,
        custom_name: None,
        origin_url: None,
        default_base_branch: None,
        is_bare: false,
        source: protocol::ProjectSource::Manual,
        added_at: "2026-01-01T00:00:00Z".to_owned(),
        last_used_at: "2026-01-01T00:00:00Z".to_owned(),
        allowed_hooks,
        declined_hooks: Vec::new(),
        hooks_takeover: false,
        sandbox_required: false,
    };
    req.project_id = Some(record.id());
    req.ask_repo_hooks = false;
    mgr.store
        .record_project(&record)
        .expect("record the permission");
    req
}
