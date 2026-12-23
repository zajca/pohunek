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

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use overlay::OverlayRegistry;
use protocol::{
    method, HandoverOutcome, HandoverResolveParams, HandoverSupersedeParams, MoveStep, SessionId,
};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::drive::{past_deadline, Driver};
use super::peer::{call_error, PeerLinks};
use super::prepare::Preparer;
use crate::governance::{HostGovernanceError, HostGovernanceService};
use crate::session::{Owed, OwnerClaim, PendingNotice, SessionRegistry, TurnState, UnsettledMove};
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
    config_dir: &Path,
) -> Result<(), HostGovernanceError> {
    let settler = Settler::new(
        sessions.clone(),
        PeerLinks::new(overlays.clone()),
        governance.host_id()?.to_string(),
    )
    .with_config_dir(config_dir);
    let stop = CancellationToken::new();
    let stopping = stop.clone();
    tasks.spawn(
        "move_settlement",
        Stage::Driver,
        move || stopping.cancel(),
        settler.run(stop),
    );
    if sessions.session_move_enabled() {
        let preparer = Preparer::new(
            sessions.clone(),
            PeerLinks::new(overlays.clone()),
            governance.host_id()?.to_string(),
            config_dir,
        );
        let stop = CancellationToken::new();
        let stopping = stop.clone();
        tasks.spawn(
            "move_preparation",
            Stage::Driver,
            move || stopping.cancel(),
            preparer.run(stop),
        );
    }
    Ok(())
}

/// What one pass needs to reach the other hosts.
#[derive(Debug, Clone)]
pub(crate) struct Settler {
    sessions: SessionRegistry,
    peers: PeerLinks,
    host_id: String,
    /// The directory of `move.toml`; without one no requested move is carried.
    config_dir: Option<Arc<Path>>,
}

impl Settler {
    pub(crate) fn new(sessions: SessionRegistry, peers: PeerLinks, host_id: String) -> Self {
        Self {
            sessions,
            peers,
            host_id,
            config_dir: None,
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

    /// Lets the settlement carry out what sessions asked for, with the
    /// `move.toml` of `config_dir`.
    pub(crate) fn with_config_dir(mut self, config_dir: &Path) -> Self {
        self.config_dir = Some(Arc::from(config_dir));
        self
    }

    /// Starts a waiter for every requested move nobody carries, and ends the
    /// requests that lapsed or lost their session. Whether a request stands.
    async fn carry_requests(&self) -> bool {
        let Some(config_dir) = &self.config_dir else {
            return false;
        };
        let requests = match self.sessions.pending_requests().await {
            Ok(requests) => requests,
            Err(error) => {
                warn!(code = %error.code, "requested moves cannot be read");
                return true;
            }
        };
        let standing = !requests.is_empty();
        for record in requests {
            let driver = Driver {
                sessions: self.sessions.clone(),
                peers: self.peers.clone(),
                host_id: self.host_id.clone(),
                config_dir: Arc::clone(config_dir),
                #[cfg(test)]
                halt: None,
            };
            if record.step == MoveStep::Requested {
                let id = SessionId(record.session_id.clone());
                if past_deadline(&record) {
                    driver.give_up(&record, "request_expired").await;
                } else if self.sessions.turn_state(&id).await == TurnState::Gone {
                    driver.give_up(&record, "session_stopped").await;
                }
            } else if let Some(driven) = self.sessions.try_drive_move(&record.move_id) {
                self.sessions.spawn_move(async move {
                    Box::pin(driver.carry_waiting(&record.move_id)).await;
                    drop(driven);
                });
            }
        }
        standing
    }

    /// Asks every peer once about what is owed. Whether something still is.
    pub(crate) async fn pass(&self) -> bool {
        let mut owed = self.carry_requests().await;
        match self.sessions.stranded_moves().await {
            Ok(stranded) => {
                for move_id in stranded {
                    if let Err(error) = self
                        .sessions
                        .rollback_source_move(&move_id, "interrupted")
                        .await
                    {
                        warn!(move_id, code = %error.code, "a stopped move was not rolled back");
                        owed = true;
                    }
                }
            }
            Err(error) => {
                warn!(code = %error.code, "stopped moves cannot be read");
                owed = true;
            }
        }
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
                // The target started the session from this move after it was
                // given up here, and this host has heard that it did.
                (Owed::Revocation, MoveOutcome::Committed)
                    if self
                        .sessions
                        .is_taken_over(
                            &SessionId(unsettled.session_id.clone()),
                            &unsettled.peer,
                            unsettled.epoch_to,
                        )
                        .await =>
                {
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
                    checkpoint_id: notice.checkpoint_id.clone(),
                    newer_work_dropped: notice.newer_work_dropped,
                })
                .await
                .map_err(call_error)?;
            let known = OwnerClaim {
                epoch: answer.epoch,
                owner: answer.owner,
            };
            self.sessions
                .apply_notice_answer(notice, known, answer.newer_work, &self.host_id)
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
