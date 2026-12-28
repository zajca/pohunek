//! What a daemon does on its own as a sandboxed session changes: it takes in
//! what an ended program brought out and asks an idle one for an export.
//!
//! Started when the daemon enables its sandbox host.

// Rust guideline compliant 2026-12-23

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use protocol::{AgentActivity, AgentStateEvent, RuntimeState, SessionId, SessionInfo};

use super::super::SessionRegistry;

impl SessionRegistry {
    /// Takes in what a sandboxed session brings out as its program ends, so it
    /// is on the session before anybody asks. What is missed is taken in when
    /// it is needed.
    pub(super) fn follow_sandboxed_sessions(&self) {
        let Some(interval) = self.sandbox_host().map(|host| host.idle_export_interval()) else {
            return;
        };
        let mut events = self.subscribe();
        let cancel = self.background_token();
        let weak = Arc::downgrade(&self.inner);
        self.spawn_cooperative("sandbox_follow", async move {
            let mut asked: HashMap<SessionId, Instant> = HashMap::new();
            loop {
                let received = tokio::select! {
                    () = cancel.cancelled() => return,
                    received = events.recv() => received,
                };
                match received {
                    Ok(event) => {
                        let Some(inner) = weak.upgrade() else {
                            return;
                        };
                        let sessions = Self { inner };
                        if let Some(id) = ended_sandbox(&event) {
                            asked.remove(&id);
                            // An import can take minutes; other sessions'
                            // events do not wait for it.
                            let importer = sessions.clone();
                            sessions.spawn_transaction("sandbox_take_in", async move {
                                importer.take_in(&id).await;
                            });
                        } else if let Some(id) = gone_idle(&event) {
                            let due = asked.get(&id).is_none_or(|at| at.elapsed() >= interval);
                            if due && sessions.registered_with_sandbox(&id).await == Some(true) {
                                asked.insert(id.clone(), Instant::now());
                                let requester = sessions.clone();
                                // Imported when someone looks, or at the end.
                                sessions.spawn_background("sandbox_export_request", async move {
                                    requester.request_sandbox_export(&id).await;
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
}

/// The session `event` says started to wait for its next input. Activity is
/// published only for a running session, without its snapshot.
fn gone_idle(event: &protocol::Event) -> Option<SessionId> {
    if event.event() != protocol::event::AGENT_STATE {
        return None;
    }
    let state: AgentStateEvent = serde_json::from_value(event.payload().clone()).ok()?;
    (state.activity == AgentActivity::Idle).then_some(state.session_id)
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
