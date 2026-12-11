//! Crash-recovery note of a session that `session.resume` relaunched after a
//! runtime loss.
//!
//! The note tells the agent, at its own prompt, that the runtime it ran in was
//! lost, when it was lost and why, and that the work the old runtime held is
//! gone. `session.resume` never waits for it: the resume answers with
//! [`RecoveryNoteState::Pending`] and a daemon task settles the state here,
//! reporting it through `session.list`, `session.inspect` and session events.
//! A note is therefore never part of a stored record, exactly like the
//! deferred initial prompt of a create.
//!
//! Which note a relaunch gets is layered: the caller's per-call opt-out, then
//! the `[recovery_note]` of the session's agent profile, then the host
//! `[recovery_note]` of `service.toml`, then core's default (submit it). The
//! template comes from the profile, else the host, else core's default.

use std::time::Duration;

use pohunek_service_config::{RecoveryNoteMode, RecoveryNoteSettings};
use protocol::{
    render_recovery_note, unknown_recovery_note_variables, AgentActivity, RecoveryNoteState,
    SessionId,
};

use crate::agent::profile::RecoveryNoteOverride;

use super::{event, info, warn, InitialInputWait, SessionRegistry, SessionRegistryConfig};

/// What one relaunch does with its crash-recovery note.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RecoveryNotePlan {
    /// The effective mode: the caller's opt-out, else the profile's, else the
    /// host's.
    mode: RecoveryNoteMode,
    /// The effective template: the profile's, else the host's, else core's
    /// default.
    template: String,
    /// The host budget an enabled note waits for the agent's editable prompt.
    ready_grace: Duration,
}

impl RecoveryNotePlan {
    /// The plan of one relaunch.
    ///
    /// `opt_out` is the caller's `recovery_note` decision: `Some(false)`
    /// suppresses the note whatever the configuration says, and `Some(true)` or
    /// `None` leave the configuration to decide.
    pub(super) fn resolve(
        host: &RecoveryNoteSettings,
        profile: &RecoveryNoteOverride,
        opt_out: Option<bool>,
    ) -> Self {
        let mode = if opt_out == Some(false) {
            RecoveryNoteMode::Off
        } else {
            profile.mode.unwrap_or(host.mode)
        };
        let template = profile
            .template
            .clone()
            .or_else(|| host.template.clone())
            .unwrap_or_else(|| protocol::DEFAULT_RECOVERY_NOTE_TEMPLATE.to_owned());
        Self {
            mode,
            template,
            ready_grace: host.ready_grace,
        }
    }

    /// [`Self::resolve`] against the host configuration of `config`.
    pub(super) fn resolve_with(
        config: &SessionRegistryConfig,
        profile: &RecoveryNoteOverride,
        opt_out: Option<bool>,
    ) -> Self {
        Self::resolve(&config.recovery_note, profile, opt_out)
    }

    /// Whether the note is delivered at all, so the registration knows to keep
    /// the detector's startup observation open for its readiness wait.
    pub(super) fn is_enabled(&self) -> bool {
        self.mode != RecoveryNoteMode::Off
    }

    /// The state the resume response reports.
    ///
    /// An off note is settled at once, because nothing will ever change it; an
    /// enabled one starts `pending`.
    fn initial_state(&self) -> RecoveryNoteState {
        if self.mode == RecoveryNoteMode::Off {
            RecoveryNoteState::Disabled
        } else {
            RecoveryNoteState::Pending
        }
    }
}

/// Whether `note` holds a byte that could end its own terminal framing: an ESC
/// or a C0 control byte other than LF and TAB.
fn ends_input_framing(note: &str) -> bool {
    note.chars()
        .any(|character| character.is_control() && !matches!(character, '\n' | '\t'))
}

/// The readiness outcome of a note's wait, in the vocabulary the note reports.
enum NoteReadiness {
    /// The agent shows an editable prompt.
    Ready,
    /// The agent shows an approval dialog, so nothing may be typed.
    Blocked,
    /// No editable prompt within the grace, or the daemon shut down.
    NotReady,
}

impl SessionRegistry {
    /// Records the note this relaunch will carry and starts its delivery.
    ///
    /// Returns the state the resume response carries. A [`RecoveryNoteMode::Off`]
    /// note never starts a task: its state is already final.
    pub(super) async fn begin_recovery_note(
        &self,
        id: &SessionId,
        plan: RecoveryNotePlan,
        lost: &protocol::SessionInfo,
    ) -> RecoveryNoteState {
        let state = plan.initial_state();
        if let Some(entry) = self.inner.sessions.write().await.get_mut(id) {
            entry.recovery_note = Some(state);
        }
        if state != RecoveryNoteState::Pending {
            return state;
        }
        let registry = self.clone();
        let session_id = id.clone();
        let lost = lost.clone();
        self.spawn_cooperative("recovery_note", async move {
            registry
                .deliver_recovery_note(&session_id, plan, &lost)
                .await;
        });
        state
    }

    /// Renders, checks and writes one note, then records what happened.
    ///
    /// Every step reports a typed [`RecoveryNoteState`]; nothing here fails the
    /// resume, which has already answered.
    async fn deliver_recovery_note(
        &self,
        id: &SessionId,
        plan: RecoveryNotePlan,
        lost: &protocol::SessionInfo,
    ) {
        let Some(state) = self.recovery_note_outcome(id, &plan, lost).await else {
            return;
        };
        self.settle_recovery_note(id, state).await;
    }

    /// The [`RecoveryNoteState`] the delivery of `plan` reached, or `None` when
    /// the session ended before anything was decided.
    async fn recovery_note_outcome(
        &self,
        id: &SessionId,
        plan: &RecoveryNotePlan,
        lost: &protocol::SessionInfo,
    ) -> Option<RecoveryNoteState> {
        // The resumed session only proves the note still has somewhere to go:
        // every value of the note comes from the record of the runtime that was
        // lost, never from the session that replaced it.
        if let Err(error) = self.inspect(id).await {
            warn!(session_id = %id.0, error = %error, "recovery note has no session to reach");
            return None;
        }
        let Ok(note) = render_recovery_note(&plan.template, lost, &super::timestamp_now()) else {
            // The template is operator configuration, so naming the variables
            // it got wrong never discloses transcript content or an environment
            // value. `pohunek doctor` reports the same list.
            warn!(
                session_id = %id.0,
                variables = %unknown_recovery_note_variables(&plan.template).join(", "),
                "recovery note template names variables this daemon does not know; nothing was written",
            );
            return Some(RecoveryNoteState::TemplateInvalid);
        };
        let (input_ready, observation, rules) = {
            let sessions = self.inner.sessions.read().await;
            let entry = sessions.get(id)?;
            (
                entry.input_ready.clone(),
                entry.initial_input_done.clone(),
                entry.input_rules,
            )
        };
        // The note is operator configuration, so its template may hold
        // anything; what it must never do is end its own terminal framing. An
        // ESC could close the bracketed paste and inject the submit the
        // operator never asked for, and prefill on a runtime without bracketed
        // paste cannot be typed at all, because a bare line break submits the
        // text — exactly what prefill must not do.
        if ends_input_framing(&note)
            || (plan.mode == RecoveryNoteMode::Prefill
                && !rules.bracketed_paste
                && note.contains('\n'))
        {
            observation.cancel();
            info!(
                session_id = %id.0,
                outcome = RecoveryNoteState::Refused.as_str(),
                bytes = note.len(),
                "crash-recovery note settled",
            );
            return Some(RecoveryNoteState::Refused);
        }
        match self.note_readiness(input_ready, plan.ready_grace, id).await {
            NoteReadiness::Ready => {}
            NoteReadiness::Blocked => {
                observation.cancel();
                return Some(RecoveryNoteState::Blocked);
            }
            NoteReadiness::NotReady => {
                observation.cancel();
                return Some(RecoveryNoteState::NotReady);
            }
        }
        // The note never keeps the startup observation open: unlike a deferred
        // initial prompt it is delivered now or never.
        observation.cancel();
        let written = match plan.mode {
            RecoveryNoteMode::Prefill => self
                .prefill_input_in_session(id, &note)
                .await
                .map(|()| RecoveryNoteState::Prefilled),
            RecoveryNoteMode::Submit | RecoveryNoteMode::Off => self
                .write_input_to_session(id, &note)
                .await
                .map(|()| RecoveryNoteState::Submitted),
        };
        let state = match written {
            Ok(state) => state,
            Err(error) => {
                warn!(session_id = %id.0, error = %error, "recovery note could not be written");
                RecoveryNoteState::Failed
            }
        };
        info!(
            session_id = %id.0,
            outcome = state.as_str(),
            bytes = note.len(),
            "crash-recovery note settled",
        );
        Some(state)
    }

    /// Whether the agent of `id` shows an editable prompt within `budget`.
    async fn note_readiness(
        &self,
        input_ready: tokio::sync::watch::Receiver<bool>,
        budget: Duration,
        id: &SessionId,
    ) -> NoteReadiness {
        match self.wait_for_input_readiness(input_ready, budget).await {
            InitialInputWait::Ready => NoteReadiness::Ready,
            InitialInputWait::ShutDown => NoteReadiness::NotReady,
            InitialInputWait::TimedOut => {
                // Only a dialog blocks the note: a runtime that is merely slow
                // has no editable prompt, which is the not-ready verdict.
                if self.current_activity(id).await == Some(AgentActivity::Blocked) {
                    NoteReadiness::Blocked
                } else {
                    NoteReadiness::NotReady
                }
            }
        }
    }

    /// Publishes the settled note state of `id`.
    ///
    /// The state is live-only, like the deferred prompt, so a settled note
    /// reaches clients through the update event and the next listing rather
    /// than through the session's record.
    async fn settle_recovery_note(&self, id: &SessionId, state: RecoveryNoteState) {
        let updated = {
            let mut sessions = self.inner.sessions.write().await;
            let Some(entry) = sessions.get_mut(id) else {
                return;
            };
            if entry.recovery_note == Some(state) {
                return;
            }
            entry.recovery_note = Some(state);
            entry.published_info()
        };
        self.emit(event::SESSION_UPDATED, &updated);
    }
}
