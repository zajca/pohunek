//! Reconnects a lost attach stream and classifies why it was lost.

// Rust guideline compliant 2026-12-07

use super::config::{AttachConfig, AttachLivenessConfig, AttachReconnectConfig};
use super::program_status::ProgramStatus;
use super::requests::build_inspect_request;
use super::{write_program_status_report, AttachStreamTransport};
use crate::client::{Client, PinnedHost};
use crate::error::CliError;
use crate::paths::Paths;
use crate::target::Target;
use protocol::{CustodyState, SessionInfo, SessionState};
use socket2::{SockRef, TcpKeepalive};
use std::io::IsTerminal as _;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::time;

/// How many consecutive short-lived reattaches one attach may reconnect (#2539).
///
/// A daemon answers every reattach with its repaint, so a path that delivers
/// the repaint and dies at once would reset the budget forever and the attempt
/// cap would never be reached. The cap keeps such a path finite, but it counts
/// consecutive short-lived streams only: a stream that outlived the recovery
/// bound (see `AttachLivenessConfig::recovery_bound`) proves the path works
/// again, clears the count, and gives the attach a fresh cap. An ordinary
/// attach, which sees an outage hours apart, therefore reconnects for as long
/// as it runs.
pub(super) const MAX_RECONNECT_BUDGET_RESETS: usize = 8;

#[derive(Debug, Default)]
pub(super) struct AttachReconnectBudget {
    deadline: Option<time::Instant>,
    attempts: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AttachReconnectPermit {
    Retry {
        deadline: time::Instant,
        attempt: usize,
    },
    Disabled,
    WindowExpired,
    AttemptsExhausted,
}

impl AttachReconnectBudget {
    pub(super) fn next(
        &mut self,
        config: &AttachReconnectConfig,
        now: time::Instant,
    ) -> AttachReconnectPermit {
        if config.window.is_zero() {
            return AttachReconnectPermit::Disabled;
        }
        let deadline = *self.deadline.get_or_insert_with(|| now + config.window);
        if now >= deadline {
            return AttachReconnectPermit::WindowExpired;
        }
        if self.attempts >= config.max_attempts {
            return AttachReconnectPermit::AttemptsExhausted;
        }
        self.attempts += 1;
        AttachReconnectPermit::Retry {
            deadline,
            attempt: self.attempts,
        }
    }
}

/// Starts a fresh reconnect budget after a stream that delivered output (#2539).
///
/// The outage is over, so the next one gets its own window and attempt count. A
/// stream that outlived the recovery bound proves the path forwards traffic
/// again, which also clears the cap of consecutive short-lived streams; a
/// short-lived stream spends one of that cap only, so a path that delivers the
/// daemon's repaint and dies at once stays finite.
pub(super) fn reset_reconnect_budget(
    stream_lifetime: Duration,
    config: &AttachConfig,
    budget_resets: &mut usize,
    reconnect: &mut AttachReconnectBudget,
) {
    let recovery_bound = config.liveness.recovery_bound(config.reconnect.window);
    if stream_lifetime >= recovery_bound {
        *budget_resets = 0;
    }
    if *budget_resets < MAX_RECONNECT_BUDGET_RESETS {
        *reconnect = AttachReconnectBudget::default();
        *budget_resets += 1;
    }
}

/// Reports a lost stream and spends the next reconnect permit (#2539).
///
/// Returns `None` when the stream ended through a purposeful detach, a session
/// end or a closed input, which end the attach without a reconnect.
pub(super) fn next_reconnect_call(
    session_id: &str,
    end: AttachStreamEnd,
    reconnect: &mut AttachReconnectBudget,
    config: &AttachConfig,
    resuming: bool,
) -> Option<AttachReconnectCall> {
    let outage = match end {
        AttachStreamEnd::StreamClosed => AttachOutage::Closed,
        AttachStreamEnd::LivenessLost(AttachTransportLoss::Silent) => AttachOutage::Silent,
        AttachStreamEnd::LivenessLost(AttachTransportLoss::Reset) => AttachOutage::Reset,
        _ => return None,
    };
    let permit = reconnect.next(&config.reconnect, time::Instant::now());
    if outage.is_transport_loss() {
        // The outage line names the loss even when the budget grants no retry,
        // but it claims a reconnect only when one was granted.
        let claim = match permit {
            AttachReconnectPermit::Retry { .. } => "; reconnecting",
            _ => "",
        };
        eprintln!(
            "[pohunek] attach connection for session {session_id} {}{claim}",
            outage.phrase()
        );
    }
    Some(AttachReconnectCall {
        permit,
        outage,
        resuming,
    })
}

/// One spent reconnect permit with the context its lines and retry need.
#[derive(Debug, Clone, Copy)]
pub(super) struct AttachReconnectCall {
    permit: AttachReconnectPermit,
    /// Why the stream ended, which the retry and give-up lines phrase.
    outage: AttachOutage,
    /// Whether the next attach presents a resume point, which keeps the retry
    /// line off a terminal that carried its modes across the gap.
    resuming: bool,
}

/// Spends one reconnect permit: retries after the probe saw the session
/// running, or says how the attach ends: the session is gone or lost, or a
/// move takes it away, which the caller follows.
pub(super) async fn reconnect_or_finish(
    host: &PinnedHost,
    paths: &Paths,
    target: &Target,
    config: &AttachReconnectConfig,
    call: AttachReconnectCall,
    program_status: &mut ProgramStatus,
) -> Result<Option<AttachEnded>, CliError> {
    match call.permit {
        AttachReconnectPermit::Retry { deadline, attempt } => {
            // A closed stream asks first: a move explains it, and only a
            // terminal is taken along.
            if call.outage == AttachOutage::Closed
                && std::io::stdout().is_terminal()
                && move_takes_the_session(host, paths, target).await
            {
                // An attach that follows reports the session again.
                write_program_status_report(&program_status.lost_report());
                return Ok(Some(AttachEnded::Moving));
            }
            if !wait_for_attach_reconnect(host, paths, target, config, deadline, attempt, call)
                .await?
            {
                write_program_status_report(&program_status.lost_report());
                return Ok(Some(AttachEnded::Lost));
            }
            Ok(None)
        }
        AttachReconnectPermit::Disabled => {
            write_program_status_report(&program_status.lost_report());
            Ok(Some(AttachEnded::Lost))
        }
        AttachReconnectPermit::WindowExpired => {
            eprintln!(
                "[pohunek] attach reconnect window expired for session {}",
                target.session_id
            );
            write_program_status_report(&program_status.lost_report());
            Ok(Some(AttachEnded::Lost))
        }
        AttachReconnectPermit::AttemptsExhausted => {
            eprintln!(
                "[pohunek] attach stream {} after {} automatic reattach attempts for \
                 session {}; giving up",
                call.outage.phrase(),
                config.max_attempts,
                target.session_id
            );
            write_program_status_report(&program_status.lost_report());
            Ok(Some(AttachEnded::Lost))
        }
    }
}

/// How long a closed stream waits to learn whether a move closed it.
const MOVE_PROBE_BOUND: Duration = Duration::from_secs(2);

/// Whether the session is moving or has moved. A daemon that does not say in
/// time leaves the reconnect to find out.
async fn move_takes_the_session(host: &PinnedHost, paths: &Paths, target: &Target) -> bool {
    let inspected = time::timeout(MOVE_PROBE_BOUND, inspect_session(host, paths, target)).await;
    match inspected {
        Ok(Ok(session)) => session.custody.is_some_and(|custody| {
            matches!(
                custody.state,
                CustodyState::Fenced | CustodyState::Releasing | CustodyState::Away
            )
        }),
        // The session's record is gone and the move's still answers.
        Ok(Err(error)) => protocol_error_from_attach_failure(&error)
            .is_some_and(|source| source.code == "session_moved"),
        Err(_elapsed) => false,
    }
}

async fn inspect_session(
    host: &PinnedHost,
    paths: &Paths,
    target: &Target,
) -> Result<SessionInfo, CliError> {
    let mut client = Client::connect_pinned(host, paths).await?;
    let request = build_inspect_request(target)?;
    let result = client.request(&request).await?;
    Ok(protocol::tolerant::from_value(result)?)
}

/// Sets the kernel keepalive of `stream` from `liveness` (#2539).
///
/// A failed setup is reported once per attach attempt and otherwise ignored:
/// the connection works without it, and refusing it would turn a socket-option
/// error into an outage. The Linux `TCP_USER_TIMEOUT` is deliberately not set
/// — it also aborts a peer that only advertises a zero window, which the
/// attach reaches legitimately while a program does not read a paste, so the
/// detection would tear down a live session.
pub(super) fn apply_attach_keepalive(stream: &TcpStream, liveness: AttachLivenessConfig) {
    if !liveness.is_enabled() {
        return;
    }
    let keepalive = TcpKeepalive::new()
        .with_time(liveness.interval)
        .with_interval(liveness.interval)
        .with_retries(liveness.probe_count());
    if let Err(error) = SockRef::from(stream).set_tcp_keepalive(&keepalive) {
        eprintln!(
            "[pohunek] attach keepalive setup failed: {error}; a peer that disappears without \
             closing the connection is noticed only when the kernel gives up on it"
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AttachStreamEnd {
    Detached,
    InputClosed,
    SessionStopped,
    /// The session was removed; `worktrees_failed` checkouts stay on disk.
    SessionRemoved {
        worktrees_failed: u32,
    },
    StreamClosed,
    /// The stream's transport stopped answering: the peer vanished or the
    /// overlay path failed without a FIN. The attach reconnects like it does
    /// after a close, and the daemon is never asked whether the session
    /// ended, because the control connection of the attach sits on the same
    /// dead path (#2539).
    LivenessLost(AttachTransportLoss),
}

/// How an attach ended, for a caller that follows a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AttachEnded {
    /// The person left.
    Left,
    /// The session or its stream ended the attach.
    Lost,
    /// A move closed the stream.
    Moving,
}

impl AttachEnded {
    pub(super) fn of(end: AttachStreamEnd) -> Self {
        match end {
            AttachStreamEnd::Detached | AttachStreamEnd::InputClosed => Self::Left,
            _ => Self::Lost,
        }
    }
}

/// What the transport reported when the attach stream went away (#2539).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AttachTransportLoss {
    /// Nothing arrived and nothing was acknowledged: the kernel gave up on the
    /// connection (`ETIMEDOUT`), as a keepalive that ran out on a peer which
    /// vanished without a close does.
    Silent,
    /// The path answered with a reset or refused the bytes (`ECONNRESET`,
    /// `EPIPE`, an unreachable network), as a resumed half-open connection
    /// does.
    Reset,
}

/// Why the attach stream ended, as the reconnect lines phrase it (#2539).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttachOutage {
    /// The daemon closed the stream with a FIN: the ordinary reconnect.
    Closed,
    /// The transport stopped answering (see [`AttachTransportLoss::Silent`]).
    Silent,
    /// The transport was reset (see [`AttachTransportLoss::Reset`]).
    Reset,
}

impl AttachOutage {
    /// The phrase the outage and retry lines use for this outage.
    fn phrase(self) -> &'static str {
        match self {
            Self::Closed => "closed",
            Self::Silent => "stopped responding",
            Self::Reset => "was reset",
        }
    }

    /// Whether the stream was lost rather than closed, which the client
    /// reports on its own line because no close explains it.
    fn is_transport_loss(self) -> bool {
        !matches!(self, Self::Closed)
    }
}

/// Whether an attach error may be followed by an automatic reconnect, so the
/// program-status record must not claim the session is lost yet: the reconnect
/// that follows either resumes the session or emits the `error` record itself
/// (#2625).
pub(super) fn reconnectable_attach_error(error: &CliError) -> bool {
    matches!(
        reconnect_decision_from_error(error),
        AttachReconnectDecision::Retry | AttachReconnectDecision::Reattach
    )
}

/// What the raw attach stream's I/O error says about the transport, if it says
/// anything at all (#2539).
///
/// The kernel reports a peer that stopped answering — an exhausted keepalive, a
/// reset, a vanished path — as one of these kinds on the stream's read or
/// write. The check is applied at those two sites only, and only for the
/// overlay TCP path: the same [`CliError::Io`] variant also carries framing and
/// stdout failures, which must stay fatal, and a local Unix socket that resets
/// reports the failure of the daemon it talks to rather than a lost path.
pub(super) fn attach_transport_loss(
    error: &std::io::Error,
    transport: AttachStreamTransport,
) -> Option<AttachTransportLoss> {
    if !transport.reconnects_on_loss() {
        return None;
    }
    match error.kind() {
        std::io::ErrorKind::TimedOut => Some(AttachTransportLoss::Silent),
        std::io::ErrorKind::ConnectionReset
        | std::io::ErrorKind::ConnectionAborted
        | std::io::ErrorKind::NotConnected
        | std::io::ErrorKind::BrokenPipe
        | std::io::ErrorKind::HostUnreachable
        | std::io::ErrorKind::NetworkUnreachable => Some(AttachTransportLoss::Reset),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AttachReconnectDecision {
    Reattach,
    Retry,
    Finish,
    Fail,
}

async fn wait_for_attach_reconnect(
    host: &PinnedHost,
    paths: &Paths,
    target: &Target,
    config: &AttachReconnectConfig,
    deadline: time::Instant,
    attempt: usize,
    call: AttachReconnectCall,
) -> Result<bool, CliError> {
    let now = time::Instant::now();
    if now >= deadline {
        return Ok(false);
    }
    let delay = reconnect_attempt_delay(config.interval, attempt, deadline - now);
    // A resumed reconnect keeps the terminal untouched between the streams,
    // so no retry line is written to the tty either.
    if !call.resuming {
        eprintln!(
            "[pohunek] attach stream {}; retrying session {} in {:.1}s \
             (attempt {} of {}, {:.1}s window remaining)",
            call.outage.phrase(),
            target.session_id,
            delay.as_secs_f64(),
            attempt,
            config.max_attempts,
            (deadline - now).as_secs_f64()
        );
    }
    time::sleep(delay).await;

    loop {
        match probe_attach_reconnect(host, paths, target).await {
            Ok(AttachReconnectDecision::Reattach) => return Ok(true),
            Ok(AttachReconnectDecision::Finish | AttachReconnectDecision::Fail) => {
                return Ok(false);
            }
            Ok(AttachReconnectDecision::Retry) => {}
            Err(err) => match reconnect_decision_from_error(&err) {
                AttachReconnectDecision::Retry => {}
                AttachReconnectDecision::Finish => {
                    if is_session_ended_refusal(&err) {
                        print_session_removed_ended(target);
                    }
                    return Ok(false);
                }
                AttachReconnectDecision::Reattach => return Ok(true),
                AttachReconnectDecision::Fail => return Err(err),
            },
        }

        let now = time::Instant::now();
        if now >= deadline {
            eprintln!(
                "[pohunek] attach reconnect window expired for session {}",
                target.session_id
            );
            return Ok(false);
        }
        time::sleep(std::cmp::min(config.interval, deadline - now)).await;
    }
}

pub(super) fn reconnect_attempt_delay(
    interval: Duration,
    attempt: usize,
    remaining: Duration,
) -> Duration {
    let factor = u32::try_from(attempt).unwrap_or(u32::MAX);
    std::cmp::min(interval.saturating_mul(factor), remaining)
}

async fn probe_attach_reconnect(
    host: &PinnedHost,
    paths: &Paths,
    target: &Target,
) -> Result<AttachReconnectDecision, CliError> {
    let session = inspect_session(host, paths, target).await?;
    Ok(reconnect_decision_from_state(session.state))
}

pub(super) fn reconnect_decision_from_state(state: SessionState) -> AttachReconnectDecision {
    match state {
        SessionState::Running => AttachReconnectDecision::Reattach,
        SessionState::Starting => AttachReconnectDecision::Retry,
        SessionState::Stopped | SessionState::Done | SessionState::Failed => {
            AttachReconnectDecision::Finish
        }
    }
}

/// The daemon's typed error behind an attach failure, local
/// (`CliError::Protocol`) or relayed by a remote host
/// (`CliError::Client(RemoteProtocol)`). Returns `None` for transport
/// errors, which carry no daemon code.
fn protocol_error_from_attach_failure(err: &CliError) -> Option<&protocol::ProtocolError> {
    match err {
        CliError::Protocol(source) => Some(source),
        CliError::Client(pohunek_client::ClientError::RemoteProtocol { source, .. }) => {
            Some(source)
        }
        _ => None,
    }
}

/// A `session.attach` refusal that proves the session ended after the probe
/// saw it running: the daemon refuses exactly the re-attach of a session
/// that is gone (`session_not_found`, from the entry lookup) or terminal
/// (`session_not_running`, from the running-state check). The call site only
/// consults this after a `Reattach` probe decision, when the stop or exit
/// may have committed between the probe and the re-attach.
pub(super) fn is_session_ended_refusal(err: &CliError) -> bool {
    matches!(
        protocol_error_from_attach_failure(err).map(|source| source.code.as_str()),
        Some("session_not_found" | "session_not_running")
    )
}

/// One authoritative post-refusal inspect on the registry that refused the
/// re-attach. Returns true when attach must end with exit 0: the session is
/// gone or terminal, so it will never produce output again.
pub(super) async fn confirm_session_ended(
    host: &PinnedHost,
    paths: &Paths,
    target: &Target,
) -> Result<bool, CliError> {
    let mut client = match Client::connect_pinned(host, paths).await {
        Ok(client) => client,
        Err(error)
            if matches!(
                reconnect_decision_from_error(&error),
                AttachReconnectDecision::Retry
            ) =>
        {
            // The daemon went away before the confirm connected: retry
            // through the `StreamClosed` path in `run_attach`, where
            // `reconnect.next` and `wait_for_attach_reconnect` apply the
            // attempt limit, interval, and window.
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    let request = build_inspect_request(target)?;
    match client.request(&request).await {
        Ok(result) => {
            let session: SessionInfo = protocol::tolerant::from_value(result)?;
            match session.state {
                SessionState::Stopped => {
                    eprintln!(
                        "[pohunek] session {} stopped; attach ended",
                        target.session_id,
                    );
                    Ok(true)
                }
                SessionState::Done => {
                    eprintln!("[pohunek] session {} done; attach ended", target.session_id);
                    Ok(true)
                }
                SessionState::Failed => {
                    eprintln!(
                        "[pohunek] session {} failed; attach ended",
                        target.session_id,
                    );
                    Ok(true)
                }
                SessionState::Running | SessionState::Starting => Ok(false),
            }
        }
        Err(error) => {
            if is_session_ended_refusal(&error) {
                print_session_removed_ended(target);
                Ok(true)
            } else if matches!(
                reconnect_decision_from_error(&error),
                AttachReconnectDecision::Retry
            ) {
                // The daemon went away mid-confirm: fall through to the
                // `StreamClosed` path in `run_attach`, where
                // `reconnect.next` and `wait_for_attach_reconnect` apply
                // the attempt limit, interval, and window.
                Ok(false)
            } else {
                Err(error)
            }
        }
    }
}

/// One line for every attach path that ends because the session is gone:
/// the R3 confirm and the R2 reconnect probe share it.
fn print_session_removed_ended(target: &Target) {
    eprintln!(
        "[pohunek] session {} removed; attach ended",
        target.session_id,
    );
}

pub(super) fn reconnect_decision_from_error(err: &CliError) -> AttachReconnectDecision {
    match err {
        CliError::DaemonUnreachable { .. } => AttachReconnectDecision::Retry,
        _ => match protocol_error_from_attach_failure(err).map(|source| source.code.as_str()) {
            Some("session_not_running") => AttachReconnectDecision::Retry,
            Some("session_not_found") => {
                // The daemon serves requests only after it has loaded and
                // reconciled its durable sessions, so a restarted daemon
                // cannot answer `session_not_found` for a session that still
                // exists. The session is gone for good: end the attach at once
                // instead of retrying until the window expires.
                AttachReconnectDecision::Finish
            }
            Some("daemon_shutting_down") => {
                // The daemon is restarting or going away: keep retrying until
                // the window expires instead of failing at once.
                AttachReconnectDecision::Retry
            }
            None => match err {
                CliError::Client(source)
                    if matches!(
                        source.to_protocol_error().code.as_str(),
                        "daemon_unreachable"
                            | "host_unreachable"
                            | "remote_daemon_unavailable"
                            | "framing"
                    ) =>
                {
                    AttachReconnectDecision::Retry
                }
                _ => AttachReconnectDecision::Fail,
            },
            Some(_) => AttachReconnectDecision::Fail,
        },
    }
}
