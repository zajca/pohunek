//! `session.*` lifecycle methods.
//!
//! Each handler parses its params, delegates to the shared [`SessionRegistry`],
//! and maps the registry's typed result or error onto a [`Response`]. The
//! registry — not this module — owns all session state and locking; these fns
//! are thin transport glue.

use crate::session_move::peer::PeerLinks;
use crate::session_move::take_over::take_over;
use protocol::{
    ErrorClass, ProtocolError, Request, Response, SessionAdoptParams, SessionAttachParams,
    SessionClaimOwnershipParams, SessionClaimOwnershipResult, SessionDetachParams,
    SessionDetectionParams, SessionDiffParams, SessionId, SessionInputParams, SessionListParams,
    SessionLossGroupsParams, SessionNewHookQuestion, SessionNewParams, SessionNewResult,
    SessionOutputParams, SessionPreparedResult, SessionReadParams, SessionReleaseAgentParams,
    SessionRemoveDiscardingWorkParams, SessionRemoveParams, SessionRemoveTreeParams,
    SessionRenameParams, SessionReportAgentParams, SessionReportNativeIdParams,
    SessionResizeParams, SessionResumeParams, SessionResumeResult, SessionRetentionParams,
    SessionScreenParams, SessionSearchParams, SessionSetMetadataParams, SessionTakeBackParams,
    SessionTakeOverParams, SessionWaitParams, SessionWaitTurnParams,
};

use super::caller_rule::tree_of;
use super::util::{error_value, ok_value, ok_value_bounded, parse_optional_params, parse_params};
use super::{ControlTransport, DaemonState};
use crate::session::{
    rights::CallerClass, validate_session_list_filters, ControlPeer, ProfileChange,
    SessionRegistry, UnconfirmedCleanup,
};

pub(super) async fn handle_session_new(
    request: &Request,
    sessions: &SessionRegistry,
    spawned_by: Option<protocol::SpawnedBy>,
    may_answer_hooks: bool,
) -> Response {
    let params = match parse_params::<SessionNewParams>(request) {
        Ok(params) => params,
        Err(err) => return error_value(request, err),
    };
    let question = match parse_params::<SessionNewHookQuestion>(request) {
        Ok(question) => question,
        Err(err) => return error_value(request, err),
    };
    // Only a caller that may answer is asked; every other start goes on.
    let ask_repo_hooks = question.ask_repo_hooks && may_answer_hooks;
    // `create` only returns `Ok` after a requested initial input was injected
    // (it rolls back and errors otherwise), so a successful create with input
    // set means the input was applied. Echoing this lets a client detect an
    // older daemon that silently ignored `input` (which returns no flag).
    let requested_input = params.input.is_some();
    match sessions
        .create_outcome_asking(params, spawned_by, ask_repo_hooks)
        .await
    {
        Ok(outcome) => {
            let result = SessionNewResult {
                session: outcome.session,
                applied_input: requested_input.then_some(true),
                worktree_source: outcome.worktree_source,
                fetched_ref: outcome.fetched_ref,
                prompt_delivered: outcome.prompt_delivered,
                replayed: outcome.replayed.then_some(true),
            };
            ok_value(request, &result)
        }
        Err(err) => error_value(request, err),
    }
}

/// The origin pair of `request` as the record a created session keeps.
///
/// The envelope validates the pair as a whole, so either both halves are
/// present or neither is.
pub(super) fn request_spawned_by(request: &Request) -> Option<protocol::SpawnedBy> {
    Some(protocol::SpawnedBy {
        session_id: request.origin_session_id()?.clone(),
        daemon_id: request.origin_daemon_id()?.to_owned(),
    })
}

pub(super) async fn handle_session_adopt(
    request: &Request,
    sessions: &SessionRegistry,
) -> Response {
    let params = match parse_params::<SessionAdoptParams>(request) {
        Ok(params) => params,
        Err(err) => return error_value(request, err),
    };
    match sessions.adopt(&params).await {
        Ok(result) => ok_value(request, &result),
        Err(err) => error_value(request, err),
    }
}

/// `session.take_back`: served on the local control socket only, because it
/// decides which host owns a session.
pub(super) async fn handle_session_take_back(request: &Request, state: &DaemonState) -> Response {
    if state.transport != ControlTransport::Local {
        return error_value(
            request,
            ProtocolError::new(
                ErrorClass::Daemon,
                "session_take_back_local_only",
                "taking a session back is served on the local control socket only",
                Some("run the command on the host that runs the daemon".to_owned()),
            ),
        );
    }
    let params = match parse_params::<SessionTakeBackParams>(request) {
        Ok(params) => params,
        Err(err) => return error_value(request, err),
    };
    let own_host_id = match state.governance.host_id() {
        Ok(id) => id.to_string(),
        Err(error) => {
            return error_value(
                request,
                ProtocolError::new(
                    ErrorClass::Daemon,
                    "move_host_identity_unavailable",
                    format!("this host's identity cannot be read: {error}"),
                    None,
                ),
            )
        }
    };
    match state.sessions.take_back(&params, &own_host_id).await {
        Ok(result) => ok_value(request, &result),
        Err(err) => error_value(request, err),
    }
}

/// `session.take_over`: served on the local control socket only, because it
/// decides which host owns a session.
pub(super) async fn handle_session_take_over(request: &Request, state: &DaemonState) -> Response {
    if state.transport != ControlTransport::Local {
        return error_value(request, take_over_local_only());
    }
    let taken = async {
        let params = parse_params::<SessionTakeOverParams>(request)?;
        if !state.sessions.session_move_enabled() {
            return Err(ProtocolError::new(
                ErrorClass::Daemon,
                "session_move_unsupported",
                "this daemon does not move sessions",
                None,
            ));
        }
        let own_host_id = state.governance.host_id().map_err(|error| {
            ProtocolError::new(
                ErrorClass::Daemon,
                "move_host_identity_unavailable",
                format!("this host's identity cannot be read: {error}"),
                None,
            )
        })?;
        let peers = PeerLinks::new(state.discovery.registry().clone());
        Box::pin(take_over(
            &state.sessions,
            &peers,
            &params,
            &own_host_id.to_string(),
        ))
        .await
    };
    match taken.await {
        Ok(result) => ok_value(request, &result),
        Err(err) => error_value(request, err),
    }
}

/// `session.keep`: the note about newer work on the other host is dismissed.
pub(super) async fn handle_session_keep(request: &Request, sessions: &SessionRegistry) -> Response {
    let id = match parse_params::<SessionId>(request) {
        Ok(id) => id,
        Err(err) => return error_value(request, err),
    };
    match sessions.keep_here(&id).await {
        Ok(result) => ok_value(request, &result),
        Err(err) => error_value(request, err),
    }
}

/// `session.prepared`: local socket only, like the take-over it offers.
pub(super) async fn handle_session_prepared(request: &Request, state: &DaemonState) -> Response {
    if state.transport != ControlTransport::Local {
        return error_value(request, take_over_local_only());
    }
    match state.sessions.prepared_sessions().await {
        Ok(sessions) => ok_value(request, &SessionPreparedResult { sessions }),
        Err(err) => error_value(request, err),
    }
}

fn take_over_local_only() -> ProtocolError {
    ProtocolError::new(
        ErrorClass::Daemon,
        "session_take_over_local_only",
        "taking a session over is served on the local control socket only",
        Some("run the command on the host that is to run the session".to_owned()),
    )
}

/// `session.list`: the sessions matching the filters, ordered by id.
///
/// `limit` and `cursor` select one page of the filtered set. A result that
/// does not fit one control line answers `session_list_too_large`, so the
/// caller pages instead of receiving a frame its reader refuses.
pub(super) async fn handle_session_list(request: &Request, sessions: &SessionRegistry) -> Response {
    let params = match parse_optional_params::<SessionListParams>(request) {
        Ok(params) => params,
        Err(err) => return error_value(request, err),
    };
    if let Err(err) = validate_session_list_filters(&params.filters) {
        return error_value(request, err);
    }
    if params.limit == Some(0) {
        return error_value(
            request,
            ProtocolError::bad_request("session.list limit must be at least 1"),
        );
    }
    let mut list = sessions.list().await;
    // The tree is built over the unfiltered list: `TopLevel` keeps an
    // orphan even when its parent was filtered out of view, and `children`
    // counts its direct children whether or not they pass the filters. The
    // counts are collected first because the tree borrows the list.
    let counts: Vec<u32> = {
        let tree = protocol::SessionTree::new(&list);
        list.iter()
            .map(|session| tree.child_count(&session.id))
            .collect()
    };
    for (session, count) in list.iter_mut().zip(counts) {
        session.children = Some(count);
    }
    if !params.filters.is_empty() {
        // `retain` cannot close over the tree (it borrows the drained
        // list), so the answer is rebuilt from a keep-vector instead.
        let tree = protocol::SessionTree::new(&list);
        let keep: Vec<bool> = list
            .iter()
            .map(|session| {
                params
                    .filters
                    .iter()
                    .all(|filter| filter.matches_in(session, &tree))
            })
            .collect();
        let mut kept = Vec::with_capacity(list.len());
        for (session, keep) in std::mem::take(&mut list).into_iter().zip(keep) {
            if keep {
                kept.push(session);
            }
        }
        list = kept;
    }
    // The list is ordered by id, so a page is the run after the cursor id.
    if let Some(cursor) = &params.cursor {
        list.retain(|session| session.id.0.as_str() > cursor.as_str());
    }
    if let Some(limit) = params.limit {
        list.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
    }
    sessions.enrich_native_activity(&mut list).await;
    // Response-only presentation labels, after the activity snapshot: the
    // label reflects the current profile file, not the stored record.
    sessions.enrich_agent_labels(&mut list).await;
    ok_value_bounded(request, &list, ProtocolError::session_list_too_large())
}

pub(super) async fn handle_session_inspect(
    request: &Request,
    sessions: &SessionRegistry,
) -> Response {
    let id = match parse_params::<SessionId>(request) {
        Ok(id) => id,
        Err(err) => return error_value(request, err),
    };
    match sessions.inspect(&id).await {
        Ok(mut info) => {
            sessions
                .enrich_native_activity(std::slice::from_mut(&mut info))
                .await;
            sessions
                .enrich_agent_labels(std::slice::from_mut(&mut info))
                .await;
            info.placement = sessions.live_placement(&id).await;
            sessions.add_refused_connections(&mut info).await;
            sessions.add_login_use(&mut info).await;
            ok_value(request, &info)
        }
        Err(err) => error_value(request, err),
    }
}

pub(super) async fn handle_session_stop(request: &Request, sessions: &SessionRegistry) -> Response {
    let id = match parse_params::<SessionId>(request) {
        Ok(id) => id,
        Err(err) => return error_value(request, err),
    };
    match sessions.stop(&id).await {
        Ok(result) => ok_value(request, &result),
        Err(err) => error_value(request, err),
    }
}

/// The owner's decision on a changed host profile, from the request's flag.
///
/// Accepting a changed profile relaunches the session with whatever the
/// profile now holds (credentials included), so only the local owner socket
/// may ask for it; a remote connection is refused before anything is resolved.
fn profile_change(
    state: &DaemonState,
    accept_profile_change: bool,
) -> Result<ProfileChange, ProtocolError> {
    if accept_profile_change && state.transport != ControlTransport::Local {
        return Err(ProtocolError::new(
            ErrorClass::Daemon,
            "agent_profile_change_local_only",
            "accepting a changed agent profile is served on the local control socket only",
            Some("run the command on the host that runs the daemon".to_owned()),
        ));
    }
    Ok(ProfileChange::requested(accept_profile_change))
}

pub(super) async fn handle_session_resume(request: &Request, state: &DaemonState) -> Response {
    let params = match parse_params::<SessionResumeParams>(request) {
        Ok(params) => params,
        Err(err) => return error_value(request, err),
    };
    let change = match profile_change(state, params.accept_profile_change()) {
        Ok(change) => change,
        Err(err) => return error_value(request, err),
    };
    // Judged before the relaunch, so a question leaves nothing to undo.
    let ask = params.ask_repo_hooks() && super::may_answer_hooks(state).await;
    let hooks_off =
        match super::project_hooks::resume_check(&state.sessions, params.session_id(), ask).await {
            Ok(warning) => warning,
            Err(question) => {
                // A resume that is refused anyway says why instead of asking.
                let refusal = state
                    .sessions
                    .resume_refusal(params.session_id(), change)
                    .await;
                return error_value(request, refusal.unwrap_or(question));
            }
        };
    match state
        .sessions
        .resume_noting_scripts(
            params.session_id(),
            change,
            params.recovery_note(),
            hooks_off,
        )
        .await
    {
        Ok(session) => ok_value(request, &SessionResumeResult { session }),
        Err(err) => error_value(request, err),
    }
}

pub(super) async fn handle_session_remove(
    request: &Request,
    sessions: &SessionRegistry,
) -> Response {
    remove_session(request, sessions, UnconfirmedCleanup::Refuse).await
}

/// `session.remove_accepting_unconfirmed`: `session.remove` that accepts
/// unreadable-marker processes as the only reason a sweep is unconfirmed.
pub(super) async fn handle_session_remove_accepting_unconfirmed(
    request: &Request,
    sessions: &SessionRegistry,
) -> Response {
    remove_session(request, sessions, UnconfirmedCleanup::Accept).await
}

async fn remove_session(
    request: &Request,
    sessions: &SessionRegistry,
    cleanup: UnconfirmedCleanup,
) -> Response {
    let (id, lose_newer_work) = match parse_params::<SessionRemoveParams>(request) {
        Ok(params) => params.into_parts(),
        Err(err) => return error_value(request, err),
    };
    match sessions
        .remove_with_consent(&id, cleanup, lose_newer_work)
        .await
    {
        Ok(result) => ok_value(request, &result),
        Err(err) => error_value(request, err),
    }
}

/// `session.remove_discarding_work`: `session.remove` that also deletes work
/// of the session's sandbox that was not taken out.
pub(super) async fn handle_session_remove_discarding_work(
    request: &Request,
    sessions: &SessionRegistry,
) -> Response {
    let params = match parse_params::<SessionRemoveDiscardingWorkParams>(request) {
        Ok(params) => params,
        Err(err) => return error_value(request, err),
    };
    let cleanup = if params.accept_unconfirmed_cleanup {
        UnconfirmedCleanup::Accept
    } else {
        UnconfirmedCleanup::Refuse
    };
    match sessions
        .remove_discarding_work(&params.session_id, cleanup)
        .await
    {
        Ok(result) => ok_value(request, &result),
        Err(err) => error_value(request, err),
    }
}

/// `session.remove_tree`: remove a session together with its descendants.
pub(super) async fn handle_session_remove_tree(
    request: &Request,
    sessions: &SessionRegistry,
) -> Response {
    let params = match parse_params::<SessionRemoveTreeParams>(request) {
        Ok(params) => params,
        Err(err) => return error_value(request, err),
    };
    match crate::session::remove_tree::remove_tree(sessions, &params).await {
        Ok(result) => ok_value(request, &result),
        Err(err) => error_value(request, err),
    }
}

/// `session.loss_groups`: list the lost sessions by loss group, with the
/// recovery preflight when asked. Read-only.
pub(super) async fn handle_session_loss_groups(
    request: &Request,
    sessions: &SessionRegistry,
) -> Response {
    let params = match parse_optional_params::<SessionLossGroupsParams>(request) {
        Ok(params) => params,
        Err(err) => return error_value(request, err),
    };
    match sessions.loss_groups(&params).await {
        Ok(result) => ok_value(request, &result),
        Err(err) => error_value(request, err),
    }
}

/// `session.retention.sweep`: run one retention sweep now.
///
/// Refusals for callers the daemon cannot place (`Unknown`,
/// `Unattributed`) follow one fail-closed rule for the whole sweep,
/// `dry_run` included.
pub(super) async fn handle_session_retention_sweep(
    request: &Request,
    state: &DaemonState,
    caller: &CallerClass,
) -> Response {
    let params = match parse_optional_params::<SessionRetentionParams>(request) {
        Ok(params) => params,
        Err(err) => return error_value(request, err),
    };
    // Owner callers sweep with owner rights: the local owner socket, the
    // overlay, a `shell` runtime session no session spawned, and a session
    // whose profile sets `[rights] owner_equivalent`. A managed
    // session sweeps only its own strict subtree; callers the daemon cannot
    // place are refused.
    let subtree = match tree_of(request, state, caller).await {
        Ok(subtree) => subtree,
        Err(err) => return error_value(request, err),
    };
    match state.sessions.sweep_retention_as(&params, subtree).await {
        Ok(result) => ok_value(request, &result),
        Err(err) => error_value(request, err),
    }
}

pub(super) async fn handle_session_attach(
    request: &Request,
    sessions: &SessionRegistry,
) -> Response {
    let params = match parse_params::<SessionAttachParams>(request) {
        Ok(params) => params,
        Err(err) => return error_value(request, err),
    };
    match sessions.attach(&params).await {
        Ok(result) => ok_value(request, &result),
        Err(err) => error_value(request, err),
    }
}

pub(super) async fn handle_session_detach(
    request: &Request,
    sessions: &SessionRegistry,
) -> Response {
    let params = match parse_params::<SessionDetachParams>(request) {
        Ok(params) => params,
        Err(err) => return error_value(request, err),
    };
    let result = sessions.detach(&params.stream_id).await;
    ok_value(request, &result)
}

pub(super) async fn handle_session_claim_ownership(
    request: &Request,
    sessions: &SessionRegistry,
) -> Response {
    let params = match parse_params::<SessionClaimOwnershipParams>(request) {
        Ok(params) => params,
        Err(err) => return error_value(request, err),
    };
    let result = SessionClaimOwnershipResult {
        is_owner: sessions.claim_stream_ownership(&params.stream_id).await,
    };
    ok_value(request, &result)
}

pub(super) async fn handle_session_resize(
    request: &Request,
    sessions: &SessionRegistry,
) -> Response {
    let params = match parse_params::<SessionResizeParams>(request) {
        Ok(params) => params,
        Err(err) => return error_value(request, err),
    };
    let result = match params.attach.as_deref() {
        Some(attach) => {
            sessions
                .resize_from_attach(&params.session_id, params.cols, params.rows, attach)
                .await
        }
        None => {
            sessions
                .resize(&params.session_id, params.cols, params.rows)
                .await
        }
    };
    match result {
        Ok(result) => ok_value(request, &result),
        Err(err) => error_value(request, err),
    }
}

pub(super) async fn handle_session_set_metadata(
    request: &Request,
    sessions: &SessionRegistry,
) -> Response {
    let params = match parse_params::<SessionSetMetadataParams>(request) {
        Ok(params) => params,
        Err(err) => return error_value(request, err),
    };
    match sessions
        .set_metadata(&params.session_id, params.metadata)
        .await
    {
        Ok(result) => ok_value(request, &result),
        Err(err) => error_value(request, err),
    }
}

pub(super) async fn handle_session_rename(
    request: &Request,
    sessions: &SessionRegistry,
) -> Response {
    let params = match parse_params::<SessionRenameParams>(request) {
        Ok(params) => params,
        Err(err) => return error_value(request, err),
    };
    match sessions.rename(&params.session_id, params.name).await {
        Ok(result) => ok_value(request, &result),
        Err(err) => error_value(request, err),
    }
}

pub(super) async fn handle_session_diff(request: &Request, sessions: &SessionRegistry) -> Response {
    let params = match parse_params::<SessionDiffParams>(request) {
        Ok(params) => params,
        Err(err) => return error_value(request, err),
    };
    match sessions.diff(&params.session_id, params.base).await {
        Ok(result) => ok_value(request, &result),
        Err(err) => error_value(request, err),
    }
}

pub(super) async fn handle_session_input(
    request: &Request,
    sessions: &SessionRegistry,
) -> Response {
    let params = match parse_params::<SessionInputParams>(request) {
        Ok(params) => params,
        Err(err) => return error_value(request, err),
    };
    match sessions.input(params).await {
        Ok(result) => ok_value(request, &result),
        Err(err) => error_value(request, err),
    }
}

pub(super) async fn handle_session_screen(
    request: &Request,
    sessions: &SessionRegistry,
) -> Response {
    let params = match parse_params::<SessionScreenParams>(request) {
        Ok(params) => params,
        Err(err) => return error_value(request, err),
    };
    match sessions.screen(params.session_id()).await {
        Ok(result) => ok_value(request, &result),
        Err(err) => error_value(request, err),
    }
}

pub(super) async fn handle_session_detection(
    request: &Request,
    sessions: &SessionRegistry,
) -> Response {
    let params = match parse_params::<SessionDetectionParams>(request) {
        Ok(params) => params,
        Err(err) => return error_value(request, err),
    };
    match sessions.detection(params.session_id()).await {
        Ok(result) => ok_value_bounded(
            request,
            &result,
            ProtocolError::session_detection_response_too_large(),
        ),
        Err(err) => error_value(request, err),
    }
}

pub(super) async fn handle_session_read(request: &Request, sessions: &SessionRegistry) -> Response {
    let params = match parse_params::<SessionReadParams>(request) {
        Ok(params) => params,
        Err(err) => return error_value(request, err),
    };
    match sessions.session_read(&params).await {
        Ok(result) => ok_value(request, &result),
        Err(err) => error_value(request, err),
    }
}

pub(super) async fn handle_session_output(
    request: &Request,
    sessions: &SessionRegistry,
) -> Response {
    let params = match parse_params::<SessionOutputParams>(request) {
        Ok(params) => params,
        Err(err) => return error_value(request, err),
    };
    match sessions.output(&params).await {
        Ok(result) => ok_value(request, &result),
        Err(err) => error_value(request, err),
    }
}

pub(super) async fn handle_session_search(
    request: &Request,
    sessions: &SessionRegistry,
) -> Response {
    let params = match parse_params::<SessionSearchParams>(request) {
        Ok(params) => params,
        Err(err) => return error_value(request, err),
    };
    match sessions.search(&params).await {
        Ok(result) => ok_value(request, &result),
        Err(err) => error_value(request, err),
    }
}

pub(super) async fn handle_session_wait(request: &Request, sessions: &SessionRegistry) -> Response {
    let params = match parse_params::<SessionWaitParams>(request) {
        Ok(params) => params,
        Err(err) => return error_value(request, err),
    };
    match sessions.wait(&params).await {
        Ok(result) => ok_value(request, &result),
        Err(err) => error_value(request, err),
    }
}

pub(super) async fn handle_session_wait_turn(
    request: &Request,
    sessions: &SessionRegistry,
) -> Response {
    let params = match parse_params::<SessionWaitTurnParams>(request) {
        Ok(params) => params,
        Err(err) => return error_value(request, err),
    };
    match sessions.wait_turn(&params).await {
        Ok(result) => ok_value(request, &result),
        Err(err) => error_value(request, err),
    }
}

pub(super) async fn handle_session_report_native_id(
    request: &Request,
    sessions: &SessionRegistry,
    peer: Option<&ControlPeer>,
) -> Response {
    let params = match parse_params::<SessionReportNativeIdParams>(request) {
        Ok(params) => params,
        Err(err) => return error_value(request, err),
    };
    match sessions.report_native_id(params, peer).await {
        Ok(result) => ok_value(request, &result),
        Err(err) => error_value(request, err),
    }
}

pub(super) async fn handle_session_report_agent(
    request: &Request,
    sessions: &SessionRegistry,
) -> Response {
    let params = match parse_params::<SessionReportAgentParams>(request) {
        Ok(params) => params,
        Err(err) => return error_value(request, err),
    };
    match sessions.try_report_agent(params).await {
        Ok(result) => ok_value(request, &result),
        Err(err) => error_value(request, err),
    }
}

pub(super) async fn handle_session_release_agent(
    request: &Request,
    sessions: &SessionRegistry,
) -> Response {
    let params = match parse_params::<SessionReleaseAgentParams>(request) {
        Ok(params) => params,
        Err(err) => return error_value(request, err),
    };
    match sessions.try_release_agent(params).await {
        Ok(result) => ok_value(request, &result),
        Err(err) => error_value(request, err),
    }
}
