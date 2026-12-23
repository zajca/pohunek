//! `pohunek session lost` and `pohunek session recover`: bring back the
//! sessions a host lost together.
//!
//! Recovery is a client loop over the in-place `session.resume`: the daemon
//! reports the lost sessions and what a resume would do for each
//! (`session.loss_groups`), and this module resumes the recoverable ones one
//! at a time.

// Rust guideline compliant 2026-06-26

use std::fmt::Write as _;

use pohunek_client::{MemberOutcome, MemberRecovery};
use protocol::{
    LossGroup, ProtocolError, RecoveryCandidate, RecoveryOutcome, RecoveryRelaunch, SessionId,
    SessionInfo, SessionLossGroupsParams, SessionLossGroupsResult, SessionWarningKind,
};
use serde::Serialize;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use super::session::resolve_target_pinned;
use crate::client::{Client, PinnedHost};
use crate::error::CliError;
use crate::paths::Paths;
use crate::target::{effective_host, target_host, Target, LOCAL_HOST};

/// Error code a preflight reports for a session whose profile changed since
/// launch; `--accept-profile-change` resumes such a member anyway.
const PROFILE_CHANGED_CODE: &str = "agent_profile_changed";

/// Outcome word of a requested session that is not lost, so nothing was done.
const NOT_LOST_OUTCOME: &str = "skipped";

/// Reason shown for a requested session that is not lost.
const NOT_LOST_REASON: &str = "session_not_lost";

/// The `session` subcommands that find and recover lost sessions.
#[derive(Debug, clap::Subcommand)]
pub(crate) enum RecoveryAction {
    /// List the sessions the host lost, grouped by incident.
    ///
    /// Each group is the set of sessions lost in one daemon start or within
    /// the configured window of each other, with the loss causes and how many
    /// of them `session recover` can bring back. Needs a daemon that
    /// advertises `session_loss_groups_supported`.
    Lost {
        /// Emit machine-readable JSON instead of human text.
        #[arg(long)]
        json: bool,
    },

    /// Recover lost sessions in place, one at a time, through `session resume`.
    ///
    /// Every recovered session keeps its id, name, size, project, worktree and
    /// metadata. A member `session resume` would refuse is listed with its
    /// reason and a relaunch hint instead of being promised. Exits non-zero
    /// when an attempted member is refused or its outcome is unknown.
    #[command(group(
        clap::ArgGroup::new("session_recover_selector")
            .required(true)
            .args(["group", "latest", "since", "target"])
    ))]
    Recover {
        /// Recover the members of this loss group (`session lost` lists them).
        #[arg(long, value_name = "GROUP-ID")]
        group: Option<String>,
        /// Recover the group whose latest loss was detected last.
        #[arg(long)]
        latest: bool,
        /// Recover every session lost at or after this RFC 3339 time.
        #[arg(long, value_name = "TIME")]
        since: Option<String>,
        /// Session targets to recover: `session-id`, a display name, or
        /// `host/session-id`. Every target must be on the same host.
        #[arg(value_name = "TARGET")]
        target: Vec<Target>,
        /// Report what each recovery would do and launch nothing.
        #[arg(long)]
        dry_run: bool,
        /// Relaunch a session whose host profile changed since launch under the
        /// current profile. Honored by the local daemon only.
        #[arg(long)]
        accept_profile_change: bool,
        /// Do not give a relaunched agent the crash-recovery note, even when
        /// the host configuration or the session's profile asks for one.
        #[arg(long)]
        no_recovery_note: bool,
        /// Emit machine-readable JSON instead of human text.
        #[arg(long)]
        json: bool,
    },
}

impl RecoveryAction {
    /// Whether the command asked for `--json`.
    pub(crate) fn wants_json(&self) -> bool {
        match self {
            Self::Lost { json } | Self::Recover { json, .. } => *json,
        }
    }

    /// The hosts the command selects: each target's host, or the global
    /// `--host`.
    pub(crate) fn hosts<'a>(&'a self, global: &'a str) -> Vec<&'a str> {
        match self {
            Self::Recover { target, .. } if !target.is_empty() => target
                .iter()
                .map(|target| target_host(target, global))
                .collect(),
            Self::Lost { .. } | Self::Recover { .. } => vec![global],
        }
    }

    /// A usage message when the targets sit on different effective hosts.
    ///
    /// Recovery is one connection to one host, and a target resolves by
    /// session id or name on that host only, so a target of another host
    /// would silently resolve to a different session.
    pub(crate) fn mixed_host_error(&self, global: &str) -> Option<String> {
        let Self::Recover { target, .. } = self else {
            return None;
        };
        let normalized = |entry: &Target| {
            let host = effective_host(global, Some(entry));
            if crate::target::is_local_host(&host) {
                LOCAL_HOST.to_owned()
            } else {
                host
            }
        };
        let first = target.first().map(normalized)?;
        let other = target.iter().map(normalized).find(|host| *host != first)?;
        Some(format!(
            "`session recover` targets must all be on one host, got `{first}` and `{other}`; \
             run one recover per host"
        ))
    }

    /// Runs the command; `false` means an attempted member failed.
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] when the daemon is unreachable, lacks
    /// `session.loss_groups`, or rejects the request.
    pub(crate) async fn run(self, global_host: &str, paths: &Paths) -> Result<bool, CliError> {
        match self {
            Self::Lost { json } => {
                let host = PinnedHost::resolve(global_host).await?;
                run_lost(&host, paths, json).await?;
                Ok(true)
            }
            Self::Recover {
                group,
                latest,
                since,
                target,
                dry_run,
                accept_profile_change,
                no_recovery_note,
                json,
            } => {
                let host =
                    PinnedHost::resolve(&effective_host(global_host, target.first())).await?;
                let selector = if let Some(group) = group {
                    RecoverSelector::Group(group)
                } else if let Some(since) = since {
                    RecoverSelector::Since(since)
                } else if latest {
                    RecoverSelector::Latest
                } else {
                    let mut ids = Vec::with_capacity(target.len());
                    for target in &target {
                        let resolved = resolve_target_pinned(&host, paths, target).await?;
                        ids.push(SessionId(resolved.session_id));
                    }
                    RecoverSelector::Sessions(ids)
                };
                let args = RecoverArgs {
                    selector,
                    dry_run,
                    accept_profile_change,
                    no_recovery_note,
                };
                run_recover(&host, paths, args, json).await
            }
        }
    }
}

/// Which sessions `session recover` selects. Exactly one is chosen by clap.
#[derive(Debug, Clone)]
pub(crate) enum RecoverSelector {
    /// The members of this loss group.
    Group(String),
    /// The group whose latest member was detected last.
    Latest,
    /// Every lost session detected at or after this RFC 3339 time.
    Since(String),
    /// These sessions, by id.
    Sessions(Vec<SessionId>),
}

/// Arguments of `session recover`.
#[derive(Debug, Clone)]
pub(crate) struct RecoverArgs {
    pub(crate) selector: RecoverSelector,
    pub(crate) dry_run: bool,
    pub(crate) accept_profile_change: bool,
    /// Do not give a relaunched agent the crash-recovery note.
    pub(crate) no_recovery_note: bool,
}

/// Run `session lost` against `host`.
///
/// # Errors
///
/// Returns [`CliError`] if the daemon is unreachable, lacks
/// `session.loss_groups`, or rejects the request.
pub(crate) async fn run_lost(host: &PinnedHost, paths: &Paths, json: bool) -> Result<(), CliError> {
    let mut sdk = Client::connect_pinned(host, paths).await?.into_sdk();
    let result = sdk
        .session_loss_groups(SessionLossGroupsParams {
            preflight: true,
            ..SessionLossGroupsParams::default()
        })
        .await
        .map_err(crate::client::map_client_error)?;
    if json {
        print!("{}", crate::commands::render_json(&result)?);
    } else {
        print!("{}", render_lost_human(&result));
    }
    Ok(())
}

/// Run `session recover` against `host`.
///
/// Returns whether every attempted member recovered or was skipped, so the
/// caller can turn a refused or unknown member into a non-zero exit status.
/// A member the preflight reports as not recoverable is listed with its
/// reason and is not a failure.
///
/// # Errors
///
/// Returns [`CliError`] if the daemon is unreachable, lacks
/// `session.loss_groups`, rejects the selection, or names no lost session for
/// `--latest`.
pub(crate) async fn run_recover(
    host: &PinnedHost,
    paths: &Paths,
    args: RecoverArgs,
    json: bool,
) -> Result<bool, CliError> {
    let mut sdk = Client::connect_pinned(host, paths).await?.into_sdk();
    let params = selection_params(&mut sdk, &args.selector).await?;
    let report = sdk
        .session_loss_groups(params)
        .await
        .map_err(crate::client::map_client_error)?;
    let candidates = report.members.clone().unwrap_or_default();
    let mut members = plan_members(&candidates, &args);
    if let RecoverSelector::Sessions(requested) = &args.selector {
        members.extend(not_lost_members(requested, &candidates));
    }

    let mut succeeded = true;
    if !args.dry_run {
        let attempt: Vec<SessionId> = members
            .iter()
            .filter(|member| member.attempt)
            .map(|member| member.session_id.clone())
            .collect();
        let recovered = sdk
            .recover_sessions(
                &attempt,
                args.accept_profile_change,
                args.no_recovery_note.then_some(false),
                |member| {
                    if !json {
                        println!("{}", render_progress_line(member));
                    }
                },
            )
            .await;
        for recovery in recovered {
            succeeded &= !recovery.outcome.is_failure();
            if let Some(member) = members
                .iter_mut()
                .find(|member| member.session_id == recovery.session_id)
            {
                member.apply(recovery.outcome);
            }
        }
    }

    let output = RecoverReport {
        groups: report.groups,
        members: members.into_iter().map(MemberReport::from).collect(),
    };
    if json {
        print!("{}", crate::commands::render_json(&output)?);
    } else {
        print!("{}", render_recover_human(&output, args.dry_run));
    }
    Ok(succeeded)
}

/// The `session.loss_groups` params that select the sessions to recover.
async fn selection_params(
    sdk: &mut pohunek_client::Client,
    selector: &RecoverSelector,
) -> Result<SessionLossGroupsParams, CliError> {
    let mut params = SessionLossGroupsParams {
        preflight: true,
        ..SessionLossGroupsParams::default()
    };
    match selector {
        RecoverSelector::Group(group) => params.group = Some(group.clone()),
        RecoverSelector::Since(since) => {
            OffsetDateTime::parse(since, &Rfc3339).map_err(|error| {
                CliError::Protocol(ProtocolError::bad_request(format!(
                    "--since expects an RFC 3339 time such as 2026-12-10T11:16:00Z: {error}"
                )))
            })?;
            params.since = Some(since.clone());
        }
        RecoverSelector::Sessions(ids) => params.session_ids = Some(ids.clone()),
        RecoverSelector::Latest => {
            let listing = sdk
                .session_loss_groups(SessionLossGroupsParams::default())
                .await
                .map_err(crate::client::map_client_error)?;
            let latest = listing
                .groups
                .iter()
                .max_by(|left, right| {
                    (&left.last_detected_at, &left.id).cmp(&(&right.last_detected_at, &right.id))
                })
                .ok_or_else(|| {
                    CliError::Protocol(ProtocolError::bad_request(
                        "no lost session belongs to a loss group",
                    ))
                })?;
            params.group = Some(latest.id.clone());
        }
    }
    Ok(params)
}

/// One session of a recover report, as planned and then as attempted.
#[derive(Debug)]
struct PlannedMember {
    session_id: SessionId,
    outcome: &'static str,
    reason: Option<String>,
    error: Option<ProtocolError>,
    session: Option<Box<SessionInfo>>,
    relaunch: Option<RecoveryRelaunch>,
    name: Option<String>,
    /// Whether the loop resumes this member.
    attempt: bool,
}

impl PlannedMember {
    fn apply(&mut self, outcome: MemberOutcome) {
        self.outcome = outcome.as_str();
        match outcome {
            MemberOutcome::Recovered(session) => {
                self.session = Some(session);
                self.reason = None;
            }
            MemberOutcome::Refused(error)
            | MemberOutcome::Skipped(error)
            | MemberOutcome::OutcomeUnknown(error) => {
                self.reason = Some(error.code.clone());
                self.error = Some(error);
            }
        }
    }
}

/// Plans one member per preflight candidate. A `would_recover` member is
/// attempted; with `accept_profile_change` so is a member whose only refusal is
/// the changed profile, because the resume then accepts it.
fn plan_members(candidates: &[RecoveryCandidate], args: &RecoverArgs) -> Vec<PlannedMember> {
    candidates
        .iter()
        .map(|candidate| {
            let attempt = match candidate.outcome {
                RecoveryOutcome::WouldRecover => true,
                RecoveryOutcome::NotRecoverable => {
                    args.accept_profile_change
                        && candidate.reason.as_deref() == Some(PROFILE_CHANGED_CODE)
                }
                RecoveryOutcome::Unknown => false,
            };
            PlannedMember {
                session_id: candidate.session_id.clone(),
                outcome: candidate.outcome.as_str(),
                reason: candidate.reason.clone(),
                error: None,
                session: None,
                relaunch: candidate.relaunch.clone(),
                name: candidate.name.clone(),
                attempt,
            }
        })
        .collect()
}

/// Requested sessions the daemon did not report as lost.
fn not_lost_members(
    requested: &[SessionId],
    candidates: &[RecoveryCandidate],
) -> Vec<PlannedMember> {
    requested
        .iter()
        .filter(|id| {
            !candidates
                .iter()
                .any(|candidate| &candidate.session_id == *id)
        })
        .map(|id| PlannedMember {
            session_id: id.clone(),
            outcome: NOT_LOST_OUTCOME,
            reason: Some(NOT_LOST_REASON.to_owned()),
            error: None,
            session: None,
            relaunch: None,
            name: None,
            attempt: false,
        })
        .collect()
}

/// The `--json` document of `session recover`.
#[derive(Debug, Serialize)]
struct RecoverReport {
    groups: Vec<LossGroup>,
    members: Vec<MemberReport>,
}

/// One member of the `--json` document.
#[derive(Debug, Serialize)]
struct MemberReport {
    session_id: SessionId,
    outcome: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<ProtocolError>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session: Option<Box<SessionInfo>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    relaunch: Option<RecoveryRelaunch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
}

impl From<PlannedMember> for MemberReport {
    fn from(member: PlannedMember) -> Self {
        Self {
            session_id: member.session_id,
            outcome: member.outcome,
            reason: member.reason,
            error: member.error,
            session: member.session,
            relaunch: member.relaunch,
            name: member.name,
        }
    }
}

fn render_progress_line(member: &MemberRecovery) -> String {
    match &member.outcome {
        MemberOutcome::Recovered(_) => format!("recovered {}", member.session_id.0),
        MemberOutcome::Refused(error)
        | MemberOutcome::Skipped(error)
        | MemberOutcome::OutcomeUnknown(error) => format!(
            "{} {}: {}",
            member.outcome.as_str(),
            member.session_id.0,
            error.code
        ),
    }
}

/// The readable name of a loss cause code.
fn cause_label(code: &str) -> String {
    match code {
        "oom_kill" => "out of memory".to_owned(),
        other => other.replace('_', " "),
    }
}

/// `HH:MM UTC` of an RFC 3339 time, or the text as given when it does not parse.
fn clock_utc(text: &str) -> String {
    OffsetDateTime::parse(text, &Rfc3339).map_or_else(
        |_| text.to_owned(),
        |time| {
            let utc = time.to_offset(time::UtcOffset::UTC);
            format!("{:02}:{:02} UTC", utc.hour(), utc.minute())
        },
    )
}

fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("{count} {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

fn render_group_line(group: &LossGroup) -> String {
    let causes = group
        .causes
        .iter()
        .map(|(cause, count)| format!("{}: {count}", cause_label(cause)))
        .collect::<Vec<_>>()
        .join(", ");
    let mut line = format!(
        "{} lost at {} ({causes}) group {}",
        plural(group.members.len(), "session"),
        clock_utc(&group.first_detected_at),
        group.id
    );
    if let Some(recoverable) = group.recoverable {
        let _ = write!(line, ", {recoverable} recoverable");
    }
    line
}

fn render_lost_human(result: &SessionLossGroupsResult) -> String {
    if result.groups.is_empty() && result.ungrouped.is_empty() {
        return "no lost sessions\n".to_owned();
    }
    let mut output = String::new();
    for group in &result.groups {
        let _ = writeln!(output, "{}", render_group_line(group));
    }
    if !result.ungrouped.is_empty() {
        let ids = result
            .ungrouped
            .iter()
            .map(|id| id.0.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(
            output,
            "{} lost without a recorded group: {ids}",
            plural(result.ungrouped.len(), "session")
        );
    }
    if let Some(group) = result.groups.last() {
        let _ = writeln!(
            output,
            "recover with: pohunek session recover --group {}",
            group.id
        );
    }
    output
}

fn render_recover_human(report: &RecoverReport, dry_run: bool) -> String {
    let mut output = String::new();
    for group in &report.groups {
        let _ = writeln!(output, "{}", render_group_line(group));
    }
    for member in &report.members {
        let label = member
            .name
            .as_deref()
            .map_or_else(String::new, |name| format!(" ({name})"));
        let detail = member
            .reason
            .as_deref()
            .map_or_else(String::new, |reason| format!(": {reason}"));
        let verb = if dry_run && member.outcome == "would_recover" {
            "would recover"
        } else {
            member.outcome
        };
        let _ = writeln!(output, "  {verb} {}{label}{detail}", member.session_id.0);
        // What the recovered session starts without, such as repository
        // scripts that wait for an answer.
        for warning in member
            .session
            .iter()
            .flat_map(|session| &session.warnings)
            .filter(|warning| warning.kind == SessionWarningKind::Hook)
        {
            let _ = writeln!(output, "    {}", warning.message);
            if let Some(detail) = &warning.detail {
                let _ = writeln!(output, "    {detail}");
            }
        }
        if let Some(relaunch) = &member.relaunch {
            let _ = writeln!(
                output,
                "    relaunch instead: pohunek session new --agent {} --cwd {}",
                relaunch.agent,
                relaunch.cwd.display()
            );
        }
    }
    output
}
