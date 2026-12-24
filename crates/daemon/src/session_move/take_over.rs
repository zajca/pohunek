//! `session.take_over`: a person starts a session here from what its owner sent
//! ahead, because that host does not answer.
//!
//! The owner is asked several times first, so one lost packet starts no second
//! copy. A host that is only cut off from this one can still not be told apart
//! from one that is gone, which is why the person confirms it.

// Rust guideline compliant 2026-12-23

use protocol::{HostRef, ProtocolError, SessionTakeOverParams, SessionTakeOverResult};

use super::peer::PeerLinks;
use crate::session::SessionRegistry;

/// Whether `peer` answered one of the configured asks.
async fn source_answers(sessions: &SessionRegistry, peers: &PeerLinks, peer: &HostRef) -> bool {
    let limits = sessions.move_limits();
    for ask in 0..limits.take_over_probes {
        if ask > 0 {
            tokio::time::sleep(limits.retry_initial).await;
        }
        if peers.answers(peer, limits.stream_idle_timeout).await {
            return true;
        }
    }
    false
}

/// Plans the take-over of `params` and, when it is confirmed, makes it.
///
/// # Errors
///
/// Returns `session_take_over_refused`, or the refusal of the import.
pub(crate) async fn take_over(
    sessions: &SessionRegistry,
    peers: &PeerLinks,
    params: &SessionTakeOverParams,
    own_host_id: &str,
) -> Result<SessionTakeOverResult, ProtocolError> {
    let held = sessions.take_over_plan(&params.session_id).await?;
    if source_answers(sessions, peers, &held.peer).await {
        // A host that answers finishes its own move, or moves again.
        let reason = if held.moving() {
            "move_running"
        } else {
            "source_answers"
        };
        return Err(ProtocolError::session_take_over_refused(reason));
    }
    let mut result = SessionTakeOverResult {
        peer: held.peer.clone(),
        name: held.name.clone(),
        captured_at: held.captured_at.clone(),
        age_seconds: held.age_seconds(),
        session: None,
    };
    if params.confirm {
        result.session = Some(
            sessions
                .take_over(&params.session_id, held, own_host_id)
                .await?,
        );
    }
    Ok(result)
}
