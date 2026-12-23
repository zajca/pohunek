//! Removing a sandboxed session: its disk holds work nothing else has, so it
//! is deleted only with the session, and not while its machine may still run.

// Rust guideline compliant 2026-12-23

use pohunek_sandbox::import::GONE_WITH_MEMORY;
use protocol::{
    ErrorClass, ProtocolError, SandboxSnapshotState, SessionId, SessionRemoveResult,
    SessionSandbox, SANDBOX_WORK_NOT_TAKEN_CODE,
};

use super::super::{is_terminal, SessionRegistry, UnansweredStop, UnconfirmedCleanup};
use super::{not_startable, unavailable};

/// Why a sandbox holds work when nothing names what it is.
const HOLDS_MORE: &str = "it has more than what came out, such as another branch or a stash, \
                          or its last run did not finish its export";

/// Whether removing a session would lose work of its sandbox. Only a record
/// that proves there is none, or that it was taken out, says no; a sandbox
/// whose machine never started holds none.
pub(in crate::session) fn holds_work(sandbox: &SessionSandbox) -> bool {
    let started = !sandbox.base_commit.is_empty();
    let Some(result) = sandbox.result.as_ref().filter(|_| sandbox.fully_exported) else {
        return started;
    };
    let nothing_new = result.commit == sandbox.base_commit
        && result.snapshot_state == SandboxSnapshotState::Clean;
    let taken_out = sandbox
        .taken
        .as_ref()
        .is_some_and(|taken| taken.commit == result.commit && taken.snapshot == result.snapshot);
    started && !nothing_new && !taken_out
}

/// Why the sandbox of session `id` holds work, and the step that helps.
fn why_held(id: &str, sandbox: &SessionSandbox, running: bool) -> (String, String) {
    let discard = format!("delete it with `pohunek session rm --discard-work {id}`");
    if running {
        return (
            "its machine runs, and what it holds comes out when it ends".to_owned(),
            format!("run `pohunek session stop {id}` first"),
        );
    }
    let take = format!("take it with `pohunek sandbox take {id}`, or {discard}");
    let Some(result) = sandbox.result.as_ref() else {
        return ("nothing came out of it".to_owned(), discard);
    };
    if sandbox.fully_exported {
        return ("what came out was not taken".to_owned(), take);
    }
    let why = if let Some(reason) = &result.commits_failure {
        format!("its commits did not come out: {reason}")
    } else if result.snapshot_state == SandboxSnapshotState::Failed {
        "the snapshot of its uncommitted files failed".to_owned()
    } else if !result.left_out.is_empty() {
        let mut why = format!(
            "these folders did not come out: {}",
            result.left_out.join(", ")
        );
        // The folders that are gone with the memory are then not all it holds.
        let all_gone = result
            .left_out
            .iter()
            .all(|name| name.ends_with(GONE_WITH_MEMORY));
        if all_gone && !sandbox.only_memory_left {
            why.push_str("; also ");
            why.push_str(HOLDS_MORE);
        }
        why
    } else {
        HOLDS_MORE.to_owned()
    };
    // Nothing a later run could bring back. Taking what came out leaves the
    // session holding work, so the discard is the step that ends it.
    if sandbox.only_memory_left {
        let came_out = result.commit != sandbox.base_commit
            || result.snapshot_state == SandboxSnapshotState::Taken;
        let taken = sandbox.taken.as_ref().is_some_and(|taken| {
            taken.commit == result.commit && taken.snapshot == result.snapshot
        });
        let step = if came_out && !taken {
            format!("take what came out with `pohunek sandbox take {id}`, then {discard}")
        } else {
            discard
        };
        return (why, step);
    }
    let inside = format!(
        "bring it into the checkout inside with `pohunek session resume {id}`, or {discard}"
    );
    (why, inside)
}

impl SessionRegistry {
    /// Evict a session from the registry, stopping it first if still live.
    ///
    /// `stop` only flips a live session to a terminal state; the entry stays in
    /// the registry so `list`/`inspect` keep showing it, which is why a stopped
    /// session otherwise lingers forever. `remove` is the eviction step. A
    /// still-live worker-backed session is stopped first (so removal never
    /// orphans a live PTY), then the entry is dropped and its resume binding
    /// cleared so a daemon restart cannot resurrect it. An ambiguous
    /// conflict, a reconnecting, or an incompatible runtime cannot be stopped
    /// through its worker yet may still own a live PTY, so its exact recorded
    /// generation is retired through the supervisor and its journaled worker
    /// proven gone before the record is deleted. Such a runtime whose record
    /// names no generation, a conflict over a job or worker that is not the
    /// recorded generation's, and a worker still running after retirement are
    /// refused instead. Every removal then sweeps the marked processes of the
    /// session's runtimes, since a descendant that left the worker's process
    /// group outlives both the stop and the retirement. A `session_removed`
    /// event is emitted with the final snapshot so subscribed clients drop
    /// their view of the session.
    ///
    /// Worktree cleanup is best-effort: a checkout that could not be deleted is
    /// counted in [`SessionRemoveResult::worktrees_failed`] instead of failing
    /// the removal, so a caller reporting cleaned worktrees can tell the two
    /// apart.
    ///
    /// # Errors
    ///
    /// Returns `session_not_found` when no session has the given id, and
    /// surfaces any PTY shutdown error from the implied stop of a live session.
    /// An unreachable runtime without a recorded generation fails with its
    /// runtime-state code (`session_runtime_conflict`, `session_runtime_reconnecting`, or
    /// `worker_protocol_incompatible`). A conflict whose recorded identity
    /// cannot be proven fails with `runtime_identity_mismatch` or
    /// `runtime_supervision_ambiguous` before anything is written; the
    /// record is kept byte-identical and no foreign job is retired. A
    /// conflict that is proven keeps the removal intent durable from before
    /// its generation's retirement, so a retired-but-unproven generation
    /// (`runtime_supervision_unavailable`) leaves a retryable session listed
    /// with its intent, which daemon startup reconciliation also finishes. A
    /// marker sweep that cannot confirm every marked process exited fails
    /// with `runtime_supervision_ambiguous` after the removal intent was
    /// recorded; like any cleanup that fails then, it keeps the session
    /// listed with its intent, so the removal can be retried (daemon startup
    /// reconciliation also finishes it). An explicit retry of a durable
    /// proven-conflict intent whose classification no longer shows its
    /// `conflict` (a failed reconciliation reproof or retirement) re-proves
    /// the recorded identity with the errors of
    /// [`Self::remove_conflicted_runtime`] and never retires a foreign job.
    pub async fn remove(&self, id: &SessionId) -> Result<SessionRemoveResult, ProtocolError> {
        self.remove_with(id, UnconfirmedCleanup::Refuse).await
    }

    /// [`Self::remove`] with an explicit decision on unconfirmed cleanup.
    ///
    /// With [`UnconfirmedCleanup::Accept`], a runtime whose marker sweep is
    /// unconfirmed solely because of unreadable-marker processes does not
    /// refuse the removal on every removal path, a proven conflicted runtime
    /// included: those processes are never signalled and are returned in
    /// [`SessionRemoveResult::accepted_unconfirmed_processes`] and logged at
    /// `warn` before any cleanup step. Every other unconfirmed outcome (a signalled
    /// process still running, a sweep error, a missing supervision
    /// configuration) refuses exactly as under [`UnconfirmedCleanup::Refuse`].
    ///
    /// # Errors
    ///
    /// The errors of [`Self::remove`].
    pub async fn remove_with(
        &self,
        id: &SessionId,
        cleanup: UnconfirmedCleanup,
    ) -> Result<SessionRemoveResult, ProtocolError> {
        self.refuse_losing_sandbox_work(id).await?;
        let superseded = self.is_superseded(id).await;
        let removed = self
            .remove_with_unanswered(id, cleanup, UnansweredStop::Refuse)
            .await?;
        if superseded {
            self.note_newer_work_dropped(id).await;
        }
        Ok(removed)
    }

    /// [`Self::remove_with`] that also deletes work of the session's sandbox
    /// that was not taken out.
    ///
    /// # Errors
    ///
    /// Returns the [`Self::remove`] errors.
    pub async fn remove_discarding_work(
        &self,
        id: &SessionId,
        cleanup: UnconfirmedCleanup,
    ) -> Result<SessionRemoveResult, ProtocolError> {
        Box::pin(self.remove_with_unanswered(id, cleanup, UnansweredStop::Refuse)).await
    }

    /// Refuses to remove a session whose sandbox holds work.
    ///
    /// # Errors
    ///
    /// Returns `sandbox_work_not_taken` for such a session, and
    /// `sandbox_unavailable` when its record cannot be read.
    pub(in crate::session) async fn refuse_losing_sandbox_work(
        &self,
        id: &SessionId,
    ) -> Result<(), ProtocolError> {
        if self.sandbox_of(id).await?.is_none() {
            return Ok(());
        }
        // What the last run brought out decides, so it is taken in first.
        self.take_in(id).await;
        let Some(sandbox) = self.sandbox_of(id).await?.filter(holds_work) else {
            return Ok(());
        };
        let running = self
            .inner
            .sessions
            .read()
            .await
            .get(id)
            .is_some_and(|entry| !is_terminal(entry.info.state));
        let (why, step) = why_held(&id.0, &sandbox, running);
        Err(ProtocolError::new(
            ErrorClass::Daemon,
            SANDBOX_WORK_NOT_TAKEN_CODE,
            format!("the sandbox of this session holds work that was not taken out: {why}"),
            Some(step),
        ))
    }

    /// Ends the sandbox of session `id` and deletes its disk. A session
    /// without one has nothing to release.
    ///
    /// # Errors
    ///
    /// Returns `sandbox_unavailable` unless every process of the sandbox is
    /// gone and its files are deleted; the session's record must then stay.
    pub(in crate::session) async fn release_sandbox(
        &self,
        id: &SessionId,
    ) -> Result<(), ProtocolError> {
        if self.sandbox_of(id).await?.is_none() {
            return Ok(());
        }
        let host = self.sandbox_host().ok_or_else(not_startable)?;
        host.remove(&id.0).await
    }

    /// The sandbox of session `id`, listed or only recorded.
    async fn sandbox_of(&self, id: &SessionId) -> Result<Option<SessionSandbox>, ProtocolError> {
        let listed = {
            let sessions = self.inner.sessions.read().await;
            sessions.get(id).map(|entry| entry.info.sandbox.clone())
        };
        let sandbox = match (listed, &self.inner.store) {
            (Some(sandbox), _) => sandbox,
            (None, None) => None,
            (None, Some(store)) => {
                let store = std::sync::Arc::clone(store);
                let id = id.0.clone();
                self.inner
                    .background
                    .spawn_blocking("sandbox_record", move || {
                        store.load_sessions().map(|records| {
                            records
                                .into_iter()
                                .find(|record| record.session_id == id)
                                .and_then(|record| record.info.sandbox)
                        })
                    })
                    .await
                    .map_err(|_join_error| {
                        unavailable("reading the record of the session panicked".to_owned())
                    })?
                    .map_err(|error| {
                        unavailable(format!("the record of the session cannot be read: {error}"))
                    })?
            }
        };
        Ok(sandbox.map(|sandbox| *sandbox))
    }
}
