//! Machines that run although no worker owns them.
//!
//! A worker takes its machine with it, so one is left only when that failed.
//! The daemon ends those after it started, and doctor names what still runs.

// Rust guideline compliant 2026-12-23

use std::collections::HashMap;
use std::time::Instant;

use protocol::{
    AgentActivity, DoctorCheck, DoctorStatus, ProtocolError, RuntimeState, SessionId, SessionInfo,
};

use super::super::SessionRegistry;

impl SessionRegistry {
    /// The sessions whose sandbox machine runs although their runtime is over,
    /// or that are not registered at all.
    ///
    /// A runtime that may still have its worker, reconnecting, incompatible or
    /// in conflict, keeps its machine.
    ///
    /// # Errors
    ///
    /// Returns a `sandbox_unavailable` error when the host cannot be asked.
    pub async fn unowned_sandboxes(&self) -> Result<Vec<SessionId>, ProtocolError> {
        let Some(host) = self.sandbox_host() else {
            return Ok(Vec::new());
        };
        let mut unowned = Vec::new();
        for id in host.running().await?.into_iter().map(SessionId) {
            if self.owns_no_sandbox(&id).await {
                unowned.push(id);
            }
        }
        Ok(unowned)
    }

    async fn owns_no_sandbox(&self, id: &SessionId) -> bool {
        let sessions = self.inner.sessions.read().await;
        sessions.get(id).is_none_or(|entry| {
            entry.info.runtime.as_ref().is_some_and(|runtime| {
                matches!(runtime.state, RuntimeState::Lost | RuntimeState::Terminal)
            })
        })
    }

    /// Ends the machines no worker owns. Their disks stay.
    ///
    /// For the daemon's start, after reconciliation settled which workers run.
    pub async fn end_unowned_sandboxes(&self) {
        let Some(host) = self.sandbox_host() else {
            return;
        };
        // Exports of runs that ended while no daemon ran.
        let sandboxed: Vec<SessionId> = {
            let sessions = self.inner.sessions.read().await;
            sessions
                .iter()
                .filter(|(_, entry)| entry.info.sandbox.is_some())
                .map(|(id, _)| id.clone())
                .collect()
        };
        for id in &sandboxed {
            self.take_in(id).await;
        }
        let unowned = match self.unowned_sandboxes().await {
            Ok(unowned) => unowned,
            Err(error) => {
                tracing::warn!(error = %error.msg, "running sandboxes cannot be listed");
                return;
            }
        };
        for id in unowned {
            let _guard = self.lock_lifecycle(&id).await;
            // A resume may have taken the session since it was listed.
            if !self.owns_no_sandbox(&id).await {
                continue;
            }
            if let Err(error) = host.reap(&id.0).await {
                tracing::warn!(
                    session.id = %id.0,
                    error = %error.msg,
                    "a sandbox left without a worker may still run",
                );
            } else {
                tracing::warn!(session.id = %id.0, "ended a sandbox left without a worker");
            }
        }
    }

    /// Runs [`Self::end_unowned_sandboxes`] beside the daemon's start, which a
    /// slow or missing helper must not delay.
    pub fn spawn_sandbox_sweep_in(&self, tasks: &crate::shutdown::DaemonShutdown) {
        if self.sandbox_host().is_none() {
            return;
        }
        let sweep = tokio::spawn({
            let sessions = self.clone();
            async move { sessions.end_unowned_sandboxes().await }
        });
        tasks.add_step(
            "sandbox_sweep",
            crate::shutdown::Stage::Consumer,
            move || async move {
                sweep.abort();
            },
        );
    }

    /// Takes in what a sandboxed session brings out as its program ends, so it
    /// is on the session before anybody asks. What is missed is taken in when
    /// it is needed.
    pub(super) fn follow_sandboxed_sessions(&self) {
        let mut events = self.subscribe();
        let sessions = self.clone();
        tokio::spawn(async move {
            let Some(interval) = sessions
                .sandbox_host()
                .map(|host| host.idle_export_interval())
            else {
                return;
            };
            let mut asked: HashMap<SessionId, Instant> = HashMap::new();
            loop {
                match events.recv().await {
                    Ok(event) => {
                        if let Some(id) = ended_sandbox(&event) {
                            asked.remove(&id);
                            sessions.take_in(&id).await;
                        } else if let Some(id) = idle_sandbox(&event) {
                            let due = asked.get(&id).is_none_or(|at| at.elapsed() >= interval);
                            if due {
                                asked.insert(id.clone(), Instant::now());
                                let sessions = sessions.clone();
                                // Imported when someone looks, or at the end.
                                tokio::spawn(async move {
                                    sessions.request_sandbox_export(&id).await;
                                });
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                }
            }
        });
    }

    /// The `doctor` check of the sandbox, which also names every machine left
    /// without a worker.
    pub(crate) async fn sandbox_doctor_check(&self) -> Option<DoctorCheck> {
        let Some(check) = self.sandbox_host()?.doctor_check().await else {
            return self.required_without_a_setup().await;
        };
        let unowned = self.unowned_sandboxes().await.unwrap_or_default();
        if unowned.is_empty() {
            return Some(check);
        }
        let names: Vec<&str> = unowned.iter().map(|id| id.0.as_str()).collect();
        Some(DoctorCheck::new(
            "sandbox",
            DoctorStatus::Warn,
            format!(
                "a sandbox still runs without a worker ({}); restart the daemon to end it",
                names.join(", ")
            ),
        ))
    }
}

impl SessionRegistry {
    /// The `doctor` warning of a host on which no sandbox was set up and a
    /// project requires one.
    async fn required_without_a_setup(&self) -> Option<DoctorCheck> {
        let projects = self.projects()?;
        let listed = self
            .inner
            .background
            .spawn_blocking("sandbox_required_projects", move || projects.list(&[]))
            .await
            .ok()?
            .ok()?;
        listed
            .iter()
            .any(|project| project.sandbox_required)
            .then(|| {
                DoctorCheck::new(
                "sandbox",
                DoctorStatus::Warn,
                "a project requires a sandbox and none is set up here; run `pohunek sandbox setup`"
                    .to_owned(),
            )
            })
    }
}

/// The running sandboxed session `event` says waits for its next input.
fn idle_sandbox(event: &protocol::Event) -> Option<SessionId> {
    let session: SessionInfo =
        serde_json::from_value(event.payload().get("session")?.clone()).ok()?;
    let running = session.runtime.as_ref().is_some_and(|runtime| {
        !matches!(runtime.state, RuntimeState::Lost | RuntimeState::Terminal)
    });
    let idle = session.activity == Some(AgentActivity::Idle);
    (running && idle && session.sandbox.is_some()).then_some(session.id)
}

/// The sandboxed session `event` says has no program any more.
fn ended_sandbox(event: &protocol::Event) -> Option<SessionId> {
    let session: SessionInfo =
        serde_json::from_value(event.payload().get("session")?.clone()).ok()?;
    let ended = session.runtime.as_ref().is_some_and(|runtime| {
        matches!(runtime.state, RuntimeState::Lost | RuntimeState::Terminal)
    });
    (ended && session.sandbox.is_some()).then_some(session.id)
}
