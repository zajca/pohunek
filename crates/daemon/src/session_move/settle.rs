//! Ends what a move left to say to the other host, for as long as it takes.
//!
//! Three things are owed: the answer to a commit that may have been sent, the
//! acknowledgement of a move this host gave up after it sent content, and the
//! notice of an ownership claim. Each is asked again with growing delays until
//! the peer answers. No delay ever decides a move: only the answer does.
//!
//! A move this host recorded is asked about also when its peer left the
//! allow-list, so removing a host strands nothing.

// Rust guideline compliant 2026-06-26

use std::time::Duration;

use overlay::OverlayRegistry;
use protocol::{
    method, HandoverOutcome, HandoverResolveParams, HandoverSupersedeParams, SessionId,
};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::peer::{call_error, PeerLinks};
use crate::governance::{HostGovernanceError, HostGovernanceService};
use crate::session::{Owed, OwnerClaim, PendingNotice, SessionRegistry, UnsettledMove};
use crate::shutdown::{DaemonShutdown, Stage};
use crate::store::MoveOutcome;

/// Runs the settlement of this daemon's moves until it shuts down.
///
/// # Errors
///
/// Returns the error of reading this host's identity, which every call names.
pub fn spawn(
    sessions: &SessionRegistry,
    overlays: &OverlayRegistry,
    governance: &HostGovernanceService,
    tasks: &DaemonShutdown,
) -> Result<(), HostGovernanceError> {
    let settler = Settler::new(
        sessions.clone(),
        PeerLinks::new(overlays.clone()),
        governance.host_id()?.to_string(),
    );
    let stop = CancellationToken::new();
    let stopping = stop.clone();
    tasks.spawn(
        "move_settlement",
        Stage::Driver,
        move || stopping.cancel(),
        settler.run(stop),
    );
    Ok(())
}

/// What one pass needs to reach the other hosts.
#[derive(Debug, Clone)]
pub(crate) struct Settler {
    sessions: SessionRegistry,
    peers: PeerLinks,
    host_id: String,
}

impl Settler {
    pub(crate) fn new(sessions: SessionRegistry, peers: PeerLinks, host_id: String) -> Self {
        Self {
            sessions,
            peers,
            host_id,
        }
    }

    /// Runs passes until `stop`: soon again while something is owed, with the
    /// delay doubling up to its limit, and at once when a move step is written.
    pub(crate) async fn run(self, stop: CancellationToken) {
        let limits = self.sessions.move_limits();
        let mut delay = limits.retry_initial;
        loop {
            let wait = if self.pass().await {
                let wait = delay;
                delay = (delay * 2).min(limits.retry_max);
                wait
            } else {
                delay = limits.retry_initial;
                limits.retry_max
            };
            tokio::select! {
                () = stop.cancelled() => break,
                () = self.sessions.move_written() => delay = limits.retry_initial,
                () = tokio::time::sleep(wait) => {}
            }
        }
    }

    /// Asks every peer once about what is owed. Whether something still is.
    pub(crate) async fn pass(&self) -> bool {
        let mut owed = false;
        match self.sessions.unsettled_source_moves().await {
            Ok(moves) => {
                for unsettled in moves {
                    owed |= !self.resolve(&unsettled).await;
                }
            }
            Err(error) => {
                warn!(code = %error.code, "move records cannot be read");
                owed = true;
            }
        }
        match self.sessions.pending_notices().await {
            Ok(notices) => {
                for notice in notices {
                    owed |= !self.notify(&notice).await;
                }
            }
            Err(error) => {
                warn!(code = %error.code, "pending move notices cannot be read");
                owed = true;
            }
        }
        owed
    }

    /// Asks the target of one move for its durable answer and applies it.
    /// Whether the move is done with.
    async fn resolve(&self, unsettled: &UnsettledMove) -> bool {
        let settled = async {
            let mut peer = self.peers.connect(&unsettled.peer, self.budget()).await?;
            let ask = |received: bool| HandoverResolveParams {
                move_id: unsettled.move_id.clone(),
                session_id: SessionId(unsettled.session_id.clone()),
                source_host_id: self.host_id.clone(),
                epoch_to: unsettled.epoch_to,
                received,
            };
            let answer = peer
                .call::<method::HandoverResolve>(ask(unsettled.owed == Owed::Receipt))
                .await
                .map_err(call_error)?;
            let Some(outcome) = answer.outcome else {
                return Ok(false);
            };
            let outcome = match outcome {
                HandoverOutcome::Committed => MoveOutcome::Committed,
                HandoverOutcome::Revoked => MoveOutcome::Revoked,
            };
            match (unsettled.owed, outcome) {
                (Owed::Outcome, _) => {
                    self.sessions
                        .resolve_source_move(&unsettled.move_id, outcome)
                        .await?;
                    if outcome == MoveOutcome::Committed {
                        peer.call::<method::HandoverResolve>(ask(true))
                            .await
                            .map_err(call_error)?;
                        self.sessions.record_receipt(&unsettled.move_id).await?;
                    }
                }
                (Owed::Receipt, MoveOutcome::Committed) => {
                    self.sessions.record_receipt(&unsettled.move_id).await?;
                }
                (Owed::Revocation, MoveOutcome::Revoked) => {
                    self.sessions.acknowledge_move(&unsettled.move_id).await?;
                }
                (Owed::Receipt | Owed::Revocation, _) => {
                    warn!(
                        move_id = %unsettled.move_id,
                        "the target's answer contradicts this host's record; take the session \
                         back on the host that shall keep it"
                    );
                    return Ok(false);
                }
            }
            Ok::<_, protocol::ProtocolError>(true)
        };
        let done = settled.await;
        if matches!(done, Ok(true)) {
            self.sessions.discard_settled_move(&unsettled.move_id).await;
        }
        done.unwrap_or_else(|error| {
            warn!(
                move_id = %unsettled.move_id,
                code = %error.code,
                "a move is not settled yet"
            );
            false
        })
    }

    /// Tells one peer the claim it has not acknowledged. Whether it has now.
    async fn notify(&self, notice: &PendingNotice) -> bool {
        let told = async {
            let mut peer = self.peers.connect(&notice.peer, self.budget()).await?;
            let answer = peer
                .call::<method::HandoverSupersede>(HandoverSupersedeParams {
                    move_id: notice.move_id.clone(),
                    session_id: notice.session_id.clone(),
                    source_host_id: self.host_id.clone(),
                    epoch: notice.claim.epoch,
                    owner: notice.claim.owner.clone(),
                })
                .await
                .map_err(call_error)?;
            let known = OwnerClaim {
                epoch: answer.epoch,
                owner: answer.owner,
            };
            self.sessions
                .apply_notice_answer(notice, known, &self.host_id)
                .await
        };
        match told.await {
            Ok(()) => true,
            Err(error) => {
                warn!(
                    move_id = %notice.move_id,
                    code = %error.code,
                    "a peer has not taken an ownership notice yet"
                );
                false
            }
        }
    }

    /// How long one of these calls may take.
    fn budget(&self) -> Duration {
        self.sessions.move_limits().stream_idle_timeout
    }
}
