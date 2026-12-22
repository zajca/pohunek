//! `move.*`, the owner's allow-list, and `handover.*`, what a peer daemon asks.
//!
//! Every peer method passes [`admitted_source`]: it is served on an overlay
//! connection only, to a host the `receive` list admits.

// Rust guideline compliant 2026-06-26

use std::path::Path;

use protocol::{
    ErrorClass, HandoverResolveParams, HandoverResolveResult, HandoverSupersedeParams,
    HandoverSupersedeResult, HostRef, MoveAllowSourceParams, MoveAllowTargetParams, MoveSendEntry,
    ProtocolError, Request, Response,
};

use super::util::{error_value, ok_value, parse_params};
use super::{ControlTransport, DaemonState};
use crate::session_move::admission;
use crate::session_move::allow_list::{self, AllowListError};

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

/// `handover.resolve`: the durable answer of a move, revoking it when this host
/// has not committed it.
pub(super) async fn handle_handover_resolve(request: &Request, state: &DaemonState) -> Response {
    let resolved = async {
        let params = parse_params::<HandoverResolveParams>(request)?;
        let source = admitted_source(state, &params.source_host_id).await?;
        let outcome = state
            .sessions
            .resolve_incoming_move(&params.session_id, &params.move_id, params.epoch_to, source)
            .await?;
        Ok(HandoverResolveResult { outcome })
    };
    respond(request, resolved.await)
}

/// `handover.supersede`: the caller took a moved session back.
pub(super) async fn handle_handover_supersede(request: &Request, state: &DaemonState) -> Response {
    let superseded = async {
        let params = parse_params::<HandoverSupersedeParams>(request)?;
        let source = admitted_source(state, &params.source_host_id).await?;
        let effect = state
            .sessions
            .supersede_from_peer(&params.session_id, &params.move_id, params.epoch, source)
            .await?;
        Ok(HandoverSupersedeResult { effect })
    };
    respond(request, superseded.await)
}

/// Who is calling, when the allow-list admits it.
async fn admitted_source(
    state: &DaemonState,
    source_host_id: &str,
) -> Result<HostRef, ProtocolError> {
    let (ControlTransport::Remote, Some(address)) = (state.transport, state.remote_peer) else {
        return Err(ProtocolError::move_peer_not_allowed(
            "not_an_overlay_caller",
        ));
    };
    let dir = config_dir(state)?;
    let identity = admission::identify(state.discovery.registry(), address.ip()).await?;
    let list = blocking(dir, allow_list::load).await?;
    admission::admit_source(&list, source_host_id, &identity)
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
