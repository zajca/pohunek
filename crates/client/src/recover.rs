//! Sequential recovery of lost sessions through the existing `session.resume`.
//!
//! There is no batch method: every member goes through the same daemon-side
//! gates as a single resume, one at a time, so a host that just ran out of
//! memory is not asked to relaunch many agents at once.

// Rust guideline compliant 2026-06-26

use std::time::Duration;

use protocol::{
    HostInspectParams, ProtocolError, RecoveryNoteState, SessionId, SessionInfo, SessionListFilter,
    SessionListParams, SessionLossGroupsParams, SessionLossGroupsResult, SessionResumeParams,
};

use crate::{Client, ClientError};

/// Response budget of one `session.loss_groups` call, in milliseconds.
///
/// With the preflight the daemon checks every selected lost session in turn:
/// a transcript scan and a version probe each. Five minutes covers a host that
/// lost several hundred sessions and still bounds the wait.
pub const SESSION_LOSS_GROUPS_REQUEST_BUDGET_MS: u32 = 5 * 60 * 1_000;

/// How long the recovery loop waits for one member's crash-recovery note to
/// leave `pending` before it starts the next member, in milliseconds.
///
/// The note is delivered inside the daemon's `[recovery_note]` grace, which the
/// client cannot read, so the wait is bounded here rather than derived from it.
/// Exceeding it never fails the member: the note settles on its own, and only
/// the deliberate pause between two relaunches is affected.
pub const RECOVERY_NOTE_SETTLE_BUDGET_MS: u32 = 60 * 1_000;

/// How often the recovery loop reads one member's note state while it waits,
/// in milliseconds.
///
/// `session.list` is a cheap, side-effect-free call; four reads a second keep a
/// recovered member's note visible to the loop without polling the daemon hard.
pub const RECOVERY_NOTE_POLL_INTERVAL_MS: u64 = 250;

/// Error code a resume returns for a session that is no longer lost, for
/// example because a concurrent resume already recovered it.
pub const SESSION_RUNTIME_NOT_RECOVERABLE_CODE: &str = "session_runtime_not_recoverable";

/// How the recovery of one session ended.
#[derive(Debug, Clone, PartialEq)]
pub enum MemberOutcome {
    /// The session runs again under the same id with a new runtime generation.
    Recovered(Box<SessionInfo>),
    /// The daemon refused the resume, or the call failed before an answer.
    Refused(ProtocolError),
    /// The session was no longer lost when its turn came; nothing was done.
    Skipped(ProtocolError),
    /// The daemon did not answer in time; the resume may still complete.
    OutcomeUnknown(ProtocolError),
}

impl MemberOutcome {
    /// Whether the member counts as a failed recovery: refused or unknown.
    #[must_use]
    pub const fn is_failure(&self) -> bool {
        matches!(self, Self::Refused(_) | Self::OutcomeUnknown(_))
    }

    /// Stable wire word of the outcome.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Recovered(_) => "recovered",
            Self::Refused(_) => "refused",
            Self::Skipped(_) => "skipped",
            Self::OutcomeUnknown(_) => "outcome_unknown",
        }
    }
}

/// The recovery of one session of a [`Client::recover_sessions`] call.
#[derive(Debug, Clone, PartialEq)]
pub struct MemberRecovery {
    /// The session that was resumed.
    pub session_id: SessionId,
    /// How its recovery ended.
    pub outcome: MemberOutcome,
}

impl Client {
    /// List the lost sessions by loss group, optionally with the recovery
    /// preflight of every selected session.
    ///
    /// The daemon must advertise `session_loss_groups_supported`: an older
    /// daemon answers `method_not_found`, so the client refuses to send
    /// without the flag. The call is read-only and runs on a dedicated
    /// connection whose response budget is
    /// [`SESSION_LOSS_GROUPS_REQUEST_BUDGET_MS`].
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the transport fails, the daemon lacks the
    /// method, or the daemon reports an error such as `bad_request`.
    pub async fn session_loss_groups(
        &mut self,
        params: SessionLossGroupsParams,
    ) -> Result<SessionLossGroupsResult, ClientError> {
        let capabilities = self
            .host_inspect_with(HostInspectParams {
                skip_runtime_probes: Some(true),
            })
            .await?;
        if !capabilities.session_loss_groups_supported {
            return Err(ClientError::Protocol(
                ProtocolError::session_loss_groups_unsupported(self.remote_host()),
            ));
        }
        self.call_dedicated::<protocol::method::SessionLossGroups>(
            params,
            SESSION_LOSS_GROUPS_REQUEST_BUDGET_MS,
        )
        .await
    }

    /// Resumes `session_ids` in place, one at a time and in the order given.
    ///
    /// `session.resume` is called once per session with `accept_profile_change`
    /// as the owner's decision on a changed profile and `recovery_note` as the
    /// caller's decision on the crash-recovery note: `Some(false)` suppresses
    /// the note whatever the configuration asks for, and `None` leaves it to the
    /// configuration. The loop never stops early: a refusal or an unknown
    /// outcome is recorded and the next member still runs. `on_each` sees every
    /// result as soon as it is known.
    ///
    /// After a member recovers, the loop waits (bounded by
    /// [`RECOVERY_NOTE_SETTLE_BUDGET_MS`]) until its note state leaves
    /// `pending`, so two members never render, write or type their notes at the
    /// same time.
    pub async fn recover_sessions<F>(
        &mut self,
        session_ids: &[SessionId],
        accept_profile_change: bool,
        recovery_note: Option<bool>,
        mut on_each: F,
    ) -> Vec<MemberRecovery>
    where
        F: FnMut(&MemberRecovery),
    {
        let mut recovered = Vec::with_capacity(session_ids.len());
        for session_id in session_ids {
            let params = SessionResumeParams::new_with_recovery_note(
                session_id.clone(),
                accept_profile_change,
                recovery_note,
            );
            let outcome = match self.session_resume_with(params).await {
                Ok(result) => {
                    self.await_recovery_note_settled(&result.session).await;
                    MemberOutcome::Recovered(Box::new(result.session))
                }
                Err(ClientError::SessionResumeOutcomeUnknown { .. }) => {
                    MemberOutcome::OutcomeUnknown(unknown_outcome(session_id))
                }
                Err(error) => {
                    let protocol = error.to_protocol_error();
                    if protocol.code == SESSION_RUNTIME_NOT_RECOVERABLE_CODE {
                        MemberOutcome::Skipped(protocol)
                    } else {
                        MemberOutcome::Refused(protocol)
                    }
                }
            };
            let member = MemberRecovery {
                session_id: session_id.clone(),
                outcome,
            };
            on_each(&member);
            recovered.push(member);
        }
        recovered
    }

    /// Waits until `session`'s crash-recovery note leaves `pending`, bounded by
    /// [`RECOVERY_NOTE_SETTLE_BUDGET_MS`].
    ///
    /// A member whose note is already settled — off, delivered, refused — costs
    /// no call at all, and every read is a `session.list` filtered to the one
    /// session. A read failure, a vanished session or an elapsed budget ends the
    /// wait: the note is never allowed to fail or delay a recovery, only to
    /// order two relaunches.
    async fn await_recovery_note_settled(&mut self, session: &SessionInfo) {
        if session.recovery_note != Some(RecoveryNoteState::Pending) {
            return;
        }
        let budget = Duration::from_millis(u64::from(RECOVERY_NOTE_SETTLE_BUDGET_MS));
        let deadline = tokio::time::Instant::now() + budget;
        let interval = Duration::from_millis(RECOVERY_NOTE_POLL_INTERVAL_MS);
        loop {
            if tokio::time::Instant::now() >= deadline {
                return;
            }
            tokio::time::sleep(interval).await;
            let params = SessionListParams {
                filters: vec![SessionListFilter::Id(session.id.0.clone())],
                limit: None,
                cursor: None,
            };
            match self.session_list(params).await {
                Ok(mut listed) => match listed.pop() {
                    Some(info) if info.recovery_note == Some(RecoveryNoteState::Pending) => {}
                    _ => return,
                },
                Err(_) => return,
            }
        }
    }
}

fn unknown_outcome(session_id: &SessionId) -> ProtocolError {
    ProtocolError::new(
        protocol::ErrorClass::Daemon,
        "session_resume_outcome_unknown",
        format!(
            "the daemon did not answer the resume of session {} in time; it may still complete",
            session_id.0
        ),
        Some(format!("inspect session {} before retrying", session_id.0)),
    )
}
