//! `session rm` of one session.

// Rust guideline compliant 2026-12-23

use protocol::{
    SessionId, SessionRemoveDiscardingWorkParams, SessionRemoveParams, SANDBOX_WORK_NOT_TAKEN_CODE,
};

use super::{missing_consent_method_hint, render_remove_human, run_remove_tree, with_wait_notice};
use crate::client::{Client, PinnedHost};
use crate::commands::sandbox;
use crate::commands::session_labels::{accept_loss, newer_work_refusal};
use crate::error::CliError;
use crate::paths::Paths;
use crate::target::Target;

/// Whether `error` refuses to lose sandbox work and the person at the terminal
/// says to delete it.
fn would_lose_work(error: &CliError, session: &str, json: bool) -> bool {
    error.to_protocol_error().code == SANDBOX_WORK_NOT_TAKEN_CODE
        && sandbox::may_ask(json)
        && sandbox::confirm_loss(&format!(
            "The sandbox of {session} holds work that was not taken out. \
             Delete it with the session? [y/N] "
        ))
}

/// Run `session rm` against the daemon for `host`.
///
/// Removal evicts the session from the daemon's registry, stopping it first if
/// it is still live. Unlike `stop`, the session no longer appears in `list`.
///
/// `accept_unconfirmed_cleanup` is the operator's consent, for this call only,
/// to remove a session whose runtime processes could not be proven gone solely
/// because same-user processes with unreadable environments may belong to it.
/// It selects the `session.remove_accepting_unconfirmed` method; without it
/// the refusing `session.remove` is called. `with_children` removes the named
/// session together with its descendants through `session.remove_tree`, which
/// needs a daemon that advertises `session_remove_tree_supported`.
///
/// `discard_work` also deletes work of the session's sandbox that was not taken
/// out. Without it such a removal is refused, and a person at a terminal is
/// asked once.
///
/// # Errors
///
/// Returns [`CliError`] if the daemon is unreachable, the host cannot be
/// resolved, the daemon rejects the request, or the payload does not match the
/// contract.
#[expect(
    clippy::fn_params_excessive_bools,
    clippy::too_many_arguments,
    reason = "one per command flag"
)]
pub(crate) async fn run_remove(
    host: &PinnedHost,
    paths: &Paths,
    target: &Target,
    accept_unconfirmed_cleanup: bool,
    with_children: bool,
    discard_work: bool,
    yes: bool,
    json: bool,
) -> Result<bool, CliError> {
    if with_children {
        return run_remove_tree(host, paths, target, accept_unconfirmed_cleanup, json).await;
    }
    let mut sdk = Client::connect_pinned(host, paths).await?.into_sdk();
    let session_id = SessionId(target.session_id.clone());
    let notice = || {
        format!(
            "waiting for the daemon to remove {}: it stops the session's processes first",
            target.session_id
        )
    };
    let discard = SessionRemoveDiscardingWorkParams {
        session_id: session_id.clone(),
        accept_unconfirmed_cleanup,
    };
    let removed = if discard_work {
        with_wait_notice(sdk.session_remove_discarding_work(discard), json, notice).await?
    } else {
        let mut params = SessionRemoveParams::Id(session_id.clone());
        loop {
            let asked: Result<_, CliError> = if accept_unconfirmed_cleanup {
                with_wait_notice(
                    sdk.session_remove_accepting_unconfirmed(params.clone()),
                    json,
                    notice,
                )
                .await
                .map_err(missing_consent_method_hint)
            } else {
                with_wait_notice(sdk.session_remove(params.clone()), json, notice).await
            };
            match asked {
                Ok(removed) => break removed,
                Err(error) if would_lose_work(&error, &target.session_id, json) => {
                    break with_wait_notice(
                        sdk.session_remove_discarding_work(discard),
                        json,
                        notice,
                    )
                    .await?;
                }
                Err(error) => {
                    let Some(refused) = newer_work_refusal(&error) else {
                        return Err(sandbox::on_host(error, host.label(), &target.session_id));
                    };
                    // The daemon judges; this only carries the person's answer.
                    if !accept_loss(refused, host, target, yes, json)? {
                        return Ok(false);
                    }
                    params = SessionRemoveParams::losing_newer_work(session_id.clone());
                }
            }
        }
    };

    if json {
        print!("{}", crate::commands::render_json(&removed)?);
    } else {
        print!("{}", render_remove_human(&target.session_id, &removed));
    }
    Ok(true)
}
