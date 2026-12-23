//! The first screen of a moved session's agent. The start of a move is over
//! once that screen is seen: an agent that asks something waits for a person
//! (`needs_attention`), any other one runs.

// Rust guideline compliant 2026-12-22

use protocol::{
    AgentActivity, CustodyState, MoveStep, RuntimeState, SessionId, SessionState, StateSource,
};
use tokio::sync::broadcast::error::RecvError;

use super::{warn, RuntimeWatchIdentity, SessionRegistry};
use crate::worktree::latest_incoming;

/// Why the start of a move whose agent ended before showing a screen failed.
const AGENT_EXITED: &str = "agent_exited";
/// Why the start of a move whose runtime the daemon cannot reach failed.
const RUNTIME_UNAVAILABLE: &str = "runtime_unavailable";

/// What the agent of a runtime shows.
enum Screen {
    /// Nothing that says yet whether it runs or asks.
    Unread,
    /// A question a person has to answer.
    Asks,
    /// Work, or a prompt.
    Ready,
    /// A person stopped the session.
    Stopped,
    /// The agent ended by itself.
    Exited,
    /// Another runtime, or none, holds the session.
    Replaced,
}

impl SessionRegistry {
    /// Holds the start of the move that brought `id` here until the agent of
    /// its relaunch shows its first screen. A relaunch asks its own question,
    /// so it opens a start that waited for an answer again.
    pub(super) async fn await_first_screen(&self, id: &SessionId) {
        let Some((move_id, _)) = self.unread_start(id).await else {
            return;
        };
        self.end_moved_start(id, &move_id, MoveStep::Starting, None)
            .await;
        self.watch_first_screen(id, move_id, false).await;
    }

    /// Takes up the watch a restarted daemon finds under way on the runtime
    /// that survived it.
    pub(super) async fn resume_first_screen_watch(&self, id: &SessionId) {
        let Some((move_id, step)) = self.unread_start(id).await else {
            return;
        };
        self.watch_first_screen(id, move_id, step == MoveStep::NeedsAttention)
            .await;
    }

    /// Watches again, once the daemon holds its runtime, a start given up on
    /// only because that runtime could not be reached. It runs on its own:
    /// the caller holds the lifecycle lock of `id`.
    pub(super) fn rewatch_adopted_start(&self, id: &SessionId) {
        let (registry, id) = (self.clone(), id.clone());
        self.spawn_cooperative("moved_start_adopted", async move {
            registry.reopen_unreached_start(&id).await;
        });
    }

    async fn reopen_unreached_start(&self, id: &SessionId) {
        let moves = match self.load_moves().await {
            Ok(moves) => moves,
            Err(error) => {
                warn!(session_id = %id.0, code = %error.code, "the moves were not read");
                return;
            }
        };
        let Some(move_id) = latest_incoming(&moves, &id.0)
            .filter(|record| {
                record.step == MoveStep::StartFailed
                    && record.reason.as_deref() == Some(RUNTIME_UNAVAILABLE)
            })
            .map(|record| record.move_id.clone())
        else {
            return;
        };
        self.end_moved_start(id, &move_id, MoveStep::Starting, None)
            .await;
        self.watch_first_screen(id, move_id, false).await;
    }

    /// The latest move that brought `id` here, with its step, while its start
    /// may still depend on a screen.
    async fn unread_start(&self, id: &SessionId) -> Option<(String, MoveStep)> {
        let moves = match self.load_moves().await {
            Ok(moves) => moves,
            Err(error) => {
                warn!(session_id = %id.0, code = %error.code, "the moves were not read");
                return None;
            }
        };
        latest_incoming(&moves, &id.0)
            .filter(|record| {
                matches!(
                    record.step,
                    MoveStep::Committed
                        | MoveStep::Starting
                        | MoveStep::NeedsAttention
                        | MoveStep::StartFailed
                )
            })
            .map(|record| (record.move_id.clone(), record.step))
    }

    /// Follows the screen of the runtime `id` has now.
    async fn watch_first_screen(&self, id: &SessionId, move_id: String, asks: bool) {
        let runtime = self
            .inner
            .sessions
            .read()
            .await
            .get(id)
            .and_then(|entry| RuntimeWatchIdentity::from_info(&entry.info));
        let Some(runtime) = runtime else {
            // No runtime will ever show a screen.
            self.fail_moved_start(id, &move_id, RUNTIME_UNAVAILABLE)
                .await;
            return;
        };
        let (registry, id) = (self.clone(), id.clone());
        self.spawn_cooperative("moved_first_screen", async move {
            registry
                .follow_first_screen(&id, &move_id, &runtime, asks)
                .await;
        });
    }

    async fn follow_first_screen(
        &self,
        id: &SessionId,
        move_id: &str,
        runtime: &RuntimeWatchIdentity,
        mut asks: bool,
    ) {
        // Subscribed before the first read, so no change falls between them.
        let mut events = self.subscribe();
        let shutdown = self.inner.daemon_shutdown.clone();
        let deadline =
            tokio::time::Instant::now() + self.inner.config.move_limits.first_screen_wait;
        loop {
            match self.first_screen(id, runtime).await {
                Screen::Unread => {}
                Screen::Asks => {
                    if !asks {
                        asks = true;
                        self.end_moved_start(id, move_id, MoveStep::NeedsAttention, None)
                            .await;
                    }
                }
                // A question nobody answered stays one, and the next relaunch
                // watches its own screen.
                Screen::Stopped | Screen::Exited if asks => return,
                Screen::Ready | Screen::Stopped => break,
                Screen::Exited => {
                    self.fail_moved_start(id, move_id, AGENT_EXITED).await;
                    return;
                }
                Screen::Replaced => return,
            }
            tokio::select! {
                () = shutdown.cancelled() => return,
                // A question waits for its answer however long it takes.
                () = tokio::time::sleep_until(deadline), if !asks => {
                    if self.has_live_runtime(id).await {
                        break;
                    }
                    self.fail_moved_start(id, move_id, RUNTIME_UNAVAILABLE)
                        .await;
                    return;
                }
                received = events.recv() => {
                    if matches!(received, Err(RecvError::Closed)) {
                        return;
                    }
                }
            }
        }
        self.end_moved_start(id, move_id, MoveStep::Running, None)
            .await;
    }

    /// Whether the daemon holds a live runtime of `id`.
    pub(super) async fn has_live_runtime(&self, id: &SessionId) -> bool {
        let sessions = self.inner.sessions.read().await;
        sessions.get(id).is_some_and(|entry| {
            !entry.info.state.is_terminal()
                && entry
                    .info
                    .runtime
                    .as_ref()
                    .is_some_and(|runtime| runtime.state == RuntimeState::Live)
        })
    }

    async fn first_screen(&self, id: &SessionId, runtime: &RuntimeWatchIdentity) -> Screen {
        let sessions = self.inner.sessions.read().await;
        let owned = sessions.get(id).filter(|entry| {
            runtime.matches(entry)
                && entry
                    .custody
                    .as_deref()
                    .is_some_and(|custody| custody.state == CustodyState::Owner)
        });
        let Some(entry) = owned else {
            return Screen::Replaced;
        };
        match entry.info.state {
            SessionState::Stopped => return Screen::Stopped,
            state if state.is_terminal() => return Screen::Exited,
            _ => {}
        }
        match entry.info.activity {
            Some(AgentActivity::Blocked) => Screen::Asks,
            Some(AgentActivity::Idle) => Screen::Ready,
            // Bytes on the terminal alone read as work, and a dialog that is
            // being drawn sends them too.
            Some(AgentActivity::Working) if entry.info.state_source != StateSource::Process => {
                Screen::Ready
            }
            Some(AgentActivity::Working | AgentActivity::Unknown) | None => Screen::Unread,
        }
    }
}
