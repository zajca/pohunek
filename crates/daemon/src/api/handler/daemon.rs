//! Daemon-scoped methods: `daemon.health` and `daemon.doctor`.

use overlay::OverlayRegistry;
use protocol::{ProtocolError, Request, Response};

use super::util::{error_value, ok_value, selected_version};
use super::ControlTransport;
use super::HealthInfo;
use crate::governance::HostGovernanceService;
use crate::session::SessionRegistry;

/// `daemon.health`: report daemon version + the protocol version of this connection.
pub(super) fn handle_health(request: &Request, health: &HealthInfo) -> Response {
    ok_value(
        request,
        &protocol::DaemonHealthResult {
            status: "ok".to_owned(),
            daemon_version: health.daemon_version.clone(),
            protocol_version: selected_version(request),
        },
    )
}

/// `daemon.doctor`: run host-side self-checks off the async runtime.
pub(super) async fn handle_daemon_doctor(
    request: &Request,
    governance: &HostGovernanceService,
    sessions: &SessionRegistry,
    overlays: &OverlayRegistry,
    overlays_from_file: bool,
    transport: ControlTransport,
) -> Response {
    if !request.params().is_null() {
        return error_value(
            request,
            ProtocolError::bad_request("daemon.doctor does not accept params"),
        );
    }
    let paths = match crate::Paths::resolve() {
        Ok(paths) => paths,
        Err(err) => {
            return error_value(
                request,
                ProtocolError::new(
                    protocol::ErrorClass::Configuration,
                    "paths_unavailable",
                    format!("failed to resolve daemon paths: {err}"),
                    Some("set the required XDG environment variables and retry".to_owned()),
                ),
            );
        }
    };
    let overlay_diagnostics =
        pohunek_client::diagnose_overlays(overlays, hostcheck::OVERLAY_PROBE_BUDGET).await;
    let referenced = match sessions.retained_package_pins().await {
        Ok(pins) => Some(pins.into_known()),
        Err(error) => {
            tracing::warn!(%error, "the sessions that pin packages cannot be listed");
            None
        }
    };
    let search_path = sessions.refreshed_search_path().await;
    // Checks of the running host that the report takes as they are.
    let mut host_checks = match sessions.memory_diagnostics() {
        Some(diagnostics) => diagnostics.checks().await,
        None => Vec::new(),
    };
    if let Some(host) = sessions.sandbox_host() {
        host_checks.extend(host.doctor_check().await);
    }
    match crate::doctor::report_with_memory(
        &paths,
        governance,
        sessions.active_supervision(),
        sessions.package_authority().catalog_trust(),
        sessions.profiles(),
        sessions.inspect_base_environment(&search_path),
        search_path.to_os_string(),
        hostcheck::OverlayChecks {
            diagnostics: &overlay_diagnostics,
            from_file: overlays_from_file,
        },
        transport == ControlTransport::Local,
        sessions.rejected_lines_state().await,
        &sessions.live_placements().await,
        &sessions.root_findings().await,
        sessions.probe_clock(),
        sessions.doctor_probe_budget(),
        referenced.as_ref(),
        host_checks,
    )
    .await
    {
        Ok(report) => ok_value(request, &protocol::DaemonDoctorResult { report }),
        Err(_error) => error_value(
            request,
            ProtocolError::new(
                protocol::ErrorClass::Daemon,
                "doctor_task_panicked",
                "daemon doctor task panicked".to_owned(),
                Some("retry the request; if it repeats, inspect daemon logs".to_owned()),
            ),
        ),
    }
}
