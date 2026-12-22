//! Which `session.new` parameters need a capability of the daemon.

// Rust guideline compliant 2026-12-22

use protocol::{ProtocolError, SessionNewParams, ATTENTION_CHILDREN_METADATA_KEY};

use crate::{Client, ClientError};

/// Refuses parameters the daemon behind `client` would drop silently.
///
/// # Errors
///
/// Returns the `*_unsupported` refusal of the first such parameter, or the
/// failure of the `host.inspect` probe.
pub(crate) async fn admit(
    client: &mut Client,
    params: &SessionNewParams,
    host: Option<&str>,
) -> Result<(), ClientError> {
    // A daemon that predates `secret_env` drops the field and would start the
    // agent without its credential, one that predates `client_request_id`
    // would create a second session on a retry, one that predates
    // `context_package_digest` would leave the context files unpinned, one
    // that predates `fetch_ref` would silently drop the extra fetch, one
    // that predates `agent_options` would launch every option with its
    // default, one that predates `skip_repo_hooks` would run the
    // repository's hooks, one that predates `sandbox` would start the agent
    // on the host, and one that predates attention isolation would store
    // the reserved flag without honoring it, so the flags are checked on
    // the same connection before any of them leaves the process.
    if !params.secret_env.is_empty()
        || params.client_request_id.is_some()
        || params.context_package_digest.is_some()
        || params.fetch_ref.is_some()
        || !params.agent_options.is_empty()
        || params.skip_repo_hooks
        || params.sandbox
        || new_params_set_attention_flag(params)
    {
        let capabilities = client
            .host_inspect_with(protocol::HostInspectParams {
                skip_runtime_probes: Some(true),
            })
            .await?;
        if !params.secret_env.is_empty() && !capabilities.session_new_secret_env_supported {
            return Err(ClientError::Protocol(
                ProtocolError::session_new_secret_env_unsupported(host),
            ));
        }
        if params.client_request_id.is_some() && !capabilities.session_new_request_id_supported {
            return Err(ClientError::Protocol(
                ProtocolError::session_new_request_id_unsupported(host),
            ));
        }
        if params.context_package_digest.is_some()
            && !capabilities.session_new_context_pin_supported
        {
            return Err(ClientError::Protocol(
                ProtocolError::session_new_context_pin_unsupported(host),
            ));
        }
        if params.fetch_ref.is_some() && !capabilities.session_new_fetch_ref_supported {
            return Err(ClientError::Protocol(
                ProtocolError::session_new_fetch_ref_unsupported(host),
            ));
        }
        if !params.agent_options.is_empty() && !capabilities.session_new_agent_options_supported {
            return Err(ClientError::Protocol(
                ProtocolError::session_new_agent_options_unsupported(host),
            ));
        }
        if params.skip_repo_hooks && !capabilities.session_new_skip_repo_hooks_supported {
            return Err(ClientError::Protocol(
                ProtocolError::session_new_skip_repo_hooks_unsupported(host),
            ));
        }
        if params.sandbox && !capabilities.session_new_sandbox_supported {
            return Err(ClientError::Protocol(
                ProtocolError::session_new_sandbox_unsupported(host),
            ));
        }
        if new_params_set_attention_flag(params)
            && !capabilities.session_attention_isolation_supported
        {
            return Err(ClientError::Protocol(
                ProtocolError::session_attention_isolation_unsupported(host),
            ));
        }
    }
    Ok(())
}

/// Whether `session.new` params set the reserved attention flag.
///
/// Only the reserved metadata value sets the flag; `session.new` carries
/// plain `String` values with no clearing form.
fn new_params_set_attention_flag(params: &SessionNewParams) -> bool {
    params
        .metadata
        .contains_key(ATTENTION_CHILDREN_METADATA_KEY)
}
