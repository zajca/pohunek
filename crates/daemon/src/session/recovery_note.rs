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

use super::arrival_note::OwedNote;
use super::{
    event, info, warn, InitialInputWait, RuntimeWatchIdentity, SessionRegistry,
    SessionRegistryConfig,
};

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
    /// The note of a move, written instead of the template's.
    owed: Option<OwedNote>,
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
            owed: None,
        }
    }

    /// This plan telling the agent what a move did.
    pub(super) fn telling(mut self, owed: OwedNote) -> Self {
        self.owed = Some(owed);
        self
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

    /// Whether the template names a variable this daemon does not know, so
    /// every note it renders would settle `template_invalid`.
    ///
    /// The registration reads this to keep the detector's startup observation
    /// closed: nothing will ever be written, so nothing waits for readiness.
    pub(super) fn is_unusable(&self) -> bool {
        self.owed.is_none() && !unknown_recovery_note_variables(&self.template).is_empty()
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

/// Drops a note that reached the agent, or that nobody wants.
fn forget(owed: Option<&OwedNote>) {
    if let Some(owed) = owed {
        if let Err(error) = std::fs::remove_file(&owed.file) {
            warn!(error = %error, "the note of a move was not removed");
        }
        // The note may be all the move's directory still holds; one that
        // holds more stays.
        if let Some(directory) = owed.file.parent() {
            let _kept = std::fs::remove_dir(directory);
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

/// Whether an approval dialog still stands between the note and the prompt.
enum NoteClear {
    /// No dialog stands in the way.
    Clear,
    /// The dialog is still up, so nothing may be typed.
    Blocked,
    /// The daemon shut down.
    ShutDown,
}

impl SessionRegistry {
    /// Records the note this relaunch will carry and starts its delivery.
    ///
    /// Returns the state the resume answer carries. A note that is off, and one
    /// whose template names a variable this daemon does not know, is settled
    /// here and starts no task: the registration keeps the detector's startup
    /// observation closed for it instead.
    pub(super) async fn begin_recovery_note(
        &self,
        id: &SessionId,
        plan: RecoveryNotePlan,
        lost: Option<&protocol::SessionInfo>,
    ) -> RecoveryNoteState {
        let state = plan.initial_state();
        if state != RecoveryNoteState::Pending {
            // A note that is switched off is not owed to a later start either.
            forget(plan.owed.as_ref());
            return self.record_recovery_note(id, state).await;
        }
        if plan.is_unusable() {
            // The template is operator configuration, so naming the variables
            // it got wrong never discloses transcript content or an environment
            // value. `pohunek doctor` reports the same list.
            warn!(
                session_id = %id.0,
                variables = %unknown_recovery_note_variables(&plan.template).join(", "),
                "recovery note template names variables this daemon does not know; nothing will be written",
            );
            return self
                .record_recovery_note(id, RecoveryNoteState::TemplateInvalid)
                .await;
        }
        // The delivery reaches one runtime, so it is bound to the one this
        // relaunch registered: a later relaunch that replaces that runtime owns
        // the note state then, and this task must neither write into the
        // replacement nor settle it.
        let runtime = {
            let mut sessions = self.inner.sessions.write().await;
            let Some(entry) = sessions.get_mut(id) else {
                return state;
            };
            entry.recovery_note = Some(state);
            RuntimeWatchIdentity::from_info(&entry.info)
        };
        let Some(runtime) = runtime else {
            // A registration without a live runtime identity has no prompt a
            // note could ever reach, so its state is settled rather than left
            // pending forever.
            return self
                .record_recovery_note(id, RecoveryNoteState::Failed)
                .await;
        };
        let registry = self.clone();
        let session_id = id.clone();
        let lost = lost.cloned();
        self.spawn_cooperative("recovery_note", async move {
            registry
                .deliver_recovery_note(&session_id, plan, lost.as_ref(), runtime)
                .await;
        });
        state
    }

    /// Records `state` as the note state of `id`, without a delivery.
    async fn record_recovery_note(
        &self,
        id: &SessionId,
        state: RecoveryNoteState,
    ) -> RecoveryNoteState {
        if let Some(entry) = self.inner.sessions.write().await.get_mut(id) {
            entry.recovery_note = Some(state);
        }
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
        lost: Option<&protocol::SessionInfo>,
        runtime: RuntimeWatchIdentity,
    ) {
        let Some(state) = self.recovery_note_outcome(id, &plan, lost, &runtime).await else {
            return;
        };
        if matches!(
            state,
            RecoveryNoteState::Submitted | RecoveryNoteState::Prefilled
        ) {
            forget(plan.owed.as_ref());
        }
        self.settle_recovery_note(id, state, &runtime).await;
    }

    /// The [`RecoveryNoteState`] the delivery of `plan` reached, or `None` when
    /// the session ended or another relaunch took the note over before anything
    /// was decided.
    async fn recovery_note_outcome(
        &self,
        id: &SessionId,
        plan: &RecoveryNotePlan,
        lost: Option<&protocol::SessionInfo>,
        runtime: &RuntimeWatchIdentity,
    ) -> Option<RecoveryNoteState> {
        // The resumed session only proves the note still has somewhere to go:
        // every value of the note comes from the record of the runtime that was
        // lost, never from the session that replaced it.
        let (input_ready, observation, rules) = {
            let sessions = self.inner.sessions.read().await;
            let entry = sessions.get(id)?;
            if !runtime.matches(entry) {
                return None;
            }
            (
                entry.input_ready.clone(),
                entry.initial_input_done.clone(),
                entry.input_rules,
            )
        };
        // Nothing this task decides may keep the detector's ordered startup
        // observation armed: unlike a deferred initial prompt the note is
        // delivered now or never, so the guard closes the observation on every
        // path out, the early returns included.
        let _finish_observation = observation.clone().drop_guard();
        let rendered = match &plan.owed {
            Some(owed) => Ok(owed.text.clone()),
            None => render_recovery_note(&plan.template, lost?, &super::timestamp_now()),
        };
        let Ok(note) = rendered else {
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
            info!(
                session_id = %id.0,
                outcome = RecoveryNoteState::Refused.as_str(),
                bytes = note.len(),
                "crash-recovery note settled",
            );
            return Some(RecoveryNoteState::Refused);
        }
        match self.note_readiness(id, input_ready, plan.ready_grace).await {
            NoteReadiness::Ready => {}
            NoteReadiness::Blocked => return Some(RecoveryNoteState::Blocked),
            NoteReadiness::NotReady => return Some(RecoveryNoteState::NotReady),
        }
        let written = match plan.mode {
            RecoveryNoteMode::Prefill => self
                .prefill_input_in_session_of_runtime(id, &note, runtime)
                .await
                .map(|()| RecoveryNoteState::Prefilled),
            RecoveryNoteMode::Submit | RecoveryNoteMode::Off => self
                .write_input_to_session_of_runtime(id, &note, runtime)
                .await
                .map(|()| RecoveryNoteState::Submitted),
        };
        let state = match written {
            Ok(state) => state,
            Err(error) => {
                // A dialog that rose while the note was being written leaves
                // the text unsubmitted, which is the blocked outcome the caller
                // reads, not a delivery failure.
                if self.current_activity(id).await == Some(AgentActivity::Blocked) {
                    warn!(
                        session_id = %id.0,
                        error = %error,
                        "recovery note was refused by a dialog",
                    );
                    RecoveryNoteState::Blocked
                } else {
                    warn!(session_id = %id.0, error = %error, "recovery note could not be written");
                    RecoveryNoteState::Failed
                }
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

    /// Whether the agent of `id` shows an editable prompt that stays editable
    /// until the note is written, within `budget`.
    async fn note_readiness(
        &self,
        id: &SessionId,
        input_ready: tokio::sync::watch::Receiver<bool>,
        budget: Duration,
    ) -> NoteReadiness {
        let deadline = tokio::time::Instant::now() + budget;
        match self.wait_for_input_readiness(input_ready, budget).await {
            InitialInputWait::Ready => {}
            InitialInputWait::ShutDown => return NoteReadiness::NotReady,
            InitialInputWait::TimedOut => {
                // Only a dialog blocks the note: a runtime that is merely slow
                // has no editable prompt, which is the not-ready verdict.
                return if self.current_activity(id).await == Some(AgentActivity::Blocked) {
                    NoteReadiness::Blocked
                } else {
                    NoteReadiness::NotReady
                };
            }
        }
        match self.await_note_clear(id, deadline).await {
            NoteClear::Clear => NoteReadiness::Ready,
            NoteClear::Blocked => NoteReadiness::Blocked,
            NoteClear::ShutDown => NoteReadiness::NotReady,
        }
    }

    /// Waits until the activity of `id` no longer reads `blocked`, the daemon
    /// shuts down, or `deadline` passes.
    ///
    /// The detector publishes `input_ready` before it records the activity that
    /// made it ready, so a note that just read readiness may still be looking
    /// at an approval dialog; [`Self::await_deferred_readiness`] waits on the
    /// same events for the same reason.
    async fn await_note_clear(&self, id: &SessionId, deadline: tokio::time::Instant) -> NoteClear {
        if self.current_activity(id).await != Some(AgentActivity::Blocked) {
            return NoteClear::Clear;
        }
        let mut events = self.subscribe();
        let shutdown = self.inner.daemon_shutdown.clone();
        loop {
            tokio::select! {
                () = shutdown.cancelled() => return NoteClear::ShutDown,
                () = tokio::time::sleep_until(deadline) => return NoteClear::Blocked,
                received = events.recv() => {
                    if matches!(
                        received,
                        Err(tokio::sync::broadcast::error::RecvError::Closed)
                    ) {
                        return NoteClear::Blocked;
                    }
                    if self.current_activity(id).await != Some(AgentActivity::Blocked) {
                        return NoteClear::Clear;
                    }
                }
            }
        }
    }

    /// Publishes the settled note state of `id`.
    ///
    /// The state is live-only, like the deferred prompt, so a settled note
    /// reaches clients through the update event and the next listing rather
    /// than through the session's record. The runtime the delivery was bound to
    /// decides: once it is gone, the relaunch that replaced it owns the state.
    async fn settle_recovery_note(
        &self,
        id: &SessionId,
        state: RecoveryNoteState,
        runtime: &RuntimeWatchIdentity,
    ) {
        let updated = {
            let mut sessions = self.inner.sessions.write().await;
            let Some(entry) = sessions.get_mut(id) else {
                return;
            };
            if !runtime.matches(entry) || entry.recovery_note == Some(state) {
                return;
            }
            entry.recovery_note = Some(state);
            entry.published_info()
        };
        self.emit(event::SESSION_UPDATED, &updated);
    }
}
