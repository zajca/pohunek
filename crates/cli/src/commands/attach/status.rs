//! Session status the attach reads for its dialog and records.

// Rust guideline compliant 2026-12-07

use super::ownership::AttachRole;
use super::program_status::SubagentStatus;
use crate::client::{Client, PinnedHost};
use crate::commands::{request_id, request_with_params};
use crate::paths::Paths;
use protocol::{
    event, method, AgentActivity, AgentErrorCondition, BlockedKind, Request,
    SessionAttachOwnership, SessionId, SubagentLifecycle, SubagentRevision,
};
use std::collections::BTreeMap;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

// Two spaces keep dense header fields readable in monospace terminals.
const HEADER_FIELD_SEPARATOR: &str = "  ";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AttachStatusSnapshot {
    pub(super) host: String,
    pub(super) id: String,
    pub(super) name: String,
    pub(super) project: String,
    pub(super) branch: Option<String>,
    pub(super) agent: String,
    pub(super) state: String,
    pub(super) activity: String,
    /// Typed agent activity behind `activity`, as the program-status emitter
    /// maps it (#2625).
    pub(super) activity_state: Option<AgentActivity>,
    /// What a `blocked` activity waits for, when the daemon reported one.
    pub(super) blocked_kind: Option<BlockedKind>,
    /// The provider error that ended the last turn, when the daemon reported
    /// one. The forwarded root record reads `error` while it is set.
    pub(super) agent_error: Option<AgentErrorCondition>,
    /// Runtime id (worker instance id) of the session, when known.
    pub(super) runtime_id: Option<String>,
    /// Whether the session lifecycle ended (`stopped`, `done` or `failed`).
    pub(super) ended: bool,
    /// Attach stream id of this client, which the ownership view names; empty
    /// until [`load_initial_status_snapshot`] knows the stream.
    pub(super) stream_id: String,
    /// Role this stream holds in the live ownership view, as the dialog header
    /// shows it.
    pub(super) role: AttachRole,
    /// Current subagent child records, by provider-native id.
    pub(super) subagents: BTreeMap<String, SubagentStatus>,
}

impl AttachStatusSnapshot {
    pub(super) fn unknown(host: &str, id: &str) -> Self {
        Self {
            host: host.to_owned(),
            id: id.to_owned(),
            name: id.to_owned(),
            project: "-".to_owned(),
            branch: None,
            agent: "<unknown>".to_owned(),
            state: "<unknown>".to_owned(),
            activity: "-".to_owned(),
            activity_state: None,
            blocked_kind: None,
            agent_error: None,
            runtime_id: None,
            ended: false,
            stream_id: String::new(),
            role: AttachRole::Unknown,
            subagents: BTreeMap::new(),
        }
    }
}

#[derive(Debug)]
pub(super) struct StatusUpdates {
    pub(super) receiver: mpsc::UnboundedReceiver<AttachStatusSnapshot>,
    pub(super) cancel: Option<oneshot::Sender<()>>,
    pub(super) task: JoinHandle<()>,
}

impl AttachStatusSnapshot {
    pub(super) fn update_from_session_value(&mut self, value: &serde_json::Value) {
        if value.get("id").and_then(serde_json::Value::as_str) != Some(self.id.as_str()) {
            return;
        }
        replace_string(
            &mut self.name,
            value
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(self.id.as_str()),
        );
        replace_string(
            &mut self.project,
            value
                .get("project_label")
                .or_else(|| value.get("project_id"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("-"),
        );
        self.branch = value
            .get("branch")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        if value.get("agent").is_some() || value.get("active_agent").is_some() {
            let agent = status_agent_label(value, &self.agent);
            replace_string(&mut self.agent, &agent);
        }
        if let Some(state) = value.get("state").and_then(serde_json::Value::as_str) {
            replace_string(&mut self.state, state);
        }
        if let Some(activity) = value.get("activity").and_then(serde_json::Value::as_str) {
            replace_string(&mut self.activity, activity);
        }
        // The typed activity and the wait it may name: a session value is a
        // whole SessionInfo, so an absent field means the value is absent.
        self.activity_state = value
            .get("activity")
            .and_then(|value| protocol::tolerant::from_value(value.clone()).ok());
        self.blocked_kind = if matches!(self.activity_state, Some(AgentActivity::Blocked)) {
            value
                .get("blocked_kind")
                .and_then(|value| protocol::tolerant::from_value(value.clone()).ok())
        } else {
            None
        };
        self.agent_error = value
            .get("agent_error")
            .and_then(|value| protocol::tolerant::from_value(value.clone()).ok());
        self.runtime_id = value
            .get("runtime")
            .and_then(|runtime| runtime.get("worker_instance_id"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .or(self.runtime_id.take());
        self.ended = matches!(self.state.as_str(), "stopped" | "done" | "failed");
        // The role follows the daemon's ownership view, so a claim by this stream
        // or by another one shows up on the next status update. A value without
        // a view (an event rather than an inspect) keeps the shown role.
        if let Some(ownership) = value.get("attach_ownership") {
            self.apply_ownership_view(ownership);
        }
        // A session value also lists a bounded history of finished subagents;
        // only running ones, or ones this attach already reports, become
        // children, so an attach never shows old results as fresh `done`.
        if let Some(subagents) = value.get("subagents").and_then(serde_json::Value::as_array) {
            let subagents = subagents
                .iter()
                .filter_map(parse_subagent_value)
                .filter(|parsed| {
                    parsed.status.lifecycle == SubagentLifecycle::Running
                        || self.subagents.contains_key(&parsed.id)
                })
                .map(|parsed| (parsed.id, parsed.status))
                .collect();
            self.subagents = subagents;
        }
    }

    /// Applies one ownership view to the shown role: the entry that names this
    /// attach's stream decides whether the header reads `owner` or `viewer`.
    ///
    /// A view without this stream's entry leaves the role unknown rather than
    /// stale, and a view a newer daemon shapes differently is dropped, so an
    /// unreadable view never fabricates a role.
    fn apply_ownership_view(&mut self, ownership: &serde_json::Value) {
        let Ok(ownership) =
            protocol::tolerant::from_value::<SessionAttachOwnership>(ownership.clone())
        else {
            return;
        };
        self.role = ownership
            .clients
            .iter()
            .find(|client| client.stream_id.as_deref() == Some(self.stream_id.as_str()))
            .map_or(AttachRole::Unknown, |client| {
                AttachRole::from_owner(Some(client.owner))
            });
    }

    /// Restores the agent activity of `before`: an update whose activity
    /// cannot be ordered against the shown one keeps the shown activity.
    fn keep_activity_of(&mut self, before: &Self) {
        self.activity.clone_from(&before.activity);
        self.activity_state = before.activity_state;
        self.blocked_kind = before.blocked_kind;
        self.agent_error = before.agent_error;
    }

    pub(super) fn update_from_event_value(&mut self, value: &serde_json::Value) {
        match value.get("event").and_then(serde_json::Value::as_str) {
            Some(event::AGENT_STATE) => {
                if value.get("session_id").and_then(serde_json::Value::as_str)
                    != Some(self.id.as_str())
                {
                    return;
                }
                if let Some(activity) = value.get("activity").and_then(serde_json::Value::as_str) {
                    replace_string(&mut self.activity, activity);
                }
                // An agent_state event is a whole AgentStateEvent: an absent
                // activity field means the payload is one this build does not
                // fully know, so the typed state stays as it was.
                self.activity_state = value
                    .get("activity")
                    .and_then(|value| protocol::tolerant::from_value(value.clone()).ok())
                    .or(self.activity_state.take());
                self.blocked_kind = if matches!(self.activity_state, Some(AgentActivity::Blocked)) {
                    value
                        .get("blocked_kind")
                        .and_then(|value| protocol::tolerant::from_value(value.clone()).ok())
                } else {
                    None
                };
                // An `agent_state` event is a whole state: an absent
                // `agent_error` means the session carries none (the next turn
                // cleared it), so a value must not survive the event that
                // dropped it.
                self.agent_error = value
                    .get("agent_error")
                    .and_then(|value| protocol::tolerant::from_value(value.clone()).ok());
                if let Some(runtime) = value.get("runtime") {
                    self.runtime_id = runtime
                        .get("worker_instance_id")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                        .or(self.runtime_id.take());
                }
            }
            Some(event::SUBAGENT_STATE) => {
                if value.get("session_id").and_then(serde_json::Value::as_str)
                    != Some(self.id.as_str())
                {
                    return;
                }
                if let Some(subagent) = value.get("subagent").and_then(parse_subagent_value) {
                    // A stale event regresses the child's state; the map keeps
                    // the newest revision per id, so a replayed subscription
                    // never un-completes a subagent.
                    let fresh = self
                        .subagents
                        .get(&subagent.id)
                        .is_none_or(|current| subagent.status.revision > current.revision);
                    if fresh {
                        self.subagents.insert(subagent.id.clone(), subagent.status);
                    }
                }
            }
            Some(event::ATTACH_OWNERSHIP) => {
                if value.get("session_id").and_then(serde_json::Value::as_str)
                    != Some(self.id.as_str())
                {
                    return;
                }
                // A claim, a displacement or the promotion after a lapsed grace
                // moves a role between clients that stay connected, so the
                // header follows the event instead of a reconnect.
                if let Some(ownership) = value.get("ownership") {
                    self.apply_ownership_view(ownership);
                }
            }
            Some(event::SESSION_CREATED | event::SESSION_UPDATED | event::SESSION_STOPPED) => {
                if let Some(session) = value.get("session") {
                    self.update_from_session_value(session);
                }
            }
            _ => {}
        }
    }
}

/// One parsed subagent of a session value or `subagent_state` event.
struct ParsedSubagent {
    id: String,
    status: SubagentStatus,
}

/// Parses one `subagent` object; `None` when the id or lifecycle is missing.
fn parse_subagent_value(value: &serde_json::Value) -> Option<ParsedSubagent> {
    let id = value.get("id").and_then(serde_json::Value::as_str)?;
    let lifecycle: SubagentLifecycle =
        protocol::tolerant::from_value(value["lifecycle"].clone()).ok()?;
    let activity = value
        .get("activity")
        .and_then(|value| protocol::tolerant::from_value::<AgentActivity>(value.clone()).ok());
    let label = value
        .get("agent_type")
        .and_then(serde_json::Value::as_str)
        .or_else(|| value.get("provider").and_then(serde_json::Value::as_str))
        .map(str::to_owned);
    let revision = value
        .get("revision")
        .and_then(serde_json::Value::as_str)
        .and_then(|revision| SubagentRevision::parse(revision).ok())
        .map(SubagentRevision::get)
        .unwrap_or_default();
    Some(ParsedSubagent {
        id: id.to_owned(),
        status: SubagentStatus {
            lifecycle,
            activity,
            label,
            revision,
        },
    })
}

fn replace_string(target: &mut String, value: &str) {
    target.clear();
    target.push_str(value);
}

fn status_agent_label(value: &serde_json::Value, current: &str) -> String {
    let launch = value
        .get("agent")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_else(|| {
            current
                .split_once("->")
                .map_or(current, |(launch, _)| launch)
        });
    match value
        .get("active_agent")
        .and_then(serde_json::Value::as_str)
    {
        Some(active) if active != launch => format!("{launch}->{active}"),
        _ => launch.to_owned(),
    }
}

pub(super) async fn load_initial_status_snapshot(
    client: &mut Client,
    host: &str,
    session_id: &str,
    stream_id: &str,
) -> AttachStatusSnapshot {
    let mut snapshot = AttachStatusSnapshot::unknown(&status_host_label(host), session_id);
    snapshot.stream_id = stream_id.to_owned();
    let Ok(request) =
        request_with_params(method::SESSION_INSPECT, &SessionId(session_id.to_owned()))
    else {
        return snapshot;
    };
    let Ok(info) = client.request(&request).await else {
        return snapshot;
    };
    snapshot.update_from_session_value(&info);
    snapshot
}

/// Builds the dialog header rows: session identity first, live state last.
pub(super) fn render_dialog_header(snapshot: &AttachStatusSnapshot) -> Vec<String> {
    let session = if snapshot.name == snapshot.id {
        snapshot.id.clone()
    } else {
        format!("{} ({})", snapshot.name, snapshot.id)
    };
    let mut rows = vec![
        format!("session: {session}"),
        format!("host: {}", snapshot.host),
        format!("project: {}", snapshot.project),
    ];
    if let Some(branch) = snapshot.branch.as_deref() {
        rows.push(format!("branch: {branch}"));
    }
    if let Some(role) = snapshot.role.label() {
        rows.push(format!("role: {role}"));
    }
    rows.push(
        [
            format!("agent: {}", snapshot.agent),
            format!("state: {}", snapshot.state),
            format!("activity: {}", snapshot.activity),
        ]
        .join(HEADER_FIELD_SEPARATOR),
    );
    rows
}

fn status_host_label(host: &str) -> String {
    if host.is_empty() {
        "local".to_owned()
    } else {
        host.to_owned()
    }
}

pub(super) fn spawn_status_updates(
    host: PinnedHost,
    paths: Paths,
    session_id: String,
    initial: AttachStatusSnapshot,
) -> StatusUpdates {
    let (tx, rx) = mpsc::unbounded_channel();
    let (cancel_tx, mut cancel_rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        tokio::select! {
            _ = &mut cancel_rx => {}
            () = run_status_updates(host, paths, session_id, initial, tx) => {}
        }
    });
    StatusUpdates {
        receiver: rx,
        cancel: Some(cancel_tx),
        task,
    }
}

async fn run_status_updates(
    host: PinnedHost,
    paths: Paths,
    session_id: String,
    mut snapshot: AttachStatusSnapshot,
    tx: mpsc::UnboundedSender<AttachStatusSnapshot>,
) {
    // Subscribe before the inspect: the daemon replays nothing to a new
    // subscriber, so a transition published between an inspect and a later
    // subscribe would be lost. Events the subscription buffers while the
    // inspect runs are read afterwards, and those the inspect already covers
    // are dropped as stale.
    let Ok(subscriber) = Client::connect_pinned(&host, &paths).await else {
        return;
    };
    let Ok(mut client) = Client::connect_pinned(&host, &paths).await else {
        return;
    };
    let request = Request::new(
        request_id(method::SUBSCRIBE),
        method::SUBSCRIBE,
        serde_json::Value::Null,
    );
    let Ok(request) = request else {
        return;
    };
    let Ok(mut subscription) = subscriber.into_sdk().subscribe(&request).await else {
        return;
    };
    let mut cursor = inspect_status(&mut client, &session_id, &mut snapshot).await;
    if tx.send(snapshot.clone()).is_err() {
        return;
    }
    while let Ok(Some(line)) = subscription.next_line().await {
        let Ok(event) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        let before = snapshot.clone();
        match event.get("event").and_then(serde_json::Value::as_str) {
            // The daemon dropped events for this subscriber: re-seed from a
            // fresh inspect, which carries every transition it missed.
            Some(event::SUBSCRIPTION_LAGGED) => {
                cursor = inspect_status(&mut client, &session_id, &mut snapshot).await;
            }
            Some(event::AGENT_STATE) => {
                let at = ActivityCursor::of_agent_state(&event);
                if !ActivityCursor::is_older(at.as_ref(), cursor.as_ref()) {
                    snapshot.update_from_event_value(&event);
                    ActivityCursor::advance(&mut cursor, at);
                }
            }
            Some(event::SESSION_CREATED | event::SESSION_UPDATED | event::SESSION_STOPPED) => {
                snapshot.update_from_event_value(&event);
                // A session event carries no activity cursor, so its activity
                // cannot be ordered; every activity change of a live runtime
                // is also published as an ordered `agent_state`. Once a cursor
                // exists, the lifecycle and the rest of the session apply and
                // the activity of the cursor's live runtime stays as shown.
                if ActivityCursor::same_live_runtime(cursor.as_ref(), event.get("session")) {
                    snapshot.keep_activity_of(&before);
                }
            }
            _ => snapshot.update_from_event_value(&event),
        }
        if snapshot != before && tx.send(snapshot.clone()).is_err() {
            return;
        }
    }
}

/// Applies a fresh `session.inspect` to `snapshot` and returns its activity
/// cursor, the position later activity updates are ordered against; `None`
/// when the inspect failed or carried no cursor.
async fn inspect_status(
    client: &mut Client,
    session_id: &str,
    snapshot: &mut AttachStatusSnapshot,
) -> Option<ActivityCursor> {
    let request =
        request_with_params(method::SESSION_INSPECT, &SessionId(session_id.to_owned())).ok()?;
    let info = client.request(&request).await.ok()?;
    snapshot.update_from_session_value(&info);
    ActivityCursor::of_session(&info)
}

/// Position of an activity value in the daemon's order: the activity epoch,
/// the revision within it, and the runtime it belongs to. Two cursors are
/// ordered only within one epoch and one runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ActivityCursor {
    epoch: String,
    revision: protocol::ActivityRevision,
    runtime: Option<String>,
}

impl ActivityCursor {
    fn from_parts(
        epoch: Option<&serde_json::Value>,
        revision: Option<&serde_json::Value>,
        runtime: Option<&serde_json::Value>,
    ) -> Option<Self> {
        Some(Self {
            epoch: epoch?.as_str()?.to_owned(),
            revision: protocol::tolerant::from_value(revision?.clone()).ok()?,
            runtime: runtime
                .and_then(|runtime| runtime.get("worker_instance_id"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
        })
    }

    /// The cursor of an `agent_state` event.
    fn of_agent_state(event: &serde_json::Value) -> Option<Self> {
        Self::from_parts(
            event.get("activity_epoch"),
            event.get("revision"),
            event.get("runtime"),
        )
    }

    /// Whether `session` reports the runtime of `current` as live; `false`
    /// without a cursor. Only a live runtime publishes every activity change
    /// as an `agent_state`: a report while it reconnects reaches subscribers
    /// as a session event alone.
    fn same_live_runtime(current: Option<&Self>, session: Option<&serde_json::Value>) -> bool {
        let Some(current) = current else {
            return false;
        };
        let Some(runtime) = session.and_then(|session| session.get("runtime")) else {
            return false;
        };
        runtime.get("state").and_then(serde_json::Value::as_str) == Some("live")
            && runtime
                .get("worker_instance_id")
                .and_then(serde_json::Value::as_str)
                == current.runtime.as_deref()
    }

    /// The cursor of a `session.inspect` result; session events carry none.
    fn of_session(session: &serde_json::Value) -> Option<Self> {
        Self::from_parts(
            session.get("activity_epoch"),
            session.get("activity_revision"),
            session.get("runtime"),
        )
    }

    /// Whether `at` is strictly older than `current`; an update either side
    /// cannot order is not older.
    fn is_older(at: Option<&Self>, current: Option<&Self>) -> bool {
        match (at, current) {
            (Some(at), Some(current)) => {
                at.epoch == current.epoch
                    && at.runtime == current.runtime
                    && at.revision < current.revision
            }
            _ => false,
        }
    }

    /// Moves `current` to `at` once an update at `at` was applied.
    fn advance(current: &mut Option<Self>, at: Option<Self>) {
        if at.is_some() {
            *current = at;
        }
    }
}

impl StatusUpdates {
    pub(super) async fn shutdown(mut self) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
        let _ = self.task.await;
    }
}

pub(super) async fn shutdown_status_updates(updates: &mut Option<StatusUpdates>) {
    if let Some(updates) = updates.take() {
        updates.shutdown().await;
    }
}

/// Awaits the next status snapshot, or never resolves when updates are absent.
///
/// Kept as a named future so the `select!` arm stays a single line and the loop
/// body fits its line budget.
pub(super) async fn recv_status_update(
    updates: &mut Option<StatusUpdates>,
) -> Option<AttachStatusSnapshot> {
    match updates.as_mut() {
        Some(updates) => updates.receiver.recv().await,
        None => None,
    }
}
