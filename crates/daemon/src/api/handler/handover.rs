//! `move.*`, the owner's allow-list, and `handover.*`, what a peer daemon asks.
//!
//! Every peer method passes [`move_peer`]: it is served on an overlay
//! connection only, to the peer a move records or a host the `receive` list
//! admits.

// Rust guideline compliant 2026-06-26

use std::path::Path;

use protocol::{
    ErrorClass, HandoverCheckParams, HandoverOpenParams, HandoverOutcome,
    HandoverPrepareCompleteParams, HandoverPrepareDropParams, HandoverPrepareDropResult,
    HandoverPrepareParams, HandoverResolveParams, HandoverResolveResult, HandoverStageParams,
    HandoverStageResult, HandoverSupersedeParams, HandoverSupersedeResult, HostRef,
    MoveAllowSourceParams, MoveAllowTargetParams, MoveSendEntry, ProtocolError, Request, Response,
    SessionId, SessionMoveCancelParams, SessionMoveCancelResult, SessionMoveParams,
};

use super::util::{error_value, ok_value, parse_params};
use super::{ControlTransport, DaemonState};
use crate::session::OwnerClaim;
use crate::session_move::admission;
use crate::session_move::allow_list::{self, AllowListError};
use crate::session_move::drive::{Asked, Driver};
use crate::session_move::peer::PeerLinks;
use crate::store::{MoveRequester, MoveRole};

/// `move.peers`: the allow-list of this host.
pub(super) async fn handle_move_peers(request: &Request, state: &DaemonState) -> Response {
    let listed = match config_dir(state) {
        Ok(dir) => blocking(dir, allow_list::load).await,
        Err(error) => Err(error),
    };
    respond(request, listed)
}

/// `move.allow_target`: local socket only, because it widens where sessions go.
pub(super) async fn handle_move_allow_target(request: &Request, state: &DaemonState) -> Response {
    let written = async {
        let dir = local_config_dir(state)?;
        let params = parse_params::<MoveAllowTargetParams>(request)?;
        let entry = MoveSendEntry {
            peer: params.peer,
            projects: params.projects,
            session_may_move: params.session_may_move,
            on_lid_close: params.on_lid_close,
            prepare: params.prepare,
        };
        blocking(dir, move |dir| allow_list::allow_target(dir, entry)).await
    };
    respond(request, written.await)
}

/// `move.allow_source`: local socket only, because it widens who may send.
pub(super) async fn handle_move_allow_source(request: &Request, state: &DaemonState) -> Response {
    let written = async {
        let dir = local_config_dir(state)?;
        let peer = parse_params::<MoveAllowSourceParams>(request)?.peer;
        blocking(dir, move |dir| allow_list::allow_source(dir, peer)).await
    };
    respond(request, written.await)
}

/// `session.move`: plans a move and starts it. It is refused while this daemon
/// does not offer moves.
pub(super) async fn handle_session_move(request: &Request, state: &DaemonState) -> Response {
    let moved = async {
        let params = parse_params::<SessionMoveParams>(request)?;
        if !state.sessions.session_move_enabled() {
            return Err(ProtocolError::new(
                ErrorClass::Daemon,
                "session_move_unsupported",
                "this daemon does not move sessions",
                None,
            ));
        }
        let driver = Driver {
            sessions: state.sessions.clone(),
            peers: PeerLinks::new(state.discovery.registry().clone()),
            host_id: own_host_id(state)?,
            config_dir: config_dir(state)?,
            #[cfg(test)]
            halt: None,
        };
        let asked_by = requester(state, &params.session_id).await;
        Box::pin(driver.move_session(
            params.session_id,
            &params.to,
            params.plan_only,
            Asked {
                end_background: params.end_background,
                // Nobody answers a question for a session that asks.
                unattended: params.unattended || asked_by == MoveRequester::Session,
                requester: asked_by,
            },
        ))
        .await
    };
    respond(request, moved.await)
}

/// Who asks for a move: the session itself when the caller is placed in it.
async fn requester(state: &DaemonState, id: &SessionId) -> MoveRequester {
    let class = super::caller_class(state).await;
    if class.session() == Some(id) {
        MoveRequester::Session
    } else {
        MoveRequester::Owner
    }
}

/// `session.move_cancel`: withdraws a move that has not started.
pub(super) async fn handle_session_move_cancel(request: &Request, state: &DaemonState) -> Response {
    let cancelled = async {
        let params = parse_params::<SessionMoveCancelParams>(request)?;
        let move_id = state.sessions.cancel_move(&params.session_id).await?;
        Ok(SessionMoveCancelResult { move_id })
    };
    respond(request, cancelled.await)
}

/// `handover.check`: what stands in the way of a move. It needs the live
/// allow-list: a recorded peer gets no new move.
pub(super) async fn handle_handover_check(request: &Request, state: &DaemonState) -> Response {
    let checked = async {
        let params = parse_params::<HandoverCheckParams>(request)?;
        peer_ulid(&params.move_id)?;
        admitted_move_source(state, &params.source_host_id).await?;
        let own = own_host_id(state)?;
        let root = state.sessions.move_root()?;
        state.sessions.preflight_incoming(&params, own, &root).await
    };
    respond(request, checked.await)
}

/// `handover.open`: one part a move is about to send. It needs the live
/// allow-list, like the check.
pub(super) async fn handle_handover_open(request: &Request, state: &DaemonState) -> Response {
    let opened = async {
        let params = parse_params::<HandoverOpenParams>(request)?;
        peer_ulid(&params.move_id)?;
        let source = admitted_move_source(state, &params.source_host_id).await?;
        let root = state.sessions.move_root()?;
        state
            .sessions
            .open_incoming_part(&params, source, root)
            .await
    };
    respond(request, opened.await)
}

/// `handover.prepare`: one part of a capture sent ahead of any move. It needs
/// the live allow-list.
pub(super) async fn handle_handover_prepare(request: &Request, state: &DaemonState) -> Response {
    let opened = async {
        let params = parse_params::<HandoverPrepareParams>(request)?;
        peer_ulid(&params.checkpoint_id)?;
        let source = admitted_move_source(state, &params.source_host_id).await?;
        state.sessions.open_prepared_part(&params, source).await
    };
    respond(request, opened.await)
}

/// `handover.prepare_complete`: keeps a capture whose parts all arrived. It
/// needs the live allow-list.
pub(super) async fn handle_handover_prepare_complete(
    request: &Request,
    state: &DaemonState,
) -> Response {
    let completed = async {
        let params = parse_params::<HandoverPrepareCompleteParams>(request)?;
        peer_ulid(&params.checkpoint_id)?;
        let source = admitted_move_source(state, &params.source_host_id).await?;
        state.sessions.complete_preparation(params, source).await
    };
    respond(request, completed.await)
}

/// `handover.prepare_drop`: removes what this host holds of a session. The
/// host that sent it needs no listing, so removing a host does not strand its
/// data here.
pub(super) async fn handle_handover_prepare_drop(
    request: &Request,
    state: &DaemonState,
) -> Response {
    let dropped = async {
        let params = parse_params::<HandoverPrepareDropParams>(request)?;
        let source = prepare_peer(state, &params.session_id, &params.source_host_id).await?;
        let (dropped, taken_over) = state
            .sessions
            .answer_prepare_drop(&params.session_id, &source)
            .await?;
        Ok(HandoverPrepareDropResult {
            dropped,
            taken_over,
        })
    };
    respond(request, dropped.await)
}

/// Refuses a move or checkpoint id of a peer that is not a ULID as this daemon
/// writes it. The id names a directory of the move data, where other names are
/// this daemon's own.
fn peer_ulid(id: &str) -> Result<(), ProtocolError> {
    match ulid::Ulid::from_string(id) {
        Ok(parsed) if parsed.to_string() == id => Ok(()),
        _ => Err(ProtocolError::bad_request("a move id is not a ULID")),
    }
}

/// Who is calling about the preparation of `session_id`: the peer its record
/// names, or a host the allow-list admits.
async fn prepare_peer(
    state: &DaemonState,
    session_id: &SessionId,
    source_host_id: &str,
) -> Result<HostRef, ProtocolError> {
    let (ControlTransport::Remote, Some(address)) = (state.transport, state.remote_peer) else {
        return Err(ProtocolError::move_peer_not_allowed(
            "not_an_overlay_caller",
        ));
    };
    let identity = admission::identify(state.discovery.registry(), address.ip()).await?;
    let recorded = state
        .sessions
        .prepared_peer(
            session_id,
            source_host_id,
            &identity.overlay,
            &identity.peer_id,
        )
        .await?;
    if let Some(peer) = recorded {
        return Ok(peer);
    }
    let list = blocking(config_dir(state)?, allow_list::load).await?;
    admission::admit_source(&list, source_host_id, &identity)
}

/// Who is calling, when the live allow-list admits it.
pub(in crate::api) async fn admitted_move_source(
    state: &DaemonState,
    source_host_id: &str,
) -> Result<HostRef, ProtocolError> {
    let (ControlTransport::Remote, Some(address)) = (state.transport, state.remote_peer) else {
        return Err(ProtocolError::move_peer_not_allowed(
            "not_an_overlay_caller",
        ));
    };
    let identity = admission::identify(state.discovery.registry(), address.ip()).await?;
    let list = blocking(config_dir(state)?, allow_list::load).await?;
    admission::admit_source(&list, source_host_id, &identity)
}

/// `handover.stage`: imports what a move sent. It needs the live allow-list.
pub(super) async fn handle_handover_stage(request: &Request, state: &DaemonState) -> Response {
    let staged = async {
        let params = parse_params::<HandoverStageParams>(request)?;
        peer_ulid(&params.move_id)?;
        let source = admitted_move_source(state, &params.source_host_id).await?;
        let staged = state
            .sessions
            .stage_incoming_move(
                params.session_id,
                params.move_id,
                params.manifest_digest,
                source,
            )
            .await?;
        Ok(HandoverStageResult {
            branch: staged.branch,
            renamed: staged.renamed,
        })
    };
    respond(request, staged.await)
}

/// `handover.commit`: this host takes the session. It needs the live
/// allow-list; a refusal here does not settle the move.
pub(super) async fn handle_handover_commit(request: &Request, state: &DaemonState) -> Response {
    let committed = async {
        let params = parse_params::<HandoverStageParams>(request)?;
        peer_ulid(&params.move_id)?;
        let source = admitted_move_source(state, &params.source_host_id).await?;
        let outcome = state
            .sessions
            .commit_incoming_move(
                params.session_id,
                params.move_id,
                params.manifest_digest,
                source,
            )
            .await?;
        Ok(HandoverResolveResult { outcome })
    };
    respond(request, committed.await)
}

/// `handover.resolve`: the durable answer of a move, revoking it when this host
/// has not committed it.
pub(super) async fn handle_handover_resolve(request: &Request, state: &DaemonState) -> Response {
    let resolved = async {
        let params = parse_params::<HandoverResolveParams>(request)?;
        peer_ulid(&params.move_id)?;
        let source = move_peer(
            state,
            &params.move_id,
            &params.source_host_id,
            Some(MoveRole::Target),
        )
        .await?;
        let outcome = state
            .sessions
            .resolve_incoming_move(&params.session_id, &params.move_id, params.epoch_to, source)
            .await?;
        match outcome {
            // The answer is durable: the source gets it whatever becomes of
            // the staged data, which a later start reverts if it stays.
            Some(HandoverOutcome::Revoked) => {
                if let Err(error) = state.sessions.discard_incoming(&params.move_id).await {
                    tracing::warn!(
                        code = %error.code,
                        "the staged data of a revoked move was not removed"
                    );
                }
            }
            // A commit whose answer was not durable may have left the session
            // unregistered.
            Some(HandoverOutcome::Committed) => {
                if let Err(error) = state
                    .sessions
                    .finish_commit(&params.session_id, &params.move_id)
                    .await
                {
                    tracing::warn!(
                        code = %error.code,
                        "a committed move was not brought to its start"
                    );
                }
            }
            None => {}
        }
        if params.received && outcome == Some(HandoverOutcome::Committed) {
            state.sessions.record_receipt(&params.move_id).await?;
        }
        Ok(HandoverResolveResult { outcome })
    };
    respond(request, resolved.await)
}

/// `handover.supersede`: a claim of who owns a session.
pub(super) async fn handle_handover_supersede(request: &Request, state: &DaemonState) -> Response {
    let superseded = async {
        let params = parse_params::<HandoverSupersedeParams>(request)?;
        peer_ulid(&params.move_id)?;
        params.checkpoint_id.as_deref().map(peer_ulid).transpose()?;
        let source = claimant(state, &params).await?;
        let own = own_host_id(state)?;
        let claim = OwnerClaim {
            epoch: params.epoch,
            owner: params.owner,
        };
        if params.newer_work_dropped {
            state
                .sessions
                .forget_newer_work_of_peer(&params.session_id, &params.move_id, &source)
                .await?;
        }
        let answer = state
            .sessions
            .supersede_from_peer(
                &params.session_id,
                &params.move_id,
                claim,
                source,
                &own,
                params.checkpoint_id.as_deref(),
            )
            .await?;
        Ok(HandoverSupersedeResult {
            effect: answer.effect,
            epoch: answer.known.epoch,
            owner: answer.known.owner,
            newer_work: answer.newer_work,
        })
    };
    respond(request, superseded.await)
}

/// Who is making the claim `params`: the host this one traces its checkpoint
/// to, or whoever may speak about its move.
async fn claimant(
    state: &DaemonState,
    params: &HandoverSupersedeParams,
) -> Result<HostRef, ProtocolError> {
    if let (Some(checkpoint_id), ControlTransport::Remote, Some(address)) =
        (&params.checkpoint_id, state.transport, state.remote_peer)
    {
        let identity = admission::identify(state.discovery.registry(), address.ip()).await?;
        let traced = state
            .sessions
            .traced_peer(
                &params.session_id,
                checkpoint_id,
                &params.source_host_id,
                &identity.overlay,
                &identity.peer_id,
            )
            .await?;
        if let Some(peer) = traced {
            return Ok(peer);
        }
    }
    move_peer(state, &params.move_id, &params.source_host_id, None).await
}

/// Who is calling about the move `move_id`: the peer its record names, or a
/// host the allow-list admits.
///
/// A recorded peer needs no listing, so removing a host does not strand the
/// moves already made with it.
async fn move_peer(
    state: &DaemonState,
    move_id: &str,
    source_host_id: &str,
    role: Option<MoveRole>,
) -> Result<HostRef, ProtocolError> {
    let (ControlTransport::Remote, Some(address)) = (state.transport, state.remote_peer) else {
        return Err(ProtocolError::move_peer_not_allowed(
            "not_an_overlay_caller",
        ));
    };
    let identity = admission::identify(state.discovery.registry(), address.ip()).await?;
    let recorded = state
        .sessions
        .recorded_peer(
            move_id,
            source_host_id,
            &identity.overlay,
            &identity.peer_id,
            role,
        )
        .await?;
    if let Some(peer) = recorded {
        return Ok(peer);
    }
    let dir = config_dir(state)?;
    let list = blocking(dir, allow_list::load).await?;
    admission::admit_source(&list, source_host_id, &identity)
}

fn own_host_id(state: &DaemonState) -> Result<String, ProtocolError> {
    state
        .governance
        .host_id()
        .map(|id| id.to_string())
        .map_err(|error| {
            ProtocolError::new(
                ErrorClass::Daemon,
                "move_host_identity_unavailable",
                format!("this host's identity cannot be read: {error}"),
                None,
            )
        })
}

fn config_dir(state: &DaemonState) -> Result<std::sync::Arc<Path>, ProtocolError> {
    state.move_config_dir.clone().ok_or_else(|| {
        ProtocolError::new(
            ErrorClass::Daemon,
            "move_config_unavailable",
            "this daemon has no configuration directory for session moves",
            None,
        )
    })
}

fn local_config_dir(state: &DaemonState) -> Result<std::sync::Arc<Path>, ProtocolError> {
    if state.transport != ControlTransport::Local {
        return Err(ProtocolError::new(
            ErrorClass::Daemon,
            "move_allow_local_only",
            "the move allow-list is written on the local control socket only",
            Some("run the command on the host that runs the daemon".to_owned()),
        ));
    }
    config_dir(state)
}

/// Runs one blocking allow-list call off the runtime.
async fn blocking<T: Send + 'static>(
    dir: std::sync::Arc<Path>,
    call: impl FnOnce(&Path) -> Result<T, AllowListError> + Send + 'static,
) -> Result<T, ProtocolError> {
    let failed = |message: String| {
        ProtocolError::new(ErrorClass::Daemon, "move_config_invalid", message, None)
    };
    tokio::task::spawn_blocking(move || call(&dir))
        .await
        .map_err(|error| failed(format!("reading move.toml did not finish: {error}")))?
        .map_err(|error| failed(error.to_string()))
}

fn respond<T: serde::Serialize>(request: &Request, result: Result<T, ProtocolError>) -> Response {
    match result {
        Ok(value) => ok_value(request, &value),
        Err(error) => error_value(request, error),
    }
}
