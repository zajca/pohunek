//! `pohunek host` — discover, list, and inspect remote hosts over the configured
//! overlay.
//!
//! `discover` and `list` enumerate the local host's overlay peers and classify
//! each by probing its daemon control port, so the operator (and any host-switching
//! client) sees which peers run a compatible daemon. Discovery is performed
//! directly by the CLI and uses its owner-private persistent cache, so it does
//! not require a local daemon. `inspect <host>` is a
//! *live* query against a specific host's daemon for its [`HostCapabilities`].
//!
//! Without a persistence store (out of scope for this milestone), the set of
//! "known hosts" is exactly the set of live overlay peers, so `list` and
//! `discover` share one core; they differ only in presentation.

use clap::Subcommand;
use std::fmt::Write as _;
use std::io::Write as _;
use std::process::ExitCode;

use protocol::{
    method, CommandRunParams, HostCapabilities, HostClass, HostGovernanceStatus, HostOwner,
    HostRecord, QuarantineReason, REASON_ADDRESS_AMBIGUOUS, REASON_IDENTITY_TOO_LARGE,
};

use super::plugin::sanitize;
use crate::client::Client;
use crate::error::CliError;
use crate::paths::Paths;

/// Run `host discover` using local overlay state and the standalone cache.
///
/// # Errors
///
/// Returns [`CliError`] when the overlay state cannot be read, the overlay
/// configuration is invalid, or the persistent cache cannot be safely used.
pub(crate) async fn run_discover(refresh: bool, json: bool) -> Result<(), CliError> {
    let cache_dir = Paths::cache_dir_only()?;
    let report = crate::commands::discovery_cache::report(&cache_dir, refresh).await?;
    // Stdout carries the listing only (`--json` stays a bare array); an overlay
    // that was left out is named on stderr.
    for failure in &report.failures {
        eprintln!("{}", failure_note(failure));
    }
    let records = report.records;
    if json {
        print!("{}", crate::commands::render_json(&records)?);
    } else {
        print!("{}", render_records_human(&records));
    }
    Ok(())
}

/// The stderr line that names an overlay a discovery left out.
fn failure_note(failure: &pohunek_client::DiscoveryFailure) -> String {
    format!(
        "note: overlay {} is unavailable ({}); its peers are not listed; run `pohunek doctor`",
        sanitize(&failure.overlay),
        sanitize(&failure.message)
    )
}

/// Run `host list`: the same discovery core as `discover`, emphasizing the
/// name / IP / classification / version columns.
///
/// Without a persistence store, "known hosts" are the live overlay peers, so this
/// shares [`run_discover`]; the human rendering is identical for now.
///
/// # Errors
///
/// Same as [`run_discover`].
pub(crate) async fn run_list(refresh: bool, json: bool) -> Result<(), CliError> {
    run_discover(refresh, json).await
}

/// Enumerate peers through standalone discovery without a local control socket.
pub(crate) async fn fetch_records(
    cache_dir: &std::path::Path,
    refresh: bool,
) -> Result<Vec<HostRecord>, CliError> {
    crate::commands::discovery_cache::records(cache_dir, refresh).await
}

/// Run `host inspect <host>`: a live capability query against the host's daemon.
///
/// # Errors
///
/// Returns [`CliError`] when the host cannot be resolved or reached, or the
/// daemon returns an error or an unexpected payload.
pub(crate) async fn run_inspect(host: &str, paths: &Paths, json: bool) -> Result<(), CliError> {
    let mut client = Client::connect_read(host, paths).await?;
    let caps: HostCapabilities = client.call::<method::HostInspect>(()).await?;

    if json {
        print!("{}", crate::commands::render_json(&caps)?);
    } else {
        print!("{}", render_capabilities_human(host, &caps));
    }
    Ok(())
}

/// Run `host governance inspect <host>` without changing host governance.
///
/// # Errors
///
/// Returns [`CliError`] when the host cannot be resolved or reached, or the
/// daemon rejects the safe inspection request.
pub(crate) async fn run_governance_inspect(
    host: &str,
    paths: &Paths,
    json: bool,
) -> Result<(), CliError> {
    let mut client = Client::connect_read(host, paths).await?;
    let status: HostGovernanceStatus = client.call::<method::HostGovernanceInspect>(()).await?;

    if json {
        print!("{}", crate::commands::render_json(&status)?);
    } else {
        print!("{}", render_governance_human(host, &status));
    }
    Ok(())
}

/// Run `host command run <host> <package> <command>`: one command the package
/// declared, on the named host.
///
/// The request names only the package and the command and the two caps; the CLI
/// has no way to hand the program an argument, a variable, a working directory
/// or input. Success prints the program's stdout byte for byte (or the full
/// reply under `--json`). A `command_*` error is rendered like any CLI error and
/// ends the process with the status of its class; every other failure keeps the
/// generic failure status.
///
/// # Errors
///
/// Returns [`CliError`] when the host cannot be resolved or reached, the reply
/// cannot be decoded, or the daemon returns an error that is not a `command_*`
/// error.
pub(crate) async fn run_command(
    host: &str,
    params: CommandRunParams,
    paths: &Paths,
    json: bool,
) -> Result<ExitCode, CliError> {
    let mut client = Client::connect(host, paths).await?.into_sdk();
    let result = match client.command_run(params).await {
        Ok(result) => result,
        Err(error) => {
            let error = crate::client::map_client_error(error);
            let Some(status) = command_error_status(&error) else {
                return Err(error);
            };
            crate::error::render(&error, json);
            return Ok(ExitCode::from(status));
        }
    };
    if json {
        print!("{}", crate::commands::render_json(&result)?);
    } else {
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(result.output.as_bytes())?;
        stdout.flush()?;
    }
    Ok(ExitCode::SUCCESS)
}

/// The exit status of a `command_*` error, whether the local or a remote daemon
/// returned it.
fn command_error_status(error: &CliError) -> Option<u8> {
    let (CliError::Protocol(protocol)
    | CliError::Client(pohunek_client::ClientError::RemoteProtocol {
        source: protocol, ..
    })) = error
    else {
        return None;
    };
    crate::error::command_exit_code(protocol)
}

/// Status label of this machine's own row.
const LOCAL_STATUS: &str = "local";

/// Render the enumerated hosts as an aligned table.
///
/// This machine's own records come first, named by their own overlay name and
/// routed as `local`: that name selects the local daemon in `--host` on this
/// machine and over the overlay from every peer. Their status carries the result
/// of the probe of their own overlay address. The peers follow, sorted by name
/// (ASCII case-insensitive) and then in discovery order, so one machine that is
/// on two overlays shows as adjacent rows that differ in OVERLAY, FQDN and
/// ROUTE; the rows are never merged.
fn render_records_human(records: &[HostRecord]) -> String {
    let mut ordered = records.iter().collect::<Vec<_>>();
    ordered.sort_by_cached_key(|record| {
        (
            !record.local,
            (!record.local).then(|| display_name(record).to_ascii_lowercase()),
        )
    });
    let route_of = |record: &HostRecord| {
        if record.local {
            return crate::target::LOCAL_HOST.to_owned();
        }
        pohunek_client::pinned_host_id(
            &record.overlay,
            record.peer_id.as_deref(),
            record.fqdn.as_deref(),
        )
        .and_then(|host_id| pohunek_client::remote_host_with_port(&host_id, record.port).ok())
        .unwrap_or_else(|| "-".to_owned())
    };
    let rows = ordered
        .into_iter()
        .map(|record| {
            let (status, mut version) = class_columns(&record.class);
            if let Some(reason) = &record.reason {
                version = match record.class {
                    // No probe ran for a candidate; the reason says why.
                    HostClass::Candidate => reason.clone(),
                    // The probe ran and answered, so a non-probe reason (an
                    // over-cap identity field, an ambiguous address) is shown
                    // next to the version, not as a probe failure.
                    _ if reason == REASON_IDENTITY_TOO_LARGE
                        || reason == REASON_ADDRESS_AMBIGUOUS =>
                    {
                        format!("{version}: {reason}")
                    }
                    _ => format!("probe failed: {reason}"),
                };
            }
            let status = match (record.local, &record.class) {
                (true, HostClass::ReachableDaemon { .. }) => LOCAL_STATUS.to_owned(),
                (true, _) => format!("{LOCAL_STATUS}:{status}"),
                (false, _) => status.to_owned(),
            };
            [
                display_name(record).to_owned(),
                record.overlay.clone(),
                record.fqdn.clone().unwrap_or_else(|| "-".to_owned()),
                route_of(record),
                status,
                version,
            ]
        })
        .collect::<Vec<_>>();
    let headers = ["NAME", "OVERLAY", "FQDN", "ROUTE"];
    let widths: [usize; 4] = std::array::from_fn(|column| {
        rows.iter()
            .map(|row| row[column].len())
            .chain([headers[column].len()])
            .max()
            .unwrap_or(0)
    });

    let mut output = String::new();
    let _ = writeln!(
        output,
        "{:<w0$}  {:<w1$}  {:<w2$}  {:<w3$}  STATUS         VERSION",
        headers[0],
        headers[1],
        headers[2],
        headers[3],
        w0 = widths[0],
        w1 = widths[1],
        w2 = widths[2],
        w3 = widths[3],
    );
    for [name, overlay, fqdn, route, status, version] in rows {
        let _ = writeln!(
            output,
            "{name:<w0$}  {overlay:<w1$}  {fqdn:<w2$}  {route:<w3$}  {status:<13}  {version}",
            w0 = widths[0],
            w1 = widths[1],
            w2 = widths[2],
            w3 = widths[3],
        );
    }
    output
}

/// The NAME cell of a record: its name, else its address, else `-`.
fn display_name(record: &HostRecord) -> &str {
    record
        .name
        .as_deref()
        .or(record.address.as_deref())
        .unwrap_or("-")
}

/// The status label + version cell for a classification.
fn class_columns(class: &HostClass) -> (&'static str, String) {
    match class {
        HostClass::ReachableDaemon { daemon_version } => ("reachable", daemon_version.clone()),
        HostClass::VersionMismatch {
            daemon_protocol_version,
        } => ("version_skew", format!("proto {daemon_protocol_version}")),
        HostClass::Unreachable => ("unreachable", "-".to_owned()),
        HostClass::Candidate => ("candidate", "-".to_owned()),
    }
}

/// Render a host's capability snapshot as a human table.
fn render_capabilities_human(host: &str, caps: &HostCapabilities) -> String {
    let mut output = format!("host {host} capabilities\n");
    let _ = writeln!(output, "  daemon_version:     {}", caps.daemon_version);
    let _ = writeln!(output, "  protocol_version:   {}", caps.protocol_version);
    let _ = writeln!(output, "  git_available:      {}", caps.git_available);
    let _ = writeln!(output, "  worktree_supported: {}", caps.worktree_supported);
    if let Some(hooks) = caps.host_hooks {
        let _ = writeln!(output, "  host_hooks:         {}", host_hook_events(hooks));
    }
    output.push_str("  supported_agents:   ");
    // Agent names are free strings since Part C (base kinds + host profiles).
    output.push_str(&caps.supported_agents.join(", "));
    output.push('\n');
    output.push_str("  runtimes:\n");
    for rt in &caps.runtimes {
        let path = rt.path.as_deref().unwrap_or("-");
        let version = rt.version.as_deref().unwrap_or("-");
        let supported = rt
            .supported
            .map_or("-", |supported| if supported { "true" } else { "false" });
        let home = rt
            .config_home_id
            .as_deref()
            .map(|home| format!(" config_home_id={home}"))
            .unwrap_or_default();
        let label = rt
            .display_name
            .as_deref()
            .map(|name| format!(" display_name={}", sanitize(name)))
            .unwrap_or_default();
        // The audience shows only when the file sets it: the wire omits an
        // absent audience (which means `owner`), so an explicit `owner`
        // stays visible exactly as the file declares it.
        let audience = rt
            .audience
            .map(|audience| format!(" audience={audience}"))
            .unwrap_or_default();
        // A forward-compatible release shows as untested, not refused (#2917).
        let untested = if rt.version_untested { " untested" } else { "" };
        let _ = writeln!(
            output,
            "    {:<8} available={:<5} supported={supported:<5} version={version} path={path}{home}{label}{audience}{untested}",
            rt.agent, rt.available,
        );
    }
    output
}

/// The events the host-global hook layer has a script for, in lifecycle
/// order, or `none`.
fn host_hook_events(hooks: protocol::HostHookScripts) -> String {
    let events: Vec<&str> = [
        (hooks.pre_create, "pre-create"),
        (hooks.post_create, "post-create"),
        (hooks.session_start, "session-start"),
        (hooks.agent_state, "agent-state"),
        (hooks.session_stop, "session-stop"),
        (hooks.pre_remove, "pre-remove"),
        (hooks.post_remove, "post-remove"),
    ]
    .into_iter()
    .filter_map(|(present, event)| present.then_some(event))
    .collect();
    if events.is_empty() {
        "none".to_owned()
    } else {
        events.join(", ")
    }
}

/// Render only public, owner-safe governance information for one daemon route.
fn render_governance_human(host: &str, status: &HostGovernanceStatus) -> String {
    let mut output = format!("host {host} governance\n");
    let _ = writeln!(output, "  host_id:                {}", status.host_id());
    let _ = writeln!(
        output,
        "  approval_key_reference: {}",
        status.approval_key_reference()
    );

    let Some(enrollment) = status.enrollment() else {
        output.push_str("  enrollment:             never enrolled\n");
        output.push_str("  owner:                  absent\n");
        output.push_str("  owner_revision:         absent\n");
        output.push_str("  quarantine:             none\n");
        return output;
    };

    let _ = writeln!(
        output,
        "  relay_id:               {}",
        enrollment.relay_id()
    );
    let _ = writeln!(
        output,
        "  enrollment_status:      {:?}",
        enrollment.status()
    );
    let _ = writeln!(
        output,
        "  enrollment_revision:    {}",
        enrollment.revision()
    );
    if let (Some(owner), Some(revision)) = (status.owner(), status.owner_revision()) {
        match owner {
            HostOwner::Principal(id) => {
                let _ = writeln!(output, "  owner:                  principal {id}");
            }
            HostOwner::Team(id) => {
                let _ = writeln!(output, "  owner:                  team {id}");
            }
        }
        let _ = writeln!(output, "  owner_revision:         {revision}");
    }
    match status.quarantine() {
        Some(QuarantineReason::Unknown) => output.push_str("  quarantine:             unknown\n"),
        Some(reason) => {
            let _ = writeln!(output, "  quarantine:             {reason:?}");
        }
        None => output.push_str("  quarantine:             none\n"),
    }
    output
}

#[cfg(test)]
mod tests {
    use protocol::{
        AgentRuntime, ApprovalKeyReference, EnrollmentInfo, EnrollmentRevision, EnrollmentStatus,
        HostId, OwnerRevision, PrincipalId, ProtocolVersion, RelayId, RuntimeRef, TeamId,
        REASON_DAEMON_VERSION_TOO_LARGE,
    };

    use super::*;

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "one test asserts every capability row of the table"
    )]
    fn renders_capabilities_table() {
        let caps = HostCapabilities {
            daemon_version: "0.1.0".to_owned(),
            protocol_version: ProtocolVersion::new(1).expect("valid protocol version"),
            terminal_read_supported: true,
            output_read_supported: true,
            session_wait_supported: true,
            session_search_supported: false,
            session_wait_turn_supported: true,
            session_new_cwd_supported: true,
            session_new_input_ack_supported: true,
            session_new_secret_env_supported: true,
            session_new_request_id_supported: true,
            session_new_context_pin_supported: true,
            session_new_fetch_ref_supported: true,
            session_attention_isolation_supported: true,
            session_list_tree_filters_supported: true,
            session_retention_selector_supported: true,
            session_remove_tree_supported: false,
            session_loss_groups_supported: false,
            session_adopt_supported: false,
            session_screen_links_supported: false,
            project_hooks_supported: false,
            subscribe_heartbeat: None,
            package_install_commands_supported: true,
            package_install_index_supported: false,
            package_bind_profile_expected_supported: true,
            package_install_index_context_supported: false,
            package_create_profile_supported: true,
            package_create_profile_options_supported: true,
            package_create_profile_program_supported: true,
            package_setup_supported: true,
            package_create_preset_supported: true,
            package_remove_profile_supported: true,
            integration_agent_skill_supported: true,
            package_index_apply_supported: false,
            session_new_branch_source_supported: true,
            supported_agents: vec![
                "shell".to_owned(),
                "codex".to_owned(),
                "claude".to_owned(),
                "hermes".to_owned(),
            ],
            runtimes: vec![
                AgentRuntime {
                    agent: "shell".to_owned(),
                    agent_base: Some(RuntimeRef::shell()),
                    available: true,
                    path: None,
                    version: None,
                    supported: None,
                    version_untested: false,
                    config_home_id: None,
                    display_name: None,
                    audience: None,
                    options: Vec::new(),
                },
                AgentRuntime {
                    agent: "claude".to_owned(),
                    agent_base: Some(RuntimeRef::claude()),
                    available: true,
                    path: Some("/usr/bin/claude".to_owned()),
                    version: None,
                    supported: None,
                    version_untested: false,
                    config_home_id: None,
                    display_name: None,
                    audience: None,
                    options: Vec::new(),
                },
                AgentRuntime {
                    agent: "hermes".to_owned(),
                    agent_base: Some(RuntimeRef::hermes()),
                    available: true,
                    path: Some("/usr/bin/hermes".to_owned()),
                    version: Some("0.20.0".to_owned()),
                    supported: Some(true),
                    version_untested: false,
                    config_home_id: None,
                    display_name: None,
                    audience: None,
                    options: Vec::new(),
                },
            ],
            git_available: true,
            worktree_supported: true,
            session_new_agent_options_supported: true,
            host_hooks: None,
            runtime_api: None,
            runtime_features: Vec::new(),
            session_new_skip_repo_hooks_supported: false,
            session_claim_ownership_supported: false,
            attach_default_ownership: None,
            session_new_sandbox_supported: false,
        };
        let output = render_capabilities_human("host-b", &caps);
        assert!(output.contains("host host-b capabilities"));
        assert!(output.contains("daemon_version:     0.1.0"));
        assert!(output.contains("protocol_version:   1"));
        assert!(output.contains("shell, codex, claude, hermes"));
        assert!(output
            .contains("claude   available=true  supported=-     version=- path=/usr/bin/claude"));
        assert!(output.contains("shell    available=true  supported=-     version=- path=-"));
        assert!(output.contains(
            "hermes   available=true  supported=true  version=0.20.0 path=/usr/bin/hermes"
        ));
        assert!(
            !output.contains("config_home_id"),
            "an entry without an identifier prints none"
        );
    }

    #[test]
    fn capabilities_table_shows_the_config_home_id_when_reported() {
        let caps = HostCapabilities {
            daemon_version: "0.1.0".to_owned(),
            protocol_version: ProtocolVersion::new(1).expect("valid protocol version"),
            supported_agents: vec!["claude".to_owned()],
            runtimes: vec![AgentRuntime {
                agent: "claude".to_owned(),
                agent_base: Some(RuntimeRef::claude()),
                available: true,
                path: Some("/usr/bin/claude".to_owned()),
                version: None,
                supported: None,
                version_untested: false,
                config_home_id: Some("0123456789abcdef0123456789abcdef".to_owned()),
                display_name: None,
                audience: None,
                options: Vec::new(),
            }],
            git_available: true,
            worktree_supported: true,
            terminal_read_supported: true,
            output_read_supported: true,
            session_wait_supported: true,
            session_search_supported: true,
            session_wait_turn_supported: true,
            session_new_cwd_supported: true,
            session_new_input_ack_supported: true,
            session_new_secret_env_supported: true,
            session_new_request_id_supported: true,
            session_new_context_pin_supported: true,
            session_new_fetch_ref_supported: true,
            session_attention_isolation_supported: true,
            session_list_tree_filters_supported: true,
            session_retention_selector_supported: true,
            session_remove_tree_supported: false,
            session_loss_groups_supported: false,
            session_adopt_supported: false,
            session_screen_links_supported: false,
            project_hooks_supported: false,
            subscribe_heartbeat: None,
            package_install_commands_supported: true,
            package_install_index_supported: false,
            package_bind_profile_expected_supported: true,
            package_install_index_context_supported: false,
            package_create_profile_supported: true,
            package_create_profile_options_supported: true,
            package_create_profile_program_supported: true,
            package_setup_supported: true,
            package_create_preset_supported: true,
            package_remove_profile_supported: true,
            integration_agent_skill_supported: true,
            package_index_apply_supported: false,
            session_new_branch_source_supported: true,
            session_new_agent_options_supported: true,
            host_hooks: None,
            runtime_api: None,
            runtime_features: Vec::new(),
            session_new_skip_repo_hooks_supported: false,
            session_claim_ownership_supported: false,
            attach_default_ownership: None,
            session_new_sandbox_supported: false,
        };
        let output = render_capabilities_human("host-b", &caps);
        assert!(output
            .contains("path=/usr/bin/claude config_home_id=0123456789abcdef0123456789abcdef\n"));
    }

    fn id(prefix: &str) -> String {
        format!("{prefix}AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA")
    }

    #[test]
    fn renders_safe_governance_for_never_enrolled_and_quarantined_hosts() {
        let host_id = HostId::parse(&id("host_")).expect("host id");
        let key = ApprovalKeyReference::from_ed25519_verifying_key_bytes([7; 32]);
        let never_enrolled =
            HostGovernanceStatus::new(host_id.clone(), None, None, None, None, key.clone())
                .expect("valid never-enrolled status");
        let absent = render_governance_human("local", &never_enrolled);
        assert!(absent.contains(&format!("host_id:                {host_id}")));
        assert!(absent.contains("approval_key_reference:"));
        assert!(absent.contains("enrollment:             never enrolled"));
        assert!(absent.contains("owner:                  absent"));
        let json = crate::commands::render_json(&never_enrolled).expect("serialize safe JSON");
        assert!(json.contains("\"host_id\""));
        assert!(json.contains("\"approval_key_reference\""));
        assert!(!json.contains("nonce"));
        assert!(!json.contains("signature"));

        let quarantined = HostGovernanceStatus::new(
            host_id,
            Some(EnrollmentInfo::new(
                RelayId::parse(&id("relay_")).expect("relay id"),
                EnrollmentStatus::Quarantined,
                EnrollmentRevision::new(2).expect("revision"),
            )),
            Some(HostOwner::Principal(
                PrincipalId::parse(&id("principal_")).expect("principal id"),
            )),
            Some(OwnerRevision::new(3).expect("owner revision")),
            Some(QuarantineReason::ProjectionConflict),
            key,
        )
        .expect("valid quarantined status");
        let present = render_governance_human("host-b", &quarantined);
        assert!(present.contains("relay_id:               relay_"));
        assert!(present.contains("enrollment_status:      Quarantined"));
        assert!(present.contains("owner:                  principal principal_"));
        assert!(present.contains("owner_revision:         3"));
        assert!(present.contains("quarantine:             ProjectionConflict"));

        let team_owned = HostGovernanceStatus::new(
            HostId::parse(&id("host_")).expect("host id"),
            Some(EnrollmentInfo::new(
                RelayId::parse(&id("relay_")).expect("relay id"),
                EnrollmentStatus::Active,
                EnrollmentRevision::new(4).expect("revision"),
            )),
            Some(HostOwner::Team(
                TeamId::parse(&id("team_")).expect("team id"),
            )),
            Some(OwnerRevision::new(5).expect("owner revision")),
            None,
            ApprovalKeyReference::from_ed25519_verifying_key_bytes([8; 32]),
        )
        .expect("valid team-owned status");
        let team_output = render_governance_human("host-c", &team_owned);
        assert!(team_output.contains("owner:                  team team_"));
        assert!(team_output.contains("owner_revision:         5"));
    }

    #[test]
    fn renders_discovery_table_with_each_classification() {
        let records = vec![
            HostRecord {
                name: Some("host-b".to_owned()),
                fqdn: Some("host-b.netbird.cloud".to_owned()),
                address: Some("100.92.30.40".to_owned()),
                port: 18722,
                overlay: "netbird".to_owned(),
                peer_id: Some("100.92.30.40".to_owned()),
                local: false,
                reason: None,
                class: HostClass::ReachableDaemon {
                    daemon_version: "0.1.0".to_owned(),
                },
            },
            HostRecord {
                name: Some("host-c".to_owned()),
                fqdn: Some("host-c.netbird.cloud".to_owned()),
                address: Some("100.92.30.41".to_owned()),
                port: 18722,
                overlay: "netbird".to_owned(),
                peer_id: None,
                local: false,
                reason: None,
                class: HostClass::Candidate,
            },
        ];
        let output = render_records_human(&records);
        let header = output.lines().next().expect("header");
        for column in ["NAME", "ROUTE", "STATUS", "VERSION"] {
            assert!(header.contains(column), "header missing {column}: {header}");
        }
        assert!(output.contains("host-b"));
        assert!(output.contains("reachable"));
        assert!(output.contains("0.1.0"));
        assert!(output.contains("candidate"));
        let peer_route = pohunek_client::remote_host_with_port(
            &format!(
                "netbird:{}",
                pohunek_client::ExternalIdentity::peer_id("100.92.30.40")
                    .expect("peer identity")
                    .selector()
            ),
            18722,
        )
        .expect("canonical peer route");
        let fqdn_route = pohunek_client::remote_host_with_port(
            &format!(
                "netbird:{}",
                pohunek_client::ExternalIdentity::fqdn("host-c.netbird.cloud")
                    .expect("FQDN identity")
                    .selector()
            ),
            18722,
        )
        .expect("canonical candidate route");
        assert!(output.contains(&peer_route));
        assert!(output.contains(&fqdn_route));
        assert!(!output.contains("netbird://"));
    }

    #[test]
    fn renders_non_probe_reasons_next_to_the_version_not_as_a_probe_failure() {
        let records = vec![
            // A reachable peer whose identity field was over cap: the probe
            // succeeded, so the version stays and the reason sits next to it.
            HostRecord {
                name: Some("host-b".to_owned()),
                fqdn: Some("host-b.netbird.cloud".to_owned()),
                address: Some("100.92.30.40".to_owned()),
                port: 18722,
                overlay: "netbird".to_owned(),
                peer_id: None,
                local: false,
                reason: Some(REASON_IDENTITY_TOO_LARGE.to_owned()),
                class: HostClass::ReachableDaemon {
                    daemon_version: "0.1.0".to_owned(),
                },
            },
            // A candidate with an ambiguous address: no probe ran, the bare
            // reason stands in the VERSION column as before.
            HostRecord {
                name: Some("host-c".to_owned()),
                fqdn: Some("host-c.netbird.cloud".to_owned()),
                address: None,
                port: 18722,
                overlay: "netbird".to_owned(),
                peer_id: None,
                local: false,
                reason: Some(REASON_ADDRESS_AMBIGUOUS.to_owned()),
                class: HostClass::Candidate,
            },
            // An unreachable peer with a probe reason: still a probe failure.
            HostRecord {
                name: Some("host-d".to_owned()),
                fqdn: Some("host-d.netbird.cloud".to_owned()),
                address: Some("100.92.30.42".to_owned()),
                port: 18722,
                overlay: "netbird".to_owned(),
                peer_id: None,
                local: false,
                reason: Some(REASON_DAEMON_VERSION_TOO_LARGE.to_owned()),
                class: HostClass::Unreachable,
            },
        ];
        let output = render_records_human(&records);
        let row_of = |name: &str| {
            output
                .lines()
                .find(|line| line.contains(name))
                .unwrap_or_else(|| panic!("no row for {name}: {output}"))
                .to_owned()
        };
        let host_b = row_of("host-b");
        assert!(
            host_b.contains("0.1.0") && host_b.contains(REASON_IDENTITY_TOO_LARGE),
            "version and non-probe reason side by side: {host_b}"
        );
        assert!(
            !host_b.contains("probe failed"),
            "a successful probe is not rendered as failed: {host_b}"
        );
        let host_c = row_of("host-c");
        assert!(
            host_c.contains(REASON_ADDRESS_AMBIGUOUS) && !host_c.contains("probe failed"),
            "candidate shows the bare reason: {host_c}"
        );
        let host_d = row_of("host-d");
        assert!(
            host_d.contains("probe failed") && host_d.contains(REASON_DAEMON_VERSION_TOO_LARGE),
            "a probe-outcome reason is still a probe failure: {host_d}"
        );
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum HostCommandAction {
    /// Run one command a package declared, once, and print its stdout.
    ///
    /// The program and its arguments are fixed by the package descriptor the
    /// owner consented to at install; the call carries no argument, environment
    /// variable, working directory or input. Exit statuses: 0 success; 40
    /// daemon without package commands; 41 package not installed; 42 no version
    /// selected; 43 package disabled; 44 command not declared; 45 command not
    /// callable over the overlay; 46 busy; 47 program failed; 48 timed out; 49
    /// output too large; 50 output not UTF-8; 51 unavailable; 1 any other
    /// failure.
    Run {
        /// Host name to run on (an overlay peer name, or `local`).
        host: String,
        /// Package that declares the command, e.g. `acme.fleet-state`.
        package: protocol::PackageId,
        /// Command name from the package descriptor.
        command: protocol::CommandName,
        /// Wall-clock limit in milliseconds; the daemon lowers a larger value
        /// to its maximum (60000). Defaults to that maximum.
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        timeout_ms: Option<u32>,
        /// Largest stdout in bytes; the daemon lowers a larger value to its
        /// maximum. Defaults to that maximum.
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        max_output_bytes: Option<u32>,
        /// Emit the full reply, or the typed error with its details, as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum HostGovernanceAction {
    /// Inspect safe governance state without changing enrollment or ownership.
    Inspect {
        /// Host name to inspect (an overlay peer name, or `local`).
        host: String,
        /// Emit machine-readable JSON instead of human text.
        #[arg(long)]
        json: bool,
    },
}
