//! What the owner is told about a move a session asked for.

// Rust guideline compliant 2026-06-26

use protocol::{
    NotificationCreateParams, NotificationKind, NotificationSeverity, NotificationSource, SessionId,
};
use tracing::warn;

use super::NotificationService;

/// Provider namespace of the records.
const PROVIDER: &str = "pohunek";

/// Records the owner reads when a session asks to move and when such a move
/// fails. They go past the attention debounce: a request is not a state of the
/// agent's screen.
#[derive(Debug, Clone)]
pub struct MoveNoticeSink {
    notifications: NotificationService,
}

/// The key under which the open request of `session_id` is recorded.
fn request_key(session_id: &SessionId) -> String {
    format!("move_request:{}", session_id.0)
}

impl MoveNoticeSink {
    /// A sink that creates records through `notifications`.
    #[must_use]
    pub fn new(notifications: NotificationService) -> Self {
        Self { notifications }
    }

    /// The session asks to move to `target` and waits for approval. `ends` is
    /// the background work the move would end.
    pub(crate) fn requested(&self, session_id: &SessionId, target: &str, ends: &[String]) {
        let ends = if ends.is_empty() {
            String::new()
        } else {
            format!(
                " The move ends {}; it is not started again.",
                ends.join(", ")
            )
        };
        self.create(
            session_id,
            NotificationKind::ApprovalRequired,
            NotificationSeverity::ActionRequired,
            "Move requested".to_owned(),
            format!(
                "Session {id} asks to move to {target}.{ends} Approve: pohunek session move \
                 {target} {id}. Decline: pohunek session move {target} {id} --cancel",
                id = session_id.0
            ),
            request_key(session_id),
        );
    }

    /// The request was approved, withdrawn or ended.
    pub(crate) fn cleared(&self, session_id: &SessionId) {
        if let Err(error) = self
            .notifications
            .resolve_session_notifications(&request_key(session_id), None)
        {
            warn!(session_id = %session_id.0, %error, "a move request stays unread");
        }
    }

    /// A requested move to `target` did not happen.
    pub(crate) fn failed(&self, session_id: &SessionId, target: &str, reason: &str) {
        self.create(
            session_id,
            NotificationKind::Error,
            NotificationSeverity::Warning,
            "Move did not happen".to_owned(),
            format!(
                "Session {id} did not move to {target} ({reason}). It stays here. See: pohunek \
                 session move {target} {id} --dry-run",
                id = session_id.0
            ),
            format!("move_failed:{}", session_id.0),
        );
    }

    fn create(
        &self,
        session_id: &SessionId,
        kind: NotificationKind,
        severity: NotificationSeverity,
        title: String,
        body: String,
        dedupe_key: String,
    ) {
        let params = NotificationCreateParams {
            source: NotificationSource {
                provider: PROVIDER.to_owned(),
                provider_event: "session_move".to_owned(),
                host_local_source_id: dedupe_key.clone(),
            },
            kind,
            severity,
            title,
            body,
            metadata: std::collections::BTreeMap::new(),
            session_id: Some(session_id.clone()),
            agent_kind: None,
            source_id: None,
            dedupe_key: Some(dedupe_key),
            project_id: None,
            retryable_admission: false,
        };
        if let Err(error) = self.notifications.create(params) {
            warn!(session_id = %session_id.0, %error, "a move notice was not recorded");
        }
    }
}
