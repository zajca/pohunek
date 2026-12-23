//! What a sandboxed session brought out: taken in once its program ended, and
//! recorded on the session.

// Rust guideline compliant 2026-12-23

use pohunek_sandbox::import::{Answer, Verdict, GONE_WITH_MEMORY};
use protocol::{
    event, quoted_guest_name, ProtocolError, RuntimeState, SandboxResult, SandboxSnapshotState,
    SandboxTaken, SessionId, SessionSandbox, MAX_SANDBOX_LEFT_OUT,
};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use super::super::{runtime_error, timestamp_now, SessionRegistry};
use crate::sandbox_host::{Imported, ResultsHold};

impl SessionRegistry {
    /// Takes in the newest export of the sandboxed session `id` and records
    /// it.
    ///
    /// # Errors
    ///
    /// Returns a `sandbox_unavailable` error when the import cannot run, and
    /// the errors of the record; the export then stays for another try.
    pub(super) async fn import_result(&self, id: &SessionId) -> Result<(), ProtocolError> {
        let Some(host) = self.sandbox_host() else {
            return Ok(());
        };
        let held = host.hold_results(&id.0).await;
        self.import_held(&held, id).await
    }

    /// [`Self::import_result`] for a caller that holds the results of `id`.
    ///
    /// # Errors
    ///
    /// As [`Self::import_result`].
    pub(super) async fn import_held(
        &self,
        held: &ResultsHold,
        id: &SessionId,
    ) -> Result<(), ProtocolError> {
        let Some(host) = self.sandbox_host() else {
            return Ok(());
        };
        if self.sandbox_runtime(id).await.is_none() {
            return Ok(());
        }
        let search_path = self.refreshed_search_path().await;
        let git = crate::git::executable(&search_path)
            .map_err(|message| runtime_error("git_failed", message))?;
        let Some(imported) = host.import(held, &id.0, &git).await? else {
            return Ok(());
        };
        self.record_result(id, &imported).await?;
        if let Err(error) = host.discard_export(&id.0) {
            // Imported again next time, which changes nothing.
            tracing::warn!(session.id = %id.0, error = %error, "a sandbox export is kept");
        }
        if let Err(error) = host.prune_results(held, &id.0, &git).await {
            // Costs room only; the next import prunes again.
            tracing::warn!(session.id = %id.0, error = %error, "old sandbox results are kept");
        }
        Ok(())
    }

    /// Brings the recorded result of session `id` up to date, for a caller
    /// that is about to show it: a running machine is asked for an export
    /// first. Returns what is to be said when what is recorded may be old.
    pub(super) async fn refresh_result(&self, id: &SessionId) -> Option<String> {
        let live = self.sandbox_runtime(id).await == Some(true);
        let exported = live && self.request_sandbox_export(id).await;
        if let Err(error) = self.import_result(id).await {
            return Some(format!(
                "the last export is not taken in: {}",
                error.msg.escape_debug()
            ));
        }
        (live && !exported)
            .then(|| "the session is running and gave no export of this run".to_owned())
    }

    /// Whether the sandboxed session `id` may be running; `None` for a session
    /// without a sandbox.
    async fn sandbox_runtime(&self, id: &SessionId) -> Option<bool> {
        let sessions = self.inner.sessions.read().await;
        let entry = sessions.get(id)?;
        entry.info.sandbox.as_ref()?;
        Some(entry.info.runtime.as_ref().is_some_and(|runtime| {
            !matches!(runtime.state, RuntimeState::Lost | RuntimeState::Terminal)
        }))
    }

    /// Asks the running machine of session `id` for an export. A failure is
    /// logged and leaves what came out before.
    pub(super) async fn request_sandbox_export(&self, id: &SessionId) -> bool {
        let Some(host) = self.sandbox_host() else {
            return false;
        };
        match host.request_export(&id.0).await {
            Ok(published) => published,
            Err(error) => {
                tracing::warn!(session.id = %id.0, error = %error.msg, "a sandbox gives no export");
                false
            }
        }
    }

    /// Takes in the export of session `id` for a caller that does not need
    /// the outcome. A failure is logged: the export stays, and whatever needs
    /// the result tries again.
    pub(crate) async fn take_in(&self, id: &SessionId) {
        if let Err(error) = self.import_result(id).await {
            tracing::warn!(session.id = %id.0, error = %error.msg, "a sandbox export is not imported");
        }
    }

    async fn record_result(
        &self,
        id: &SessionId,
        imported: &Imported,
    ) -> Result<(), ProtocolError> {
        let exported_at = imported
            .exported_at
            .and_then(|at| OffsetDateTime::from(at).format(&Rfc3339).ok())
            .unwrap_or_else(timestamp_now);
        self.update_sandbox(id, |sandbox| {
            apply(sandbox, &imported.answer, exported_at);
            // Only the export a program ended with leaves nothing behind.
            sandbox.fully_exported &= imported.complete;
            sandbox.only_memory_left &= imported.complete;
        })
        .await
    }

    /// Records what a `sandbox.take` wrote to the owner's repository.
    pub(super) async fn record_taken(
        &self,
        id: &SessionId,
        taken: SandboxTaken,
    ) -> Result<(), ProtocolError> {
        self.update_sandbox(id, |sandbox| {
            // Taking the commits alone, to another branch, takes nothing back.
            let holds_more = sandbox.taken.as_ref().is_some_and(|earlier| {
                taken.snapshot.is_none()
                    && earlier.commit == taken.commit
                    && earlier.snapshot.is_some()
            });
            if !holds_more {
                sandbox.taken = Some(taken);
            }
        })
        .await
    }

    /// Changes the sandbox of session `id`, stored before it is published.
    async fn update_sandbox(
        &self,
        id: &SessionId,
        change: impl FnOnce(&mut SessionSandbox),
    ) -> Result<(), ProtocolError> {
        let persist = self.inner.persist_lock.lock().await;
        let mut sessions = self.inner.sessions.write().await;
        let Some(entry) = sessions.get_mut(id) else {
            return Ok(());
        };
        let Some(sandbox) = entry.info.sandbox.as_deref() else {
            return Ok(());
        };
        let mut updated = sandbox.clone();
        change(&mut updated);
        let updated_at = timestamp_now();
        if let Some(store) = self.store_for_write()? {
            let session_id = id.0.clone();
            let sandbox = updated.clone();
            let written_at = updated_at.clone();
            let failed = |what: String| {
                runtime_error(
                    "session_store_failed",
                    format!("failed to record the sandbox of {}: {what}", id.0),
                )
            };
            self.inner
                .background
                .spawn_blocking("replace_session_sandbox", move || {
                    store.replace_session_sandbox(&session_id, &sandbox, &written_at)
                })
                .await
                .map_err(|_join_error| failed("the task panicked".to_owned()))?
                .map_err(|error| failed(error.to_string()))?;
        }
        entry.info.sandbox = Some(Box::new(updated));
        entry.info.updated_at = updated_at;
        let info = entry.published_info();
        drop(sessions);
        drop(persist);
        self.emit(event::SESSION_UPDATED, &info);
        Ok(())
    }
}

/// What of the session's files `result` does not hold, one sentence each.
pub(super) fn missing(result: &SandboxResult) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(reason) = &result.commits_failure {
        lines.push(format!(
            "the last export did not come out, and what is shown is older: {reason}"
        ));
    } else if result.snapshot_state == SandboxSnapshotState::Failed {
        let reason = result
            .snapshot_failure
            .as_deref()
            .unwrap_or("no reason given");
        lines.push(if result.snapshot.is_some() {
            format!("the last snapshot failed and an earlier one is shown: {reason}")
        } else {
            format!("uncommitted changes are missing: {reason}")
        });
    }
    lines.extend(
        result
            .left_out
            .iter()
            .map(|name| format!("left out: `{name}` did not come out of the sandbox")),
    );
    if result.left_out_omitted > 0 {
        lines.push(format!("and {} more folders", result.left_out_omitted));
    }
    lines
}

/// Puts what `answer`, exported at `exported_at`, brought onto the record.
/// Commits that were not taken leave the earlier result, with the reason
/// beside it.
fn apply(sandbox: &mut SessionSandbox, answer: &Answer, exported_at: String) {
    let base = sandbox.base_commit.clone();
    let commit = match &answer.commits {
        Verdict::Accepted { tip, .. } => Some(tip.clone()),
        Verdict::Unchanged => Some(base.clone()),
        _ => None,
    };
    let refused = match &answer.commits {
        Verdict::Refused { reason } => Some(format!("the commits were refused: {reason}")),
        Verdict::Failed { reason } => Some(format!("the commits could not be exported: {reason}")),
        Verdict::Absent => Some("the commits did not arrive".to_owned()),
        Verdict::Accepted { .. } | Verdict::Unchanged => None,
    };
    let (snapshot_state, snapshot, snapshot_failure) = match (&refused, &answer.snapshot) {
        (Some(_), _) => (SandboxSnapshotState::Failed, None, None),
        (None, Verdict::Accepted { tip, .. }) => {
            (SandboxSnapshotState::Taken, Some(tip.clone()), None)
        }
        (None, Verdict::Unchanged) => (SandboxSnapshotState::Clean, None, None),
        (None, Verdict::Refused { reason } | Verdict::Failed { reason }) => {
            (SandboxSnapshotState::Failed, None, Some(reason.clone()))
        }
        (None, Verdict::Absent) => (
            SandboxSnapshotState::Failed,
            None,
            Some("the snapshot did not arrive".to_owned()),
        ),
    };
    let named = answer.left_out.len().min(MAX_SANDBOX_LEFT_OUT);
    let omitted = u32::try_from(answer.left_out.len() - named)
        .unwrap_or(u32::MAX)
        .saturating_add(answer.left_out_omitted);
    sandbox.fully_exported = refused.is_none()
        && snapshot_state != SandboxSnapshotState::Failed
        && !answer.unexported_refs
        && answer.left_out.is_empty()
        && omitted == 0;
    sandbox.only_memory_left = refused.is_none()
        && snapshot_state != SandboxSnapshotState::Failed
        && !answer.unexported_refs
        && answer.left_out_omitted == 0
        && !answer.left_out.is_empty()
        && answer
            .left_out
            .iter()
            .all(|name| bytes_of(name).ends_with(GONE_WITH_MEMORY.as_bytes()));
    let earlier = sandbox.result.as_ref();
    // What is kept came out when it did, not now.
    let exported_at = match earlier {
        Some(result) if commit.is_none() => result.exported_at.clone(),
        _ => exported_at,
    };
    let commit = commit
        .or_else(|| earlier.map(|result| result.commit.clone()))
        .unwrap_or(base);
    // A snapshot that failed never takes away the one that stood on the same
    // commit.
    let snapshot = snapshot.or_else(|| {
        sandbox
            .result
            .as_ref()
            .filter(|result| {
                snapshot_state == SandboxSnapshotState::Failed && result.commit == commit
            })
            .and_then(|result| result.snapshot.clone())
    });
    sandbox.result = Some(SandboxResult {
        commit,
        snapshot_state,
        snapshot,
        commits_failure: refused.map(|text| quoted_guest_name(text.as_bytes())),
        snapshot_failure: snapshot_failure.map(|text| quoted_guest_name(text.as_bytes())),
        exported_at,
        left_out: answer
            .left_out
            .iter()
            .take(named)
            .map(|hex| quoted_guest_name(&bytes_of(hex)))
            .collect(),
        left_out_omitted: omitted,
    });
}

fn bytes_of(hex: &str) -> Vec<u8> {
    hex.as_bytes()
        .chunks(2)
        .filter_map(|pair| std::str::from_utf8(pair).ok())
        .filter_map(|pair| u8::from_str_radix(pair, 16).ok())
        .collect()
}
