//! Resuming a sandboxed session: its program starts again on the session disk.
//!
//! Nothing is created: the disk, the clone on it and the record of the sandbox
//! carry over, and no part of the session ever runs on the host.

// Rust guideline compliant 2026-12-23

use std::sync::atomic::Ordering;

use protocol::{ProtocolError, SessionId, SessionInfo, SessionNewParams, SessionSandbox};

use super::super::sandbox_create::{self, SandboxStart};
use super::super::target::TargetResolution;
use super::super::ResumeBinding;
use super::super::{session_not_found, SessionRegistry};
use super::not_startable;
use crate::agent::{host, LaunchEnv};

/// The parameters of a session that starts again in its sandbox.
///
/// The login is carried over, so the session keeps the login it was created
/// with, and the fingerprint of the request stays the one of that create.
fn resume_params(binding: &ResumeBinding, sandbox: &SessionSandbox) -> SessionNewParams {
    SessionNewParams {
        client_request_id: None,
        agent: binding.agent.clone(),
        name: binding.name.clone(),
        cwd: None,
        cols: binding.cols,
        rows: binding.rows,
        project: None,
        repo: None,
        branch: None,
        base_branch: None,
        input: None,
        extended_input_ready_wait: None,
        branch_source: None,
        on_diverged: None,
        input_ack_timeout_ms: None,
        metadata: binding.metadata.clone(),
        secret_env: protocol::SessionSecretEnv::default(),
        context_package_digest: None,
        fetch_ref: None,
        agent_options: binding.agent_options.clone(),
        skip_repo_hooks: binding.skip_repo_hooks,
        sandbox: true,
        sandbox_login: sandbox.login.clone(),
    }
}

impl SessionRegistry {
    /// Starts the program of the sandboxed session `id` again in its sandbox.
    ///
    /// # Errors
    ///
    /// Returns `session_runtime_not_recoverable` unless the runtime is terminal
    /// or lost, `sandbox_unavailable` for a sandbox that cannot run again, and
    /// the errors of a launch.
    #[expect(
        clippy::too_many_lines,
        reason = "reloads sandbox state, login, program path, resume args and registers recovery in one flow"
    )]
    pub(in crate::session) async fn resume_sandboxed(
        &self,
        id: &SessionId,
    ) -> Result<SessionInfo, ProtocolError> {
        let sandbox_host = self.sandbox_host().ok_or_else(not_startable)?;
        let search_path = self.refreshed_search_path().await;
        let guard = self.lock_lifecycle(id).await;
        // Held until the new run is registered, so no import records the last
        // run's export as all that the disk of the new one holds.
        let results = sandbox_host.hold_results(&id.0).await;
        // The next run replaces the export of the last one. One that cannot be
        // taken in now does not keep the owner from their session. The record
        // is read afterwards, which the import writes.
        if let Err(error) = self.import_held(&results, id).await {
            tracing::warn!(session.id = %id.0, error = %error.msg, "a sandbox export is not imported");
        }
        let (info, binding, seed) = {
            let sessions = self.inner.sessions.read().await;
            let entry = sessions.get(id).ok_or_else(|| session_not_found(&id.0))?;
            (
                entry.info.clone(),
                Self::resume_binding_from_entry(id, entry),
                Self::recovery_seed(id, entry)?,
            )
        };
        let sandbox = info.sandbox.ok_or_else(not_startable)?;
        let resolved = host::LaunchSource::OwnerLocal {
            name: binding.agent.clone(),
            options: binding.agent_options.clone(),
        }
        .resolve(&self.inner.profiles)?;
        sandbox_create::check_agent_of(&resolved, false)?;
        let recipe = resolved.definition.sandbox();
        // The login is read again, so the session runs with the credential the
        // owner stored now. A login the owner removed stops the session.
        let (login_name, login, login_context) = if let Some(recipe) = recipe {
            let selected = crate::sandbox_host::login::select_for_recipe(
                &sandbox_host.logins_dir(),
                sandbox.login.as_deref(),
                recipe,
            )?;
            let context = sandbox_create::SandboxLoginContext {
                source: selected.login_use.source,
                protocol: selected.login_use.protocol,
                model: selected.model,
            };
            (Some(selected.name), Some(selected.login_use), Some(context))
        } else {
            let login = match sandbox.login.as_deref() {
                Some(name) => Some(crate::sandbox_host::login::use_of(
                    &sandbox_host.logins_dir(),
                    name,
                )?),
                None => None,
            };
            (sandbox.login.clone(), login, None)
        };
        // Whatever a lost worker left must be gone before the disk is used.
        sandbox_host.reap(&id.0).await?;
        let launch = sandbox_host.resume(&id.0, login).await?;
        let recorded_native = info.native_session_id.clone();
        let guest_program = match recipe {
            Some(recipe) => {
                if std::path::Path::new(&binding.program).is_absolute() {
                    Some(binding.program.clone())
                } else {
                    Some(
                        sandbox_host
                            .resolve_program_path(
                                resolved.definition.runtime_id().as_str(),
                                recipe.programs(),
                            )?
                            .to_string_lossy()
                            .into_owned(),
                    )
                }
            }
            None => None,
        };
        let mut warnings = info.warnings;
        let mut resume_args = Vec::new();
        if let Some(native_spec) = resolved.native_launch() {
            match recorded_native.as_deref() {
                Some(reference) if sandbox_create::is_safe_guest_reference(reference) => {
                    resume_args.extend(native_spec.resume_args().render(reference));
                }
                _ => {
                    warnings.push(protocol::SessionWarning {
                        kind: protocol::SessionWarningKind::SandboxToolLeftOut,
                        message:
                            "no native conversation reference was recorded; resuming without one"
                                .to_owned(),
                        detail: None,
                    });
                }
            }
        }
        let params = resume_params(
            &binding,
            &SessionSandbox {
                login: login_name,
                ..*sandbox.clone()
            },
        );
        let target = TargetResolution {
            launch_cwd: binding.cwd.clone(),
            repo: info.repo,
            branch: info.branch,
            worktree_path: None,
            project_id: binding.project_id.clone(),
            is_linked_worktree: binding.is_linked_worktree,
            warnings,
            reference_outside_repository: false,
            hook_stderr_tails: Vec::new(),
            worktree_source: None,
            fetched_ref: None,
            sandbox: Some(Box::new(SandboxStart {
                // New work can follow, so what was exported is not all of it.
                info: SessionSandbox {
                    fully_exported: false,
                    only_memory_left: false,
                    login: params.sandbox_login.clone(),
                    ..*sandbox
                },
                launch,
                guest_program,
                guest_args: Vec::new(),
                guest_env: Vec::new(),
                login_context,
                launch_kind: crate::integration::launch_input::LaunchKind::Resume,
            })),
        };
        let revision = self.inner.profiles.revision_of(&resolved)?;
        let (mut spec, _no_initial_input) = self
            .create_spec(
                id,
                &params,
                &resolved,
                revision,
                None,
                LaunchEnv::default(),
                target,
                binding.spawned_by.clone(),
                None,
                &[],
                &search_path,
            )
            .await?;
        if let Some(start) = spec.sandbox.as_deref_mut() {
            start.guest_args.extend(resume_args);
        }
        spec.native_session_id = recorded_native;
        spec.registration = seed.into_registration(format!(
            "recover-{}",
            self.inner.next_write_id.fetch_add(1, Ordering::Relaxed)
        ));
        match Box::pin(self.register_pty_session(spec, guard)).await {
            Ok(info) => Ok(info),
            Err(error) => {
                self.persist_failed_recovery_rollback(id).await;
                Err(error)
            }
        }
    }
}
