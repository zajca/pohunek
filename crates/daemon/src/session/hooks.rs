//! Session-layer lifecycle hooks and the agent-state hook dispatcher.

use super::{
    broadcast, event, is_terminal, mpsc, run_hook, warn, AgentActivity, Arc, CancellationToken,
    Duration, Event, HashMap, HashSet, HookContext, HookEvent, JoinHandle, PathBuf, RuntimeRef,
    SessionId, SessionRegistry, Value, ENV_DAEMON_ID, ENV_FLAG, ENV_PROTOCOL_VERSION,
    ENV_SESSION_ID, ENV_SOCKET_PATH, PROTOCOL_VERSION,
};
use crate::integration::hook_retry_deadline;
use crate::worktree::RepoHookLayer;
use protocol::{
    ENV_HOOK_ADMISSION_RETRY, ENV_HOOK_RETRY_BACKOFF_MAX_MS, ENV_HOOK_RETRY_BACKOFF_MS,
    ENV_HOOK_RETRY_DEADLINE_MS,
};

/// Debounce window for session-layer `agent-state` hooks. The detector/event log
/// still sees every transition immediately; only hook side effects wait briefly
/// so a short-lived visual flap does not run a hook for each intermediate value.
const AGENT_STATE_HOOK_DEBOUNCE: Duration = Duration::from_millis(50);

#[derive(Debug, Clone)]
pub(super) struct AgentStateHookSnapshot {
    session_id: SessionId,
    project_id: Option<String>,
    cwd: PathBuf,
    agent: String,
    activity: AgentActivity,
    skip_repo_hooks: bool,
    sandboxed: bool,
}

#[derive(Debug, Clone)]
pub(super) struct SessionHookRequest {
    pub(super) event: HookEvent,
    pub(super) cwd: PathBuf,
    pub(super) session_id: String,
    pub(super) project_id: Option<String>,
    pub(super) agent: String,
    pub(super) stop_reason: Option<&'static str>,
    pub(super) activity: Option<&'static str>,
    /// The session's recorded [`protocol::SessionInfo::skip_repo_hooks`].
    pub(super) skip_repo_hooks: bool,
    /// Whether the session runs in a sandbox. Its hooks are the owner's alone
    /// and run in the home: no repository hook of such a session ever runs.
    pub(super) sandboxed: bool,
    /// The search path of the operation that fires the hook; `None` takes the
    /// registry's cached snapshot when the hook starts.
    pub(super) search_path: Option<crate::runtime::SearchPath>,
}

impl SessionHookRequest {
    /// The `event` hook of the session `info` describes, without a stop reason
    /// or an activity value.
    pub(super) fn of(event: HookEvent, info: &protocol::SessionInfo) -> Self {
        Self {
            event,
            cwd: info.cwd.clone(),
            session_id: info.id.0.clone(),
            project_id: info.project_id.clone(),
            agent: info.agent.clone(),
            stop_reason: None,
            activity: None,
            skip_repo_hooks: info.skip_repo_hooks,
            sandboxed: info.sandbox.is_some(),
            search_path: None,
        }
    }

    /// The same hook on the `search_path` snapshot of the operation firing it.
    pub(super) fn on(mut self, search_path: crate::runtime::SearchPath) -> Self {
        self.search_path = Some(search_path);
        self
    }
}

impl SessionRegistry {
    /// Start the agent-state hook dispatcher.
    ///
    /// This task subscribes to the registry's event stream, filters only
    /// `agent_state`, deduplicates by last-fired activity value, and runs
    /// `agent-state` hooks off the broadcast hot path. A no-op if it is already
    /// running.
    pub fn spawn_agent_state_hooks(&self) {
        let mut slot = self
            .inner
            .agent_state_hook_task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.is_some() {
            return;
        }
        let handle = spawn_agent_state_hook_dispatcher(
            self.clone(),
            self.subscribe(),
            self.inner.agent_state_hook_shutdown.clone(),
        );
        *slot = Some(handle);
    }

    /// Starts the agent-state hook dispatcher and registers its flush with the
    /// daemon shutdown as a consumer of the registry's events.
    pub fn spawn_agent_state_hooks_in(&self, tasks: &crate::shutdown::DaemonShutdown) {
        self.spawn_agent_state_hooks();
        let sessions = self.clone();
        tasks.add_step(
            "agent_state_hooks",
            crate::shutdown::Stage::Consumer,
            move || async move {
                sessions.shutdown_agent_state_hooks().await;
            },
        );
    }

    /// Stop the agent-state hook dispatcher and flush any pending debounced
    /// activity values before returning.
    ///
    /// The wait has no bound of its own; daemon shutdown runs it as a consumer
    /// step of the driver phase, which bounds it.
    pub async fn shutdown_agent_state_hooks(&self) {
        self.inner.agent_state_hook_shutdown.cancel();
        let handle = self
            .inner
            .agent_state_hook_task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(handle) = handle {
            if let Err(error) = handle.await {
                // Aborted by the registry shutdown, or panicked.
                if error.is_panic() {
                    warn!(error = %error, "agent-state hook dispatcher panicked");
                }
            }
        }
    }

    /// Fire a session-layer lifecycle hook without blocking the async hot path.
    ///
    /// The hook runner itself is synchronous (process spawn + bounded wait), so
    /// session events hand it to the blocking pool and only log non-fatal
    /// warnings. Worktree hook call sites can return warnings to `session.new`;
    /// session-start/stop/agent-state have no response field to carry them.
    pub(super) fn spawn_session_hook(&self, request: SessionHookRequest) {
        drop(self.spawn_session_hook_task(request));
    }

    fn spawn_session_hook_task(&self, request: SessionHookRequest) -> JoinHandle<()> {
        let timeout = self.inner.config.hook_timeout;
        let config_dir = self.inner.config.config_dir.clone();
        let search_path = request
            .search_path
            .clone()
            .unwrap_or_else(|| self.search_path_snapshot());
        let permissions = self.inner.store.clone();
        let (cwd, skip_repo_hooks) = if request.sandboxed {
            (self.home_of_host_hooks(), true)
        } else {
            (request.cwd, request.skip_repo_hooks)
        };
        tokio::task::spawn_blocking(move || {
            let ctx = HookContext {
                session_id: request.session_id,
                project_id: request.project_id,
                agent: request.agent,
                repo: None,
                worktree: None,
                branch: None,
                base_branch: None,
                stop_reason: request.stop_reason,
                activity: request.activity,
                repo_layer: RepoHookLayer::of_session(skip_repo_hooks),
                permissions,
                search_path,
            };
            let mut warnings = Vec::new();
            run_hook(
                request.event,
                &cwd,
                &ctx,
                timeout,
                config_dir.as_deref(),
                &mut warnings,
                // These warnings are only logged, so the hook's stderr is never kept.
                None,
            );
            for warning in warnings {
                warn!(
                    event = request.event.as_env(),
                    session_id = %ctx.session_id,
                    cwd = %cwd.display(),
                    warning = %warning.message,
                    detail = ?warning.detail,
                    "session hook warning"
                );
            }
        })
    }

    /// Build the hook-handshake env injected into a session PTY so nested agent
    /// `SessionStart` hooks can report active-agent state back to the socket.
    /// Registries without a configured socket path get no hook env.
    pub(super) fn hook_env(
        &self,
        _agent: RuntimeRef,
        session_id: &SessionId,
    ) -> Vec<(String, String)> {
        match &self.inner.config.socket_path {
            Some(socket_path) => vec![
                (ENV_FLAG.to_owned(), "1".to_owned()),
                (
                    ENV_SOCKET_PATH.to_owned(),
                    socket_path.display().to_string(),
                ),
                (ENV_SESSION_ID.to_owned(), session_id.0.clone()),
                (
                    ENV_PROTOCOL_VERSION.to_owned(),
                    PROTOCOL_VERSION.get().to_string(),
                ),
                (ENV_HOOK_ADMISSION_RETRY.to_owned(), "1".to_owned()),
                (
                    ENV_HOOK_RETRY_DEADLINE_MS.to_owned(),
                    hook_retry_deadline().as_millis().to_string(),
                ),
                (
                    ENV_HOOK_RETRY_BACKOFF_MS.to_owned(),
                    pohunek_service_config::HOOK_RETRY_BACKOFF
                        .as_millis()
                        .to_string(),
                ),
                (
                    ENV_HOOK_RETRY_BACKOFF_MAX_MS.to_owned(),
                    pohunek_service_config::HOOK_RETRY_BACKOFF_MAX
                        .as_millis()
                        .to_string(),
                ),
            ],
            None => Vec::new(),
        }
    }

    /// Build the full env injected into a session's PTY.
    ///
    /// Always carries `POHUNEK_SESSION_ID` ([`ENV_SESSION_ID`]) and
    /// `POHUNEK_DAEMON_ID` ([`ENV_DAEMON_ID`]) for **every** agent kind —
    /// including a plain shell — so a `pohunek attach` launched inside the PTY can
    /// be recognized as a self-feeding loop and rejected (see
    /// [`SessionRegistry::attach`]); the daemon id scopes that decision to this
    /// instance regardless of which transport delivers the attach. When a socket
    /// is configured it additionally carries the hook handshake from
    /// [`Self::hook_env`] (which already includes the session id, so it is not
    /// duplicated here), including for shell sessions that may launch nested
    /// agents.
    pub(super) fn session_pty_env(
        &self,
        agent: RuntimeRef,
        session_id: &SessionId,
    ) -> Vec<(String, String)> {
        let mut env = self.hook_env(agent, session_id);
        if !env.iter().any(|(key, _)| key == ENV_SESSION_ID) {
            env.push((ENV_SESSION_ID.to_owned(), session_id.0.clone()));
        }
        env.push((
            ENV_DAEMON_ID.to_owned(),
            self.inner.daemon_instance_id.clone(),
        ));
        env
    }

    async fn agent_state_hook_snapshot(&self, id: &SessionId) -> Option<AgentStateHookSnapshot> {
        let sessions = self.inner.sessions.write().await;
        let entry = sessions.get(id)?;
        if entry.stopping || is_terminal(entry.info.state) {
            return None;
        }
        Some(AgentStateHookSnapshot {
            session_id: entry.info.id.clone(),
            project_id: entry.info.project_id.clone(),
            cwd: entry.info.cwd.clone(),
            agent: entry.info.agent.clone(),
            activity: entry.info.activity?,
            skip_repo_hooks: entry.info.skip_repo_hooks,
            sandboxed: entry.info.sandbox.is_some(),
        })
    }

    async fn agent_state_hook_snapshots(&self) -> Vec<AgentStateHookSnapshot> {
        let sessions = self.inner.sessions.write().await;
        sessions
            .values()
            .filter(|entry| !entry.stopping && !is_terminal(entry.info.state))
            .filter_map(|entry| {
                Some(AgentStateHookSnapshot {
                    session_id: entry.info.id.clone(),
                    project_id: entry.info.project_id.clone(),
                    cwd: entry.info.cwd.clone(),
                    agent: entry.info.agent.clone(),
                    activity: entry.info.activity?,
                    skip_repo_hooks: entry.info.skip_repo_hooks,
                    sandboxed: entry.info.sandbox.is_some(),
                })
            })
            .collect()
    }
}

pub(super) fn spawn_agent_state_hook_dispatcher(
    registry: SessionRegistry,
    mut events: broadcast::Receiver<Arc<Event>>,
    shutdown: CancellationToken,
) -> JoinHandle<()> {
    let spawner = registry.clone();
    spawner.spawn_background("agent_state_hook_dispatcher", async move {
        let mut last_fired: HashMap<SessionId, AgentActivity> = HashMap::new();
        let mut pending: HashMap<SessionId, (AgentActivity, tokio::time::Instant)> = HashMap::new();
        let mut in_flight: HashSet<SessionId> = HashSet::new();
        let (done_tx, mut done_rx) = mpsc::unbounded_channel();
        let mut tick = tokio::time::interval(AGENT_STATE_HOOK_DEBOUNCE);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                biased;
                () = shutdown.cancelled() => {
                    drain_buffered_agent_state_events(
                        &registry,
                        &mut events,
                        &mut last_fired,
                        &mut pending,
                    ).await;
                    flush_pending_agent_state_hooks(
                        &registry,
                        &mut last_fired,
                        &mut pending,
                        &mut in_flight,
                        &done_tx,
                        true,
                    ).await;
                    while !in_flight.is_empty() {
                        let Some(session_id) = done_rx.recv().await else {
                            break;
                        };
                        in_flight.remove(&session_id);
                        flush_pending_agent_state_hooks(
                            &registry,
                            &mut last_fired,
                            &mut pending,
                            &mut in_flight,
                            &done_tx,
                            true,
                        ).await;
                    }
                    break;
                }
                Some(session_id) = done_rx.recv() => {
                    in_flight.remove(&session_id);
                    flush_pending_agent_state_hooks(
                        &registry,
                        &mut last_fired,
                        &mut pending,
                        &mut in_flight,
                        &done_tx,
                        false,
                    ).await;
                }
                _ = tick.tick() => {
                    flush_pending_agent_state_hooks(
                        &registry,
                        &mut last_fired,
                        &mut pending,
                        &mut in_flight,
                        &done_tx,
                        false,
                    ).await;
                }
                received = events.recv() => match received {
                    Ok(event) => {
                        if let Some((session_id, activity)) = parse_agent_state_event(&event) {
                            queue_agent_state_hook(&mut last_fired, &mut pending, session_id, activity);
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(dropped)) => {
                        warn!(
                            dropped,
                            "agent-state hook dispatcher lagged; re-reading current activities"
                        );
                        for snapshot in registry.agent_state_hook_snapshots().await {
                            queue_agent_state_hook(
                                &mut last_fired,
                                &mut pending,
                                snapshot.session_id,
                                snapshot.activity,
                            );
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
            }
        }
    })
}

async fn drain_buffered_agent_state_events(
    registry: &SessionRegistry,
    events: &mut broadcast::Receiver<Arc<Event>>,
    last_fired: &mut HashMap<SessionId, AgentActivity>,
    pending: &mut HashMap<SessionId, (AgentActivity, tokio::time::Instant)>,
) {
    loop {
        match events.try_recv() {
            Ok(event) => {
                if let Some((session_id, activity)) = parse_agent_state_event(&event) {
                    queue_agent_state_hook(last_fired, pending, session_id, activity);
                }
            }
            Err(broadcast::error::TryRecvError::Lagged(dropped)) => {
                warn!(
                    dropped,
                    "agent-state hook dispatcher lagged during shutdown; re-reading current activities"
                );
                for snapshot in registry.agent_state_hook_snapshots().await {
                    queue_agent_state_hook(
                        last_fired,
                        pending,
                        snapshot.session_id,
                        snapshot.activity,
                    );
                }
            }
            Err(broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed) => {
                break;
            }
        }
    }
}

fn parse_agent_state_event(event: &Event) -> Option<(SessionId, AgentActivity)> {
    if event.event() != event::AGENT_STATE {
        return None;
    }
    let payload = event.payload().as_object()?;
    let session_id = payload.get("session_id")?.as_str()?;
    let activity_value = payload.get("activity")?;
    let activity = match parse_agent_activity(activity_value) {
        Ok(activity) => activity,
        Err(err) => {
            warn!(
                session_id,
                activity = ?activity_value,
                error = %err,
                "failed to parse agent-state activity; hook not fired"
            );
            return None;
        }
    };
    Some((SessionId(session_id.to_owned()), activity))
}

pub(super) fn parse_agent_activity(value: &Value) -> Result<AgentActivity, serde_json::Error> {
    serde_json::from_value(value.clone())
}

fn queue_agent_state_hook(
    last_fired: &mut HashMap<SessionId, AgentActivity>,
    pending: &mut HashMap<SessionId, (AgentActivity, tokio::time::Instant)>,
    session_id: SessionId,
    activity: AgentActivity,
) {
    if last_fired.get(&session_id) == Some(&activity) {
        pending.remove(&session_id);
        return;
    }
    pending.insert(
        session_id,
        (
            activity,
            tokio::time::Instant::now() + AGENT_STATE_HOOK_DEBOUNCE,
        ),
    );
}

async fn flush_pending_agent_state_hooks(
    registry: &SessionRegistry,
    last_fired: &mut HashMap<SessionId, AgentActivity>,
    pending: &mut HashMap<SessionId, (AgentActivity, tokio::time::Instant)>,
    in_flight: &mut HashSet<SessionId>,
    done_tx: &mpsc::UnboundedSender<SessionId>,
    flush_all: bool,
) {
    let now = tokio::time::Instant::now();
    let due: Vec<SessionId> = pending
        .iter()
        .filter(|&(_session_id, (_, deadline))| flush_all || *deadline <= now)
        .map(|(session_id, (_, _deadline))| session_id.clone())
        .collect();

    for session_id in due {
        if in_flight.contains(&session_id) {
            continue;
        }
        let Some((pending_activity, _)) = pending.remove(&session_id) else {
            continue;
        };
        let Some(snapshot) = registry.agent_state_hook_snapshot(&session_id).await else {
            last_fired.remove(&session_id);
            continue;
        };
        if snapshot.activity != pending_activity {
            queue_agent_state_hook(last_fired, pending, session_id, snapshot.activity);
            continue;
        }
        if last_fired.get(&snapshot.session_id) == Some(&snapshot.activity) {
            continue;
        }
        fire_agent_state_hook(registry, snapshot.clone(), in_flight, done_tx);
        last_fired.insert(snapshot.session_id, snapshot.activity);
    }
}

fn fire_agent_state_hook(
    registry: &SessionRegistry,
    snapshot: AgentStateHookSnapshot,
    in_flight: &mut HashSet<SessionId>,
    done_tx: &mpsc::UnboundedSender<SessionId>,
) {
    let session_id = snapshot.session_id.clone();
    in_flight.insert(session_id.clone());
    let handle = registry.spawn_session_hook_task(SessionHookRequest {
        event: HookEvent::AgentState,
        cwd: snapshot.cwd,
        session_id: snapshot.session_id.0,
        project_id: snapshot.project_id,
        agent: snapshot.agent,
        stop_reason: None,
        activity: Some(agent_activity_env(snapshot.activity)),
        skip_repo_hooks: snapshot.skip_repo_hooks,
        sandboxed: snapshot.sandboxed,
        search_path: None,
    });
    let done_tx = done_tx.clone();
    registry.spawn_background("agent_state_hook_done", async move {
        let _ = handle.await;
        let _ = done_tx.send(session_id);
    });
}

fn agent_activity_env(activity: AgentActivity) -> &'static str {
    match activity {
        AgentActivity::Working => "working",
        AgentActivity::Blocked => "blocked",
        AgentActivity::Idle => "idle",
        AgentActivity::Unknown => "unknown",
    }
}
