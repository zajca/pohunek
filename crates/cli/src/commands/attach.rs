//! `pohunek attach` — attach the local terminal to a PTY-backed session.
//!
//! Works against a local or remote host: the control RPCs go through the
//! transport-agnostic [`Client`], and the raw second connection (the attach byte
//! stream) is opened over the *same* transport via [`crate::client::attach_raw`].
//! Press Ctrl-] (0x1d) while attached to detach from the session without
//! stopping the PTY process.
//!
//! This module owns the attach lifecycle — [`run_attach`], the reconnect loop and
//! the bridge between the terminal and the byte stream — and delegates each
//! concern to a submodule: [`config`] loads and validates `attach.conf`,
//! [`reconnect`] classifies a lost stream and decides whether to retry,
//! [`resume`] keeps or resets the terminal across a reconnect, [`framed`]
//! decodes the framed stream, [`menu`] is the attach dialog, [`status`] shapes
//! the session status the dialog shows, [`terminal`] owns raw mode and terminal
//! geometry, [`input`] routes typed bytes and [`requests`] builds the attach
//! RPCs.

mod buffered_output;
mod config;
mod framed;
mod input;
mod menu;
mod program_status;
mod reconnect;
mod requests;
mod resume;
mod resume_report;
mod shortcut;
mod status;
mod terminal;

use std::time::{Duration, Instant};

use pohunek_terminal::{Compositor, MenuState};
use protocol::{SessionAttachResult, SessionId, TerminalDimensions};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time;

use self::buffered_output::{BufferedOutput, OUTPUT_QUEUE_BYTES};
use self::program_status::ProgramStatus;
use self::shortcut::ShortcutDecoder;
use crate::client::{Client, PinnedHost, RawStream};
use crate::error::CliError;
use crate::paths::Paths;
use crate::target::Target;

pub(crate) use self::config::ATTACH_CONF_FILE;
use self::config::{AttachConfig, AttachLivenessConfig};
use self::framed::{feed_framed_events, FramedDecoder, FramedEvent};
use self::input::{handle_stdin_event, read_stdin_event, PendingStreamInput, StdinInputContext};
use self::menu::{
    close_modal, handle_menu_task_result, handle_status_update, menu_may_paint, paint_modal,
    settle_stream_close, wait_for_menu_task, MenuRuntime, ModalState, MAX_MODAL_BUFFER_BYTES,
};
use self::reconnect::{
    apply_attach_keepalive, attach_transport_loss, confirm_session_ended, is_session_ended_refusal,
    next_reconnect_call, reconnect_decision_from_error, reconnect_or_finish,
    reconnectable_attach_error, reset_reconnect_budget, AttachReconnectBudget,
    AttachReconnectDecision, AttachStreamEnd,
};
use self::requests::{
    attach_client_label, build_attach_request, detach_ended_stream, detach_stream,
    self_feedback_origin, send_detach, stream_error_from_detach,
};
use self::resume::{
    finish_kept_terminal, keeps_terminal_across_reconnect, restore_terminal_output_modes,
    resume_allowed_for_terminal, FramedResume,
};
use self::status::{
    load_initial_status_snapshot, recv_status_update, shutdown_status_updates,
    spawn_status_updates, StatusUpdates,
};
use self::terminal::{
    apply_resize_after_signal_registration, apply_terminal_resize, current_terminal_dimensions,
    flush_output_before_restore, is_tty, prepare_attach_terminal, terminal_size, write_available,
    RawTerminal,
};

const IO_BUFFER_BYTES: usize = 8192;
/// Longest wait for the terminal to take queued output at each exit step: before
/// it leaves raw mode, and over the whole teardown. A stuck terminal must not
/// hold back a detach or stop.
const OUTPUT_FLUSH_BEFORE_RESTORE_TIMEOUT: Duration = Duration::from_secs(2);
// Five rows fit the borders, the title and the first two lines of a dialog, so
// the action line of a confirmation stays visible.
const MIN_ROWS_FOR_MENU: u16 = 5;

#[derive(Debug, Clone)]
struct AttachControlContext {
    host: PinnedHost,
    paths: Paths,
    target: Target,
}

/// Run top-level `attach` against the daemon for `host`.
///
/// # Errors
///
/// Returns [`CliError`] if the daemon is unreachable, the host cannot be
/// resolved, attach negotiation fails, terminal raw mode cannot be configured, or
/// raw I/O fails.
pub(crate) async fn run_attach(
    host: &str,
    paths: &Paths,
    target: &Target,
    take: bool,
) -> Result<(), CliError> {
    // The mode cleanup a stream that kept the terminal owes. It survives the
    // small-terminal reset of the resume memory below, so a window that shrank
    // during the outage still gets the cleanup, and every exit path of the
    // loop writes it exactly once here. (#2536 R19/R20/R21, review findings 5
    // and 12)
    let mut cleanup_owed = false;
    let result = run_attach_loop(host, paths, target, take, &mut cleanup_owed).await;
    if cleanup_owed {
        finish_kept_terminal();
    }
    result
}

async fn run_attach_loop(
    host: &str,
    paths: &Paths,
    target: &Target,
    take: bool,
    cleanup_owed: &mut bool,
) -> Result<(), CliError> {
    // Every connection of this attach, retries and menu actions included, goes
    // to the peer the name selects now.
    let host = &PinnedHost::resolve(host).await?;
    // Tell the daemon which session+instance this client is itself running inside,
    // so it can refuse a self-feeding attach loop before it starts. Reported for
    // every transport: the loop is reachable even over a same-host loopback TCP
    // attach, and the daemon-id pairing prevents a false positive against a
    // different daemon that reuses the same session-id string.
    let (origin_session_id, origin_daemon_id, origin_worker_id) = self_feedback_origin();
    let attach_config = AttachConfig::load(paths)?;
    // Program-status emitter of the whole attach: reconnects carry it over, so
    // a resumed stream re-reports the mapped state instead of downgrading a
    // `done` record to `idle` (#2625). The records are terminal control
    // sequences, so a redirected or piped stdout never receives them.
    let mut program_status =
        ProgramStatus::new(attach_config.program_status && is_tty(libc::STDOUT_FILENO));
    let mut reconnect = AttachReconnectBudget::default();
    // Set once `wait_for_attach_reconnect` returns `true`: the next attach
    // follows a `Reattach` probe, so only then may a `session_not_found` or
    // `session_not_running` refusal be confirmed as an ended session. The
    // first attach reaches the same `run_attach_once` error path, and its
    // refusal must surface unchanged (it targets a wrong or dead session).
    // Never cleared once set: every refused re-attach falls through to the
    // `StreamClosed` path below, so the next iteration is only reached
    // through `wait_for_attach_reconnect` returning `true` — a fresh
    // `Reattach` probe — and a further refusal is always confirmable.
    let mut reattaching = false;
    // Offset resume memory across the reconnect loop: each framed attach
    // updates it, and the next attach presents it as a resume point.
    let mut framed_resume = FramedResume::default();
    // Shadow grid of the attach modal, carried across reconnects so a resumed
    // reattach keeps the screen instead of starting from an empty compositor.
    let mut shadow_compositor: Option<Compositor> = None;
    // `--take` claims the role on the attach the user started, not on every
    // automatic reconnect: a reconnect that repeated it would steal the role
    // back from a client that legitimately took over during the outage.
    let mut first_attach = true;
    // Short-lived streams this attach started a fresh budget for, counted from
    // the last stream that outlived the recovery bound (#2539).
    let mut budget_resets = 0_usize;

    loop {
        // A terminal too short for the menu is not tracked across reconnects:
        // its next attach starts from a snapshot and sends no resume point.
        if !resume_allowed_for_terminal(terminal_size(libc::STDOUT_FILENO).map(|(_, rows)| rows)) {
            framed_resume = FramedResume::default();
        }
        // When this stream first forwarded session bytes to the terminal. A
        // stream that does proves the path works again, which gives the next
        // outage its own reconnect window and attempt count (#2539), and its
        // lifetime from that byte bounds the consecutive-reset cap.
        let mut first_output_at: Option<Instant> = None;
        // `run_attach_once` maps every raw stream outcome to
        // `AttachStreamEnd`, and every other request runs on the menu or
        // subscription connections, which never return here. Request errors
        // therefore mean: a refused attach on the first iteration (when
        // `reattaching` is false), or a refused re-attach after a `Reattach`
        // probe (when `reattaching` is true). See `is_session_ended_refusal`
        // for why a refused re-attach is confirmed instead of propagated.
        let end = match run_attach_once(
            host,
            paths,
            target,
            origin_session_id.clone(),
            origin_daemon_id.clone(),
            origin_worker_id.clone(),
            take && first_attach,
            attach_config.liveness,
            &mut framed_resume,
            &mut shadow_compositor,
            &mut program_status,
            cleanup_owed,
            &mut first_output_at,
        )
        .await
        {
            Ok(end) => end,
            Err(error)
                if reattaching
                    && (is_session_ended_refusal(&error)
                        || matches!(
                            reconnect_decision_from_error(&error),
                            AttachReconnectDecision::Retry
                        )) =>
            {
                // The confirm ended the attach outright, or reports the
                // session alive again (a `resume` raced the stop): in the
                // latter case fall through to the normal `StreamClosed`
                // reconnect path below, where `reconnect.next` and
                // `wait_for_attach_reconnect` apply the attempt limit,
                // interval, and window. A retryable re-attach refusal
                // (a draining daemon answered `daemon_shutting_down`
                // between the probe and the re-attach) takes the same
                // path: the tail below spends one attempt per refused
                // re-attach, so the attempt limit and the window bound
                // the retry.
                if is_session_ended_refusal(&error) {
                    let ended = confirm_session_ended(host, paths, target).await?;
                    if ended {
                        write_program_status_report(&program_status.lost_report());
                        return Ok(());
                    }
                }
                AttachStreamEnd::StreamClosed
            }
            Err(error) => return Err(error),
        };
        first_attach = false;
        // A reconnect that resumes keeps the terminal and prints no retry line.
        let rows = terminal_size(libc::STDOUT_FILENO).map(|(_, rows)| rows);
        let resuming = framed_resume.resume_point().is_some() && resume_allowed_for_terminal(rows);
        if let AttachStreamEnd::SessionRemoved { worktrees_failed } = end {
            if worktrees_failed > 0 {
                eprintln!(
                    "[pohunek] session {} removed, but {worktrees_failed} worktree checkout(s) \
                     could not be deleted and need manual cleanup",
                    target.session_id
                );
            }
        }
        if let Some(delivered_at) = first_output_at {
            // The reattached stream carried session output, so the outage is
            // over. A stream that outlived the recovery bound also clears the
            // cap, because it forwarded traffic instead of dying at once: the
            // attach reconnects for as long as it runs. A short-lived stream
            // spends one of the consecutive resets only, so a path that
            // delivers the daemon's repaint and dies at once stays finite.
            reset_reconnect_budget(
                delivered_at.elapsed(),
                &attach_config,
                &mut budget_resets,
                &mut reconnect,
            );
        }
        let Some(call) = next_reconnect_call(
            &target.session_id,
            end,
            &mut reconnect,
            &attach_config,
            resuming,
        ) else {
            return Ok(());
        };
        if !reconnect_or_finish(
            host,
            paths,
            target,
            &attach_config.reconnect,
            call,
            &mut program_status,
        )
        .await?
        {
            return Ok(());
        }
        reattaching = true;
    }
}

/// Tracks session output just queued for the terminal and queues the
/// program-status reports that waited for it to leave a sequence.
async fn write_ready_program_status<W>(
    program_status: &mut ProgramStatus,
    forwarded: &[u8],
    stdout: &mut W,
) -> Result<(), CliError>
where
    W: AsyncWrite + Unpin,
{
    let report = program_status.forwarded(forwarded);
    if !report.is_empty() {
        stdout.write_all(&report).await?;
    }
    Ok(())
}

/// Writes a program-status report to the outer terminal after the attach loop
/// tore its own output down. Best effort: the report is a terminal hint, and
/// the caller already reports the real failure on stderr.
fn write_program_status_report(report: &[u8]) {
    use std::io::Write as _;
    if report.is_empty() {
        return;
    }
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(report);
    let _ = stdout.flush();
}

#[expect(
    clippy::too_many_arguments,
    reason = "one attach attempt threads host, origin, take, resume memory, the carried shadow grid and the cleanup debt through a single call"
)]
async fn run_attach_once(
    host: &PinnedHost,
    paths: &Paths,
    target: &Target,
    origin_session_id: Option<SessionId>,
    origin_daemon_id: Option<String>,
    origin_worker_id: Option<String>,
    take: bool,
    liveness: AttachLivenessConfig,
    framed_resume: &mut FramedResume,
    shadow_compositor: &mut Option<Compositor>,
    program_status: &mut ProgramStatus,
    cleanup_owed: &mut bool,
    first_output_at: &mut Option<Instant>,
) -> Result<AttachStreamEnd, CliError> {
    let initial_dimensions = current_terminal_dimensions();
    let resume_point = framed_resume.resume_point();
    // The terminal still carries the modes of the previous stream when that
    // stream kept it (`cleanup_owed`), whether or not this attach presents a
    // resume point: a small terminal drops the point but not the debt.
    let kept_terminal = resume_point.is_some() || *cleanup_owed;
    let attach_request = build_attach_request(
        target,
        initial_dimensions,
        origin_session_id,
        origin_daemon_id,
        origin_worker_id,
        take.then_some(protocol::AttachOwnership::Take),
        Some(attach_client_label()),
        Some(protocol::AttachStreamFormat::Framed),
        resume_point,
    )?;
    let mut client = Client::connect_pinned(host, paths).await?;
    let result = client.request(&attach_request).await?;
    let attach: SessionAttachResult = protocol::tolerant::from_value(result)?;
    // A daemon that predates framed attaches ignores the request and echoes
    // no format: the client falls back to the raw stream.
    let framed = attach.stream_format == Some(protocol::AttachStreamFormat::Framed);
    if attach.is_owner == Some(false) {
        eprintln!(
            "pohunek: attached as a viewer; another client owns this session's size and input"
        );
    }

    // Open the raw second connection over the same transport as the control
    // connection. The SDK writes the daemon attach prelude before returning, so
    // the CLI only owns terminal resize/forward/detach behavior.
    let stream = client.attach_raw(&attach.stream_id).await?;
    // An overlay TCP path can stop forwarding without a FIN, which would leave
    // the attach blocked in a read nobody answers. The kernel keepalive of the
    // stream socket is the client's only detector of that (#2539); the local
    // Unix socket has none and is left alone.
    if let RawStream::Remote(remote) = &stream {
        apply_attach_keepalive(remote, liveness);
    }
    match stream {
        // Box the large attach future to keep this enclosing future small.
        RawStream::Local(stream) => {
            Box::pin(attach_over_stream(
                stream,
                client,
                &attach.stream_id,
                host,
                paths,
                target,
                initial_dimensions,
                framed_resume,
                shadow_compositor,
                program_status,
                framed,
                kept_terminal,
                cleanup_owed,
                first_output_at,
                AttachStreamTransport::Local,
            ))
            .await
        }
        RawStream::Remote(stream) => {
            Box::pin(attach_over_stream(
                stream,
                client,
                &attach.stream_id,
                host,
                paths,
                target,
                initial_dimensions,
                framed_resume,
                shadow_compositor,
                program_status,
                framed,
                kept_terminal,
                cleanup_owed,
                first_output_at,
                AttachStreamTransport::Remote,
            ))
            .await
        }
        RawStream::Ssh(stream) => {
            Box::pin(attach_over_stream(
                stream,
                client,
                &attach.stream_id,
                host,
                paths,
                target,
                initial_dimensions,
                framed_resume,
                shadow_compositor,
                program_status,
                framed,
                kept_terminal,
                cleanup_owed,
                first_output_at,
                // The ssh channel is a network path: a read error means the
                // link died, not that the daemon refused the stream.
                AttachStreamTransport::Ssh,
            ))
            .await
        }
        _ => unreachable!("unsupported raw attach stream transport"),
    }
}

/// Bridges the terminal and stream after attach negotiation.
#[expect(
    clippy::too_many_arguments,
    reason = "the attach future threads the pinned host, paths, target, terminal size, resume memory and framing through one call"
)]
async fn attach_over_stream<S>(
    stream: S,
    mut client: Client,
    stream_id: &str,
    host: &PinnedHost,
    paths: &Paths,
    target: &Target,
    initial_dimensions: Option<TerminalDimensions>,
    framed_resume: &mut FramedResume,
    shadow_compositor: &mut Option<Compositor>,
    program_status: &mut ProgramStatus,
    framed: bool,
    kept_terminal: bool,
    cleanup_owed: &mut bool,
    first_output_at: &mut Option<Instant>,
    transport: AttachStreamTransport,
) -> Result<AttachStreamEnd, CliError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // A terminal large enough for the menu tracks status for its dialog; an
    // emitting attach tracks status for the program-status records at every
    // terminal size (#2625).
    let menu_size =
        terminal_size(libc::STDOUT_FILENO).filter(|&(_, rows)| rows >= MIN_ROWS_FOR_MENU);
    let (modal, status_updates) = if menu_size.is_some() || program_status.is_enabled() {
        let snapshot =
            load_initial_status_snapshot(&mut client, host.label(), &target.session_id).await;
        // Best-effort live status updates keep the transient modal current. A
        // dropped subscription leaves the last snapshot available without
        // interrupting raw terminal passthrough.
        let updates = spawn_status_updates(
            host.clone(),
            paths.clone(),
            target.session_id.clone(),
            snapshot.clone(),
        );
        // A resumed reconnect keeps the shadow grid the previous stream fed,
        // so the menu background and the screen survive the gap; a repaint
        // resets it when it arrives.
        let modal = menu_size.map(|(cols, rows)| {
            let compositor = shadow_compositor
                .take()
                .unwrap_or_else(|| Compositor::new(cols, rows));
            ModalState {
                compositor,
                snapshot: snapshot.clone(),
                pending_output: Vec::new(),
                active: false,
            }
        });
        (modal, Some(updates))
    } else {
        (None, None)
    };

    forward_attached_stream(
        AttachIo {
            stream,
            stdin: tokio::io::stdin(),
            stdout: tokio::io::stdout(),
            transport,
        },
        client,
        stream_id.to_owned(),
        AttachControlContext {
            host: host.clone(),
            paths: paths.clone(),
            target: target.clone(),
        },
        modal,
        status_updates,
        program_status,
        initial_dimensions,
        framed_resume,
        shadow_compositor,
        framed,
        kept_terminal,
        cleanup_owed,
        first_output_at,
    )
    .await
}

/// Handles one socket read, settling a stream close against any pending
/// termination request.
async fn handle_socket_read<W>(
    input: &[u8],
    stdout: &mut W,
    modal: &mut Option<ModalState>,
    menu: &mut MenuRuntime,
    (target, terminal): (&Target, &mut Option<RawTerminal>),
) -> Result<Option<AttachStreamEnd>, CliError>
where
    W: AsyncWrite + Unpin,
{
    let Some(end) = handle_socket_output(input, stdout, modal, menu).await? else {
        return Ok(None);
    };
    settle_stream_close(end, target, menu, modal, terminal, stdout)
        .await
        .map(Some)
}

async fn handle_socket_output<W>(
    input: &[u8],
    stdout: &mut W,
    modal: &mut Option<ModalState>,
    menu: &mut MenuRuntime,
) -> Result<Option<AttachStreamEnd>, CliError>
where
    W: AsyncWrite + Unpin,
{
    if input.is_empty() {
        return Ok(Some(AttachStreamEnd::StreamClosed));
    }
    if let Some(modal) = modal.as_mut() {
        modal.compositor.feed(input);
        if modal.active {
            if modal.pending_output.len().saturating_add(input.len()) > MAX_MODAL_BUFFER_BYTES {
                close_modal(stdout, Some(modal)).await?;
                if let Some(state) = menu.state.as_mut() {
                    *state = MenuState::Closed;
                }
                stdout.write_all(input).await?;
            } else {
                modal.pending_output.extend_from_slice(input);
            }
        } else {
            stdout.write_all(input).await?;
        }
    } else {
        stdout.write_all(input).await?;
    }
    Ok(None)
}

/// The attach byte stream and the terminal input and output it is bridged to.
#[derive(Debug)]
struct AttachIo<S, I, O> {
    stream: S,
    stdin: I,
    stdout: O,
    /// Where the stream goes, which decides whether a transport error is a
    /// liveness loss or an ordinary failure (#2539).
    transport: AttachStreamTransport,
}

/// Where the raw attach stream reaches the daemon (#2539).
///
/// Only the overlay TCP path can stop forwarding without a FIN, and only there
/// is a transport failure a reason to reattach: the local Unix socket fails
/// when the daemon fails, and the attach keeps reporting that as the fatal
/// error it always was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttachStreamTransport {
    /// The local Unix socket of a same-host daemon.
    Local,
    /// The overlay TCP path to a remote daemon.
    Remote,
    /// The SSH channel to a remote daemon: `ssh <host> pohunek bridge`.
    Ssh,
}

impl AttachStreamTransport {
    /// Whether a transport error of the stream means the path died rather than
    /// the daemon refusing the stream.
    fn reconnects_on_loss(self) -> bool {
        matches!(self, Self::Remote | Self::Ssh)
    }
}

/// Bidirectionally bridge the terminal and the attach byte stream until detach
/// or EOF, over any transport.
///
/// Uses [`tokio::io::split`] (generic) rather than a transport-specific
/// `into_split`, so the loop is identical for the local socket and a remote TCP
/// connection.
#[expect(
    clippy::too_many_lines,
    reason = "the attach select loop keeps stream input, output, stdin, resize, status and menu ordering in one place"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "the attach loop threads the stream, control context, menu state and resume memory through one loop"
)]
async fn forward_attached_stream<S, I, O>(
    io: AttachIo<S, I, O>,
    mut client: Client,
    stream_id: String,
    control: AttachControlContext,
    mut modal: Option<ModalState>,
    mut status_updates: Option<StatusUpdates>,
    program_status: &mut ProgramStatus,
    initial_dimensions: Option<TerminalDimensions>,
    framed_resume: &mut FramedResume,
    shadow_compositor: &mut Option<Compositor>,
    framed: bool,
    kept_terminal: bool,
    cleanup_owed: &mut bool,
    first_output_at: &mut Option<Instant>,
) -> Result<AttachStreamEnd, CliError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    I: AsyncRead + Unpin,
    O: AsyncWrite + Unpin,
{
    let (mut terminal, mut terminal_output, mut winch) =
        prepare_attach_terminal(&mut status_updates).await?;
    let (mut socket_read, mut socket_write) = tokio::io::split(io.stream);
    let (mut stdin, mut stdout) = (io.stdin, BufferedOutput::new(io.stdout));
    // Report the attach itself to a terminal that implements OSC 7577, before
    // the first session byte, so the sequence cannot tear against the stream.
    // A terminal without the protocol never set the token, so this sends
    // nothing there.
    if let Some(report) = resume_report::attach_report(&control.target) {
        let _ = stdout.write_all(&report).await;
        let _ = stdout.drain().await;
    }
    let (mut stdin_buf, mut socket_buf) = ([0_u8; IO_BUFFER_BYTES], [0_u8; IO_BUFFER_BYTES]);
    let mut menu = MenuRuntime::new(modal.is_some());
    let mut shortcuts = ShortcutDecoder::new();
    let mut shortcut_deadline = None;

    apply_resize_after_signal_registration(
        &mut client,
        &control.target,
        &stream_id,
        (&mut modal, &mut menu, &mut stdout),
        initial_dimensions,
    )
    .await?;

    let mut stream_input = PendingStreamInput::default();
    let mut framed_decoder = framed.then(FramedDecoder::new);
    // The kept terminal's modes are reset once per repaint: a repaint arrives
    // as several frames over several reads, and a reset between them would
    // switch off the modes its first frames just set. A complete repaint or a
    // `Gap` arms the reset for the next repaint of the stream.
    let mut repaint_reset = false;
    // A raw stream carries no repaint, so a terminal the previous stream kept
    // still has that stream's modes set. Reset them before the first raw byte
    // so the shell never inherits them. (#2536 R20)
    if kept_terminal && !framed {
        restore_terminal_output_modes(&mut stdout).await?;
    }
    let outcome: Result<AttachStreamEnd, CliError> = async {
        loop {
            if stream_input.detaching {
                // The detach does not wait for a program that does not read:
                // the stream takes what it can at once and the rest is dropped.
                let delivery = write_available(&mut socket_write, &mut stream_input.bytes).await;
                let dropped = std::mem::take(&mut stream_input.bytes).len();
                // The user ended the attach on purpose, so the resume record
                // goes too; the flush below carries it to the terminal while
                // the terminal is still in raw mode.
                if let Some(report) = resume_report::detach_report() {
                    let _ = stdout.write_all(&report).await;
                }
                // A purposeful detach clears the program-status records, the
                // child records included, so the panel stops showing an agent
                // this terminal stopped showing.
                let report = program_status.detach_report();
                if !report.is_empty() {
                    let _ = stdout.write_all(&report).await;
                }
                flush_output_before_restore(&mut stdout).await;
                // A stream that could not take all the input ends detached
                // unless the daemon reports a stream failure.
                let end = if delivery.is_err() || dropped > 0 {
                    detach_ended_stream(&mut client, &stream_id, &mut terminal).await
                } else {
                    Ok(detach_stream(&mut client, &stream_id, &mut terminal).await)
                };
                if dropped > 0 {
                    eprintln!(
                        "[pohunek] detached; {dropped} bytes of typed input were dropped unsent; \
                         input the daemon had not yet passed to the program may be dropped as well"
                    );
                }
                return end;
            }
            if stream_input.closing && stream_input.bytes.is_empty() && !stream_input.shut_down {
                // The write half closes and the connection stays open: the
                // daemon delivers the input still buffered, then closes the
                // stream, and the output is shown until it does.
                socket_write.shutdown().await?;
                stream_input.shut_down = true;
            }
            tokio::select! {
                written = socket_write.write(&stream_input.bytes), if !stream_input.bytes.is_empty() => {
                    let taken = match written {
                        Ok(written) => Ok(written),
                        Err(error) => match attach_transport_loss(&error, io.transport) {
                            Some(loss) => return Ok(AttachStreamEnd::LivenessLost(loss)),
                            None => Err(CliError::Io(error)),
                        },
                    }
                    .and_then(|written| stream_input.take_written(written));
                    taken?;
                }
                drained = stdout.drain(), if stdout.queued() > 0 => {
                    drained?;
                }
                read = socket_read.read(&mut socket_buf), if stdout.queued() < OUTPUT_QUEUE_BYTES => {
                    let read = match read {
                        Ok(read) => read,
                        Err(error) => match attach_transport_loss(&error, io.transport) {
                            Some(loss) => return Ok(AttachStreamEnd::LivenessLost(loss)),
                            None => return Err(CliError::Io(error)),
                        },
                    };
                    if read > 0 && first_output_at.is_none() {
                        *first_output_at = Some(Instant::now());
                    }
                    if read == 0 && stream_input.shut_down {
                        // The raw stream cannot carry a typed failure, so the
                        // daemon's detach reply reports one.
                        if let Ok(detach) = send_detach(&mut client, &stream_id).await {
                            if let Some(error) = stream_error_from_detach(detach) {
                                return Err(error);
                            }
                        }
                        return Ok(AttachStreamEnd::InputClosed);
                    }
                    let input = &socket_buf[..read];
                    let args = (&control.target, &mut terminal);
                    if framed_decoder.is_some() {
                        let events = feed_framed_events(input, &mut framed_decoder, framed_resume)?;
                        // A repaint on a kept terminal means the daemon seeded
                        // from a snapshot. The seed never switches mouse, focus
                        // or the alternate screen off, so reset the modes of the previous stream before the
                        // repaint (see `repaint_reset`).
                        for event in events {
                            match event {
                                FramedEvent::Runtime(_) => {}
                                FramedEvent::Gap => repaint_reset = false,
                                FramedEvent::Exit => {
                                    // The runtime ended. The daemon closes the
                                    // stream after this frame, so settle it like
                                    // any close: a menu Remove or Kill that was
                                    // running reports its result here.
                                    if let Some(end) = handle_socket_read(
                                        &[],
                                        &mut stdout,
                                        &mut modal,
                                        &mut menu,
                                        args,
                                    )
                                    .await?
                                    {
                                        let end = settle_stream_close(
                                            end,
                                            &control.target,
                                            &mut menu,
                                            &mut modal,
                                            &mut terminal,
                                            &mut stdout,
                                        )
                                        .await?;
                                        return Ok(end);
                                    }
                                    return Ok(AttachStreamEnd::StreamClosed);
                                }
                                FramedEvent::Bytes { payload, next } => {
                                    if let Some(next) = next {
                                        framed_resume.last_offset = Some(next);
                                    }
                                    if let Some(end) = handle_socket_output(
                                        &payload,
                                        &mut stdout,
                                        &mut modal,
                                        &mut menu,
                                    )
                                    .await?
                                    {
                                        let end = settle_stream_close(
                                            end,
                                            &control.target,
                                            &mut menu,
                                            &mut modal,
                                            &mut terminal,
                                            &mut stdout,
                                        )
                                        .await?;
                                        return Ok(end);
                                    }
                                    write_ready_program_status(
                                        program_status,
                                        &payload,
                                        &mut stdout,
                                    )
                                    .await?;
                                }
                                FramedEvent::Repaint {
                                    payload,
                                    dimensions,
                                    watermark,
                                    complete,
                                } => {
                                    if complete {
                                        framed_resume.last_offset = Some(watermark);
                                    } else {
                                        // Cut inside the repaint: no resume point.
                                        framed_resume.last_offset = None;
                                    }
                                    if kept_terminal && !repaint_reset {
                                        restore_terminal_output_modes(&mut stdout).await?;
                                    }
                                    // Stay disarmed until the repaint is
                                    // complete; the next repaint (after a
                                    // `Gap`) resets again.
                                    repaint_reset = !complete;
                                    if let Some(modal) = modal.as_mut() {
                                        // A repaint redraws the screen from
                                        // scratch, so the shadow grid restarts
                                        // with it (a carried grid from a resumed
                                        // reconnect would otherwise be stale).
                                        let (cols, rows) = dimensions;
                                        modal.compositor = Compositor::new(cols, rows);
                                        modal.pending_output.clear();
                                    }
                                    if let Some(end) = handle_socket_output(
                                        &payload,
                                        &mut stdout,
                                        &mut modal,
                                        &mut menu,
                                    )
                                    .await?
                                    {
                                        let end = settle_stream_close(
                                            end,
                                            &control.target,
                                            &mut menu,
                                            &mut modal,
                                            &mut terminal,
                                            &mut stdout,
                                        )
                                        .await?;
                                        return Ok(end);
                                    }
                                    write_ready_program_status(
                                        program_status,
                                        &payload,
                                        &mut stdout,
                                    )
                                    .await?;
                                }
                            }
                        }
                        if read > 0 {
                            continue;
                        }
                        // A framed EOF settles like a raw close.
                        if let Some(end) =
                            handle_socket_read(&[], &mut stdout, &mut modal, &mut menu, args).await?
                        {
                            return Ok(end);
                        }
                        continue;
                    }
                    if let Some(end) =
                        handle_socket_read(input, &mut stdout, &mut modal, &mut menu, args).await?
                    {
                        return Ok(end);
                    }
                    write_ready_program_status(program_status, input, &mut stdout).await?;
                }
                event = read_stdin_event(
                    &mut stdin,
                    &mut stdin_buf,
                    shortcut_deadline,
                ), if stream_input.accepts_stdin() && menu_may_paint(modal.as_ref(), &stdout) => {
                    let ctx = StdinInputContext {
                        stream_input: &mut stream_input,
                        stdout: &mut stdout,
                        client: &mut client,
                        stream_id: &stream_id,
                        terminal: &mut terminal,
                        modal: &mut modal,
                        menu: &mut menu,
                        shortcuts: &mut shortcuts,
                        shortcut_deadline: &mut shortcut_deadline,
                        control: &control,
                    };
                    let end = handle_stdin_event(event?, &mut stdin_buf, ctx).await?;
                    if let Some(end) = end {
                        return Ok(end);
                    }
                }
                resized = winch.recv() => {
                    if resized.is_none() {
                        continue;
                    }
                    apply_terminal_resize(
                        &mut client,
                        &control.target,
                        &stream_id,
                        &mut modal,
                        &mut menu,
                        &mut stdout,
                    ).await?;
                }
                update = recv_status_update(&mut status_updates), if status_updates.is_some() && menu_may_paint(modal.as_ref(), &stdout) => {
                    if let Some(update) = update {
                        // Program-status records follow the same update, in
                        // client output order, never into the attach stream;
                        // while the session output sits inside a sequence
                        // they wait for it to close.
                        let report = program_status.observe(&update);
                        if !report.is_empty() {
                            stdout.write_all(&report).await?;
                        }
                        if handle_status_update(update, &mut modal) {
                            paint_modal(
                                &mut stdout,
                                modal.as_mut().expect("active modal state exists"),
                            ).await?;
                        }
                    } else {
                        shutdown_status_updates(&mut status_updates).await;
                    }
                }
                task = wait_for_menu_task(&mut menu.task), if menu.task.is_some() => {
                    if let Some(end) = handle_menu_task_result(
                        task,
                        &control.target,
                        &mut menu.task,
                        &mut menu.state,
                        &mut modal,
                        &mut terminal,
                        &mut stdout,
                    ).await? {
                        return Ok(end);
                    }
                }
            }
        }
    }
    .await;

    // A session the attach definitively lost turns its program-status record
    // to `error` before the terminal leaves raw mode, so the panel does not
    // keep claiming the agent is working (#2625). A plain close may reconnect,
    // a detach already emitted its `clear`, and an input close leaves the
    // records to the terminal (it drops `working`/`blocked` when the client
    // process ends).
    let end_report = match &outcome {
        Ok(AttachStreamEnd::SessionStopped | AttachStreamEnd::SessionRemoved { .. }) => {
            program_status.lost_report()
        }
        Ok(_) => Vec::new(),
        Err(error) if reconnectable_attach_error(error) => Vec::new(),
        Err(_) => program_status.lost_report(),
    };
    if !end_report.is_empty() {
        let _ = stdout.write_all(&end_report).await;
    }

    // A framed stream that ends with a close or a lost transport reconnects
    // with its resume point: the terminal (screen and modes) is kept across the
    // resumed reconnect, so the mode cleanup is never written before a resume.
    // A stream ending any other way, or without a resume point, restores as
    // today.
    let keep_terminal = keeps_terminal_across_reconnect(
        framed,
        matches!(
            &outcome,
            Ok(AttachStreamEnd::StreamClosed | AttachStreamEnd::LivenessLost(_))
        ),
        framed_resume.resume_point().is_some(),
    );
    *cleanup_owed = keep_terminal;
    // Best-effort restore; do not mask the loop's real outcome with a teardown
    // write error.
    let teardown = async {
        let _ = close_modal(&mut stdout, modal.as_mut()).await;
        if keep_terminal {
            terminal_output.give_up();
        } else {
            let _ = terminal_output.restore(&mut stdout).await;
        }
        let _ = stdout.flush().await;
        // Carry the shadow grid to the next attach of the reconnect loop.
        if let Some(modal) = modal.take() {
            *shadow_compositor = Some(modal.compositor);
        }
    };
    if time::timeout(OUTPUT_FLUSH_BEFORE_RESTORE_TIMEOUT, teardown)
        .await
        .is_err()
    {
        // The terminal takes no output: skip the mode cleanup instead of
        // repeating it as a blocking write when the guard drops.
        terminal_output.give_up();
    }
    shutdown_status_updates(&mut status_updates).await;
    finish_attach_outcome(&mut client, &stream_id, outcome).await
}

async fn finish_attach_outcome(
    client: &mut Client,
    stream_id: &str,
    outcome: Result<AttachStreamEnd, CliError>,
) -> Result<AttachStreamEnd, CliError> {
    if !matches!(outcome, Ok(AttachStreamEnd::StreamClosed)) {
        return outcome;
    }
    // The raw stream cannot carry a typed terminal failure. Ask the daemon once
    // through the still-open control connection. A daemon replacement may have
    // closed that connection too, so only a typed result overrides reconnect.
    if let Ok(detach) = send_detach(client, stream_id).await {
        if let Some(error) = stream_error_from_detach(detach) {
            return Err(error);
        }
    }
    outcome
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use pohunek_terminal::{MenuEffect, MenuOutcome};
    use pohunek_test_support::env::TestEnv;
    use pohunek_test_support::wait::guard;
    use protocol::{event, method, Request, Response, SessionDetachResult, SessionInfo};
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, BufReader, DuplexStream};
    use tokio::net::{UnixListener, UnixStream};
    use tokio::sync::{mpsc, oneshot};
    use tokio::task::JoinHandle;

    use super::config::AttachReconnectConfig;
    use super::config::{
        DEFAULT_ATTACH_LIVENESS_TIMEOUT, DEFAULT_ATTACH_RECONNECT_INTERVAL,
        DEFAULT_ATTACH_RECONNECT_WINDOW, MAX_KEEPALIVE_PROBES,
    };
    use super::framed::MAX_REFUSAL_LINE_BYTES;
    use super::input::{
        flush_shortcut_input, handle_stdin_input, handle_stdin_read, update_shortcut_deadline,
        StdinEvent,
    };
    use super::menu::MenuTaskResult;
    use super::menu::{
        build_menu_new_session_request, handle_menu_input_chunk,
        handle_menu_input_chunk_with_decoder, open_modal, spawn_menu_task, MenuInputDecoder,
        MenuTask, MenuTaskAction, MenuTaskArgs, FIRST_MENU_GENERATION,
    };
    use super::reconnect::{
        reconnect_attempt_delay, reconnect_decision_from_state, AttachReconnectPermit,
        MAX_RECONNECT_BUDGET_RESETS,
    };
    use super::requests::{build_resize_request, self_feedback_origin_from};
    use super::resume::ATTACH_TERMINAL_MODE_CLEANUP;
    use super::shortcut::MenuInputMode;
    use super::status::{render_dialog_header, AttachStatusSnapshot};
    use super::terminal::{resize_after_signal_registration, TerminalOutputGuard};
    use super::*;

    /// Bytes each direction of the test attach stream buffers.
    const STREAM_BUFFER_BYTES: usize = 64;

    /// Output the test daemon writes before it reads input: more than the
    /// stream buffers.
    const STREAM_OUTPUT_BYTES: usize = 64 * 1024;

    /// Input typed before the detach shortcut: more than the stream buffers,
    /// in one terminal read.
    const DETACH_PREFIX_BYTES: usize = 4096;

    /// Ctrl-], the detach shortcut.
    const DETACH_SHORTCUT_BYTE: u8 = 0x1d;
    /// Byte of the shortcut that opens the attach menu.
    const MENU_SHORTCUT_BYTE: u8 = 0x1c;

    #[derive(Debug)]
    struct StatusConnectionControl {
        release_event: oneshot::Sender<()>,
        closed: oneshot::Receiver<()>,
    }

    #[derive(Debug)]
    struct StatusTestDaemon {
        paths: Paths,
        controls: mpsc::UnboundedReceiver<StatusConnectionControl>,
        active: Arc<AtomicUsize>,
        task: JoinHandle<()>,
        _env: TestEnv,
    }

    /// Keeps the private test root, and the socket inside it, alive.
    #[derive(Debug)]
    struct StdinTestSocket {
        _env: TestEnv,
    }

    #[derive(Debug)]
    struct StdinTestState {
        client: Client,
        stream_input: PendingStreamInput,
        stream_id: String,
        terminal: Option<RawTerminal>,
        modal: Option<ModalState>,
        menu: MenuRuntime,
        shortcuts: ShortcutDecoder,
        shortcut_deadline: Option<time::Instant>,
        control: AttachControlContext,
    }

    impl StdinTestState {
        fn new(client: Client, paths: Paths, menu_active: bool) -> Self {
            Self {
                client,
                stream_input: PendingStreamInput::default(),
                stream_id: "stream-test".to_owned(),
                terminal: None,
                modal: None,
                menu: MenuRuntime::new(menu_active),
                shortcuts: ShortcutDecoder::new(),
                shortcut_deadline: None,
                control: AttachControlContext {
                    host: PinnedHost::local(),
                    paths,
                    target: "local/s-42".parse().expect("test target"),
                },
            }
        }

        fn context<'a>(&'a mut self, stdout: &'a mut Vec<u8>) -> StdinInputContext<'a, Vec<u8>> {
            StdinInputContext {
                stream_input: &mut self.stream_input,
                stdout,
                client: &mut self.client,
                stream_id: &self.stream_id,
                terminal: &mut self.terminal,
                modal: &mut self.modal,
                menu: &mut self.menu,
                shortcuts: &mut self.shortcuts,
                shortcut_deadline: &mut self.shortcut_deadline,
                control: &self.control,
            }
        }
    }

    async fn connect_stdin_test_client() -> (Client, UnixStream, Paths, StdinTestSocket) {
        let (env, path) = test_socket();
        let listener = UnixListener::bind(&path).expect("bind stdin test daemon");
        let paths = status_test_paths(path);
        let client = Client::connect("local", &paths)
            .await
            .expect("connect stdin test client");
        let (server, _) = listener.accept().await.expect("accept stdin test client");
        (client, server, paths, StdinTestSocket { _env: env })
    }

    #[tokio::test]
    async fn stdin_event_reports_expired_shortcut_timeout() {
        let (mut stdin, _writer) = tokio::io::duplex(8);
        let mut buffer = [0_u8; 8];

        let event = read_stdin_event(&mut stdin, &mut buffer, Some(time::Instant::now()))
            .await
            .expect("wait for shortcut timeout");

        assert_eq!(event, StdinEvent::ShortcutTimeout);
    }

    #[test]
    fn shortcut_deadline_refreshes_after_each_pending_chunk() {
        let mut decoder = ShortcutDecoder::new();
        let first = decoder.push(b"\x1b[92;", MenuInputMode::Closed);
        assert!(first.bytes.is_empty());
        assert!(decoder.has_pending());
        let stale_deadline = time::Instant::now();
        let mut deadline = Some(stale_deadline);

        let second = decoder.push(b"5", MenuInputMode::Closed);
        update_shortcut_deadline(&decoder, &mut deadline);

        assert!(second.bytes.is_empty());
        assert!(decoder.has_pending());
        assert!(deadline.is_some_and(|deadline| deadline > stale_deadline));
    }

    #[tokio::test]
    async fn stdin_eof_queues_pending_input_and_closes_the_stream_input() {
        let (client, _server, paths, _socket) = connect_stdin_test_client().await;
        let mut state = StdinTestState::new(client, paths, false);
        let decoded = state
            .shortcuts
            .push(b"\x1b[92;", MenuInputMode::Unavailable);
        assert!(decoded.bytes.is_empty());
        state.shortcut_deadline = Some(time::Instant::now());
        let mut stdout = Vec::new();
        let mut buffer = [];

        let end = handle_stdin_read(0, &mut buffer, state.context(&mut stdout))
            .await
            .expect("handle stdin EOF");

        // The attach loop writes the queue and then shuts the stream's write
        // half down.
        assert_eq!(end, None);
        assert_eq!(state.stream_input.bytes, b"\x1b[92;");
        assert!(state.stream_input.closing);
        assert!(!state.shortcuts.has_pending());
        assert_eq!(state.shortcut_deadline, None);
    }

    #[tokio::test]
    async fn shortcut_timeout_routes_pending_input() {
        let (client, _server, paths, _socket) = connect_stdin_test_client().await;
        let mut state = StdinTestState::new(client, paths, false);
        let decoded = state
            .shortcuts
            .push(b"\x1b[92;", MenuInputMode::Unavailable);
        assert!(decoded.bytes.is_empty());
        state.shortcut_deadline = Some(time::Instant::now());
        let mut stdout = Vec::new();

        let end = flush_shortcut_input(state.context(&mut stdout))
            .await
            .expect("flush timed-out shortcut input");

        assert_eq!(end, None);
        assert_eq!(state.stream_input.bytes, b"\x1b[92;");
        assert!(!state.shortcuts.has_pending());
        assert_eq!(state.shortcut_deadline, None);
    }

    #[tokio::test]
    async fn csi_u_detach_marks_the_attach_for_detach() {
        let (client, _server, paths, _socket) = connect_stdin_test_client().await;
        let mut state = StdinTestState::new(client, paths, false);
        let mut stdout = Vec::new();

        let end = handle_stdin_input(b"\x1b[93;5u", state.context(&mut stdout))
            .await
            .expect("handle CSI-u detach");

        // The attach loop sends the detach request.
        assert_eq!(end, None);
        assert!(state.stream_input.detaching);
        assert!(state.stream_input.bytes.is_empty());
        assert!(!state.shortcuts.has_pending());
    }

    #[tokio::test]
    async fn input_typed_before_the_detach_shortcut_stays_queued_ahead_of_the_detach() {
        let (client, _server, paths, _socket) = connect_stdin_test_client().await;
        let mut state = StdinTestState::new(client, paths, false);
        let mut stdout = Vec::new();

        let end = handle_stdin_input(b"typed\x1b[93;5u", state.context(&mut stdout))
            .await
            .expect("handle input and the CSI-u detach");

        assert_eq!(end, None);
        assert_eq!(state.stream_input.bytes, b"typed");
        assert!(state.stream_input.detaching);
        assert!(!state.stream_input.accepts_stdin());
    }

    /// Test attach stream whose writes fail and whose reads never complete.
    #[derive(Debug)]
    struct UnwritableStream;

    impl AsyncRead for UnwritableStream {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Pending
        }
    }

    impl AsyncWrite for UnwritableStream {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// Typed input of [`DETACH_PREFIX_BYTES`] followed by the detach shortcut.
    fn typed_input_and_detach() -> (Vec<u8>, Vec<u8>) {
        let typed = vec![b'x'; DETACH_PREFIX_BYTES];
        let mut terminal_input = typed.clone();
        terminal_input.push(DETACH_SHORTCUT_BYTE);
        (typed, terminal_input)
    }

    /// Runs the attach loop on `stream` with the typed input and the detach
    /// shortcut in one terminal read, and checks that the daemon was asked to
    /// detach; its reply carries `detach_error`.
    async fn attach_until_detached<S>(
        stream: S,
        detach_error: Option<protocol::ProtocolError>,
    ) -> Result<AttachStreamEnd, CliError>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let (client, server, paths, _socket) = connect_stdin_test_client().await;
        let control = tokio::spawn(async move {
            let mut server = BufReader::new(server);
            let request = read_status_test_request(&mut server).await;
            assert_request(
                &request,
                method::SESSION_DETACH,
                json!({"stream_id": "stream-test"}),
            );
            write_status_test_response(
                &mut server,
                &request,
                json!({"detached": detach_error.is_none(), "error": detach_error}),
            )
            .await;
        });
        let (_typed, terminal_input) = typed_input_and_detach();
        let (mut terminal, stdin) = tokio::io::duplex(terminal_input.len());
        terminal
            .write_all(&terminal_input)
            .await
            .expect("type the input and the detach shortcut");
        let control_context = AttachControlContext {
            host: PinnedHost::local(),
            paths,
            target: "local/s-42".parse().expect("test target"),
        };

        let end = guard(
            "the attach loop ends after the detach shortcut",
            Box::pin(forward_attached_stream(
                AttachIo {
                    stream,
                    stdin,
                    stdout: tokio::io::sink(),
                    transport: AttachStreamTransport::Remote,
                },
                client,
                "stream-test".to_owned(),
                control_context,
                None,
                None,
                &mut ProgramStatus::new(false),
                None,
                &mut FramedResume::default(),
                &mut None,
                false,
                false,
                &mut false,
                &mut None,
            )),
        )
        .await;
        guard("the detach request is answered", control)
            .await
            .expect("detach test daemon");
        drop(terminal);
        end
    }

    /// Spawns a daemon end that reads the first byte of the client's input,
    /// which shows the detach shortcut was taken, then ends its output while
    /// it keeps its input open and unread.
    fn end_output_after_the_first_input_byte(
        mut daemon_end: DuplexStream,
    ) -> JoinHandle<DuplexStream> {
        tokio::spawn(async move {
            let mut first = [0_u8; 1];
            daemon_end
                .read_exact(&mut first)
                .await
                .expect("read the first input byte");
            daemon_end.shutdown().await.expect("end the stream output");
            daemon_end
        })
    }

    #[tokio::test]
    async fn a_detach_after_unread_input_delivers_what_the_stream_took_and_drops_the_rest() {
        let (stream, mut daemon_end) = tokio::io::duplex(STREAM_BUFFER_BYTES);

        let end = attach_until_detached(stream, None).await;

        assert!(matches!(end, Ok(AttachStreamEnd::Detached)), "{end:?}");
        // The program reads nothing while the client detaches. What the
        // stream took arrives in order; the remainder is dropped.
        let mut delivered = Vec::new();
        daemon_end
            .read_to_end(&mut delivered)
            .await
            .expect("read the client's input");
        let typed = typed_input_and_detach().0;
        assert_eq!(delivered.len(), STREAM_BUFFER_BYTES);
        assert_eq!(delivered, typed[..STREAM_BUFFER_BYTES]);
    }

    /// Terminal bytes shared between a gated terminal and the test.
    #[derive(Default)]
    struct TerminalState {
        taken: Vec<u8>,
        /// Bytes the terminal still accepts before it stops taking output.
        room: usize,
        /// A write found the terminal not taking output.
        full: bool,
        waker: Option<std::task::Waker>,
    }

    /// A terminal that accepts a set number of bytes and then waits for the
    /// test to open it further.
    #[derive(Clone)]
    struct GatedTerminal(Arc<std::sync::Mutex<TerminalState>>);

    impl GatedTerminal {
        fn with_room(room: usize) -> Self {
            Self(Arc::new(std::sync::Mutex::new(TerminalState {
                room,
                ..TerminalState::default()
            })))
        }

        fn open_fully(&self) {
            let mut state = self.0.lock().expect("terminal state");
            state.room = usize::MAX;
            if let Some(waker) = state.waker.take() {
                waker.wake();
            }
        }

        fn taken(&self) -> Vec<u8> {
            self.0.lock().expect("terminal state").taken.clone()
        }

        fn is_full(&self) -> bool {
            self.0.lock().expect("terminal state").full
        }
    }

    impl AsyncWrite for GatedTerminal {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            let mut state = self.0.lock().expect("terminal state");
            if state.room == 0 {
                state.full = true;
                state.waker = Some(cx.waker().clone());
                return std::task::Poll::Pending;
            }
            let taken = state.room.min(buf.len());
            state.room -= taken;
            state.taken.extend_from_slice(&buf[..taken]);
            std::task::Poll::Ready(Ok(taken))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// Scheduler turns that show a loop made no further progress.
    const SCHEDULER_YIELDS: usize = 4096;

    async fn settle() {
        for _ in 0..SCHEDULER_YIELDS {
            tokio::task::yield_now().await;
        }
    }

    fn dialog_modal() -> ModalState {
        ModalState {
            compositor: Compositor::new(80, 24),
            snapshot: AttachStatusSnapshot::unknown("local", "s-42"),
            pending_output: Vec::new(),
            active: false,
        }
    }

    /// Runs the attach loop on `stream` and `terminal_input` against `stdout`
    /// next to `scenario`, which ends the run.
    async fn run_attach_against<T>(
        stream: DuplexStream,
        terminal_input: DuplexStream,
        stdout: GatedTerminal,
        modal: Option<ModalState>,
        scenario: impl std::future::Future<Output = T>,
    ) -> T {
        run_attach_against_framed(
            stream,
            terminal_input,
            stdout,
            modal,
            false,
            false,
            scenario,
        )
        .await
    }

    async fn run_attach_against_framed<T>(
        stream: DuplexStream,
        terminal_input: DuplexStream,
        stdout: GatedTerminal,
        modal: Option<ModalState>,
        framed: bool,
        resumed: bool,
        scenario: impl std::future::Future<Output = T>,
    ) -> T {
        let (client, _server, paths, _socket) = connect_stdin_test_client().await;
        let mut test_resume = FramedResume::default();
        let mut test_shadow = None;
        let mut test_cleanup = false;
        let mut test_delivered: Option<Instant> = None;
        let mut test_program_status = ProgramStatus::new(false);
        let mut attach = Box::pin(forward_attached_stream(
            AttachIo {
                stream,
                stdin: terminal_input,
                stdout,
                transport: AttachStreamTransport::Remote,
            },
            client,
            "stream-test".to_owned(),
            AttachControlContext {
                host: PinnedHost::local(),
                paths,
                target: "local/s-42".parse().expect("test target"),
            },
            modal,
            None,
            &mut test_program_status,
            None,
            &mut test_resume,
            &mut test_shadow,
            framed,
            resumed,
            &mut test_cleanup,
            &mut test_delivered,
        ));
        tokio::select! {
            end = &mut attach => panic!("the attach loop ended: {end:?}"),
            out = guard("the attach scenario", scenario) => out,
        }
    }

    #[tokio::test]
    async fn stream_output_stops_being_read_once_the_terminal_holds_a_full_queue() {
        const FLOOD_BYTES: usize = 1024 * 1024;
        const WRITE_BYTES: usize = 1024;
        let (stream, daemon_end) = tokio::io::duplex(STREAM_BUFFER_BYTES);
        let (_daemon_input, mut daemon_output) = tokio::io::split(daemon_end);
        let (_typed, terminal_input) = tokio::io::duplex(1);
        let terminal = GatedTerminal::with_room(0);
        let written = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let flooding = Arc::clone(&written);
        let flood = tokio::spawn(async move {
            let chunk = [b'y'; WRITE_BYTES];
            for _ in 0..FLOOD_BYTES / WRITE_BYTES {
                if daemon_output.write_all(&chunk).await.is_err() {
                    return;
                }
                flooding.fetch_add(WRITE_BYTES, std::sync::atomic::Ordering::SeqCst);
            }
        });

        let probe = terminal.clone();
        let accepted = run_attach_against(stream, terminal_input, terminal, None, async move {
            pohunek_test_support::wait::wait_until("the terminal to be full", || async {
                probe.is_full().then_some(())
            })
            .await;
            settle().await;
            written.load(std::sync::atomic::Ordering::SeqCst)
        })
        .await;

        // The loop holds the queue, one more read and the stream's own buffer;
        // everything beyond stays with the stream's writer.
        let bound = OUTPUT_QUEUE_BYTES + IO_BUFFER_BYTES + STREAM_BUFFER_BYTES + WRITE_BYTES;
        assert!(
            accepted <= bound,
            "the loop kept reading stream output: {accepted} bytes read, at most {bound} expected"
        );
        assert!(!flood.is_finished(), "the whole flood was read");
        flood.abort();
    }

    #[tokio::test]
    async fn a_dialog_opened_over_a_partly_written_chunk_follows_the_whole_chunk() {
        const CHUNK: &[u8] = b"agent output that the terminal takes in pieces";
        const TAKEN_BYTES: usize = 7;
        let (stream, daemon_end) = tokio::io::duplex(STREAM_OUTPUT_BYTES);
        let (_daemon_input, mut daemon_output) = tokio::io::split(daemon_end);
        let (mut typed, terminal_input) = tokio::io::duplex(1);
        let terminal = GatedTerminal::with_room(TAKEN_BYTES);
        daemon_output
            .write_all(CHUNK)
            .await
            .expect("write the stream output");

        let probe = terminal.clone();
        let shown = run_attach_against(
            stream,
            terminal_input,
            terminal,
            Some(dialog_modal()),
            async move {
                pohunek_test_support::wait::wait_until("the terminal to be full", || async {
                    probe.is_full().then_some(())
                })
                .await;
                assert_eq!(probe.taken(), &CHUNK[..TAKEN_BYTES]);
                typed
                    .write_all(&[MENU_SHORTCUT_BYTE])
                    .await
                    .expect("type the menu shortcut");
                // The second byte fits the one-byte input pipe only once the
                // loop read the shortcut, with the chunk still half written.
                typed.write_all(b"j").await.expect("type a dialog key");
                settle().await;
                probe.open_fully();
                pohunek_test_support::wait::wait_until("the dialog frame", || async {
                    (probe.taken().len() > CHUNK.len()).then(|| probe.taken())
                })
                .await
            },
        )
        .await;

        assert!(
            shown.starts_with(CHUNK),
            "the dialog landed inside the chunk: {:?}",
            String::from_utf8_lossy(&shown[..CHUNK.len()])
        );
    }

    #[tokio::test]
    async fn an_open_dialog_waits_while_the_terminal_holds_a_full_queue() {
        const FLOOD_BYTES: usize = 256 * 1024;
        let (stream, daemon_end) = tokio::io::duplex(STREAM_BUFFER_BYTES);
        let (_daemon_input, mut daemon_output) = tokio::io::split(daemon_end);
        let (mut typed, terminal_input) = tokio::io::duplex(1);
        let terminal = GatedTerminal::with_room(0);
        let flood = tokio::spawn(async move {
            let _ = daemon_output.write_all(&vec![b'y'; FLOOD_BYTES]).await;
        });

        let probe = terminal.clone();
        let dialog_input_waits = run_attach_against(
            stream,
            terminal_input,
            terminal,
            Some(dialog_modal()),
            async move {
                pohunek_test_support::wait::wait_until("the terminal to be full", || async {
                    probe.is_full().then_some(())
                })
                .await;
                // The stream is no longer read once the queue holds its bound.
                settle().await;
                typed
                    .write_all(&[MENU_SHORTCUT_BYTE])
                    .await
                    .expect("type the menu shortcut");
                // Each key of an open dialog queues a frame, so they wait.
                let keys = async {
                    for _ in 0..4 {
                        typed.write_all(b"j").await.expect("type a dialog key");
                    }
                };
                tokio::select! {
                    () = keys => false,
                    () = settle() => true,
                }
            },
        )
        .await;

        assert!(
            dialog_input_waits,
            "the dialog keys were read while the queue was full"
        );
        flood.abort();
    }

    #[tokio::test]
    async fn a_detach_whose_stream_cannot_take_the_typed_input_still_detaches() {
        let end = attach_until_detached(UnwritableStream, None).await;

        assert!(matches!(end, Ok(AttachStreamEnd::Detached)), "{end:?}");
    }

    #[tokio::test]
    async fn a_detach_whose_stream_output_ends_before_the_typed_input_is_written_still_detaches() {
        let (stream, daemon_end) = tokio::io::duplex(STREAM_BUFFER_BYTES);
        let daemon = end_output_after_the_first_input_byte(daemon_end);

        let end = attach_until_detached(stream, None).await;

        assert!(matches!(end, Ok(AttachStreamEnd::Detached)), "{end:?}");
        let _daemon_end = guard("the stream test daemon ends its output", daemon)
            .await
            .expect("stream test daemon");
    }

    /// Typed stream failure the test daemon reports in its detach reply.
    fn stream_failure() -> protocol::ProtocolError {
        protocol::ProtocolError::new(
            protocol::ErrorClass::Transport,
            "worker_stream_failed",
            "worker data payload exceeded the frame limit",
            None,
        )
    }

    #[tokio::test]
    async fn a_detach_whose_stream_failed_and_cannot_take_the_typed_input_reports_the_failure() {
        let failure = stream_failure();

        let end = attach_until_detached(UnwritableStream, Some(failure.clone())).await;

        assert!(
            matches!(&end, Err(CliError::Protocol(error)) if error == &failure),
            "{end:?}"
        );
    }

    #[tokio::test]
    async fn a_detach_whose_stream_failed_before_the_typed_input_is_written_reports_the_failure() {
        let failure = stream_failure();
        let (stream, daemon_end) = tokio::io::duplex(STREAM_BUFFER_BYTES);
        let daemon = end_output_after_the_first_input_byte(daemon_end);

        let end = attach_until_detached(stream, Some(failure.clone())).await;

        assert!(
            matches!(&end, Err(CliError::Protocol(error)) if error == &failure),
            "{end:?}"
        );
        let _daemon_end = guard("the stream test daemon ends its output", daemon)
            .await
            .expect("stream test daemon");
    }

    #[tokio::test]
    async fn csi_u_escape_closes_open_menu_without_leaking_text() {
        let (client, _server, paths, _socket) = connect_stdin_test_client().await;
        let mut state = StdinTestState::new(client, paths, true);
        state.menu.state = Some(MenuState::open_root());
        let mut stdout = Vec::new();

        let end = handle_stdin_input(b"\x1b[27u", state.context(&mut stdout))
            .await
            .expect("handle CSI-u Escape");

        assert_eq!(end, None);
        assert_eq!(state.menu.state, Some(MenuState::Closed));
        assert!(state.stream_input.bytes.is_empty());
    }

    #[test]
    fn csi_u_escape_cancels_rename_without_appending_report_text() {
        let mut decoder = ShortcutDecoder::new();
        let mut state = MenuState::RenameInput {
            buffer: "kept".to_owned(),
        };

        let escape = decoder.push(b"\x1b[27u", MenuInputMode::Open);
        let effects = handle_menu_input_chunk(&mut state, &escape.bytes);

        assert_eq!(state, MenuState::open_root());
        assert!(effects.is_empty());
    }

    #[test]
    fn csi_u_enter_and_backspace_are_canonical_menu_keys() {
        let mut decoder = ShortcutDecoder::new();
        let mut state = MenuState::RenameInput {
            buffer: "ab".to_owned(),
        };

        let backspace = decoder.push(b"\x1b[127u", MenuInputMode::Open);
        let backspace_effects = handle_menu_input_chunk(&mut state, &backspace.bytes);
        assert_eq!(
            state,
            MenuState::RenameInput {
                buffer: "a".to_owned()
            }
        );
        assert!(backspace_effects.is_empty());

        let enter = decoder.push(b"\x1b[13u", MenuInputMode::Open);
        let enter_effects = handle_menu_input_chunk(&mut state, &enter.bytes);
        assert_eq!(
            state,
            MenuState::Busy {
                label: "Renaming session".to_owned()
            }
        );
        assert_eq!(enter_effects, vec![MenuEffect::RunRename("a".to_owned())]);
    }

    fn status_test_paths(socket: PathBuf) -> Paths {
        let root = socket
            .parent()
            .expect("test socket has a parent")
            .to_path_buf();
        Paths {
            runtime_dir: root.clone(),
            socket,
            data_dir: root.join("data"),
            log_dir: root.join("logs"),
            cache_dir: root.join("cache"),
            config_home: root.join("config-home"),
            config_dir: root.join("config"),
            origin_source: pohunek_client::OriginSource::Omitted,
        }
    }

    fn spawn_status_test_daemon(connection_count: usize) -> StatusTestDaemon {
        let (env, socket) = test_socket();
        let listener = UnixListener::bind(&socket).expect("bind status test daemon");
        let (controls_tx, controls) = mpsc::unbounded_channel();
        let active = Arc::new(AtomicUsize::new(0));
        let task_active = Arc::clone(&active);
        let task = tokio::spawn(async move {
            // Every status task opens a subscription and an inspect connection.
            let accepts = connection_count * 2;
            let mut connections = Vec::with_capacity(accepts);
            for _ in 0..accepts {
                let (stream, _) = listener.accept().await.expect("accept status client");
                let tx = controls_tx.clone();
                let active = Arc::clone(&task_active);
                connections.push(tokio::spawn(async move {
                    handle_status_test_connection(stream, tx, active).await;
                }));
            }
            drop(controls_tx);
            for connection in connections {
                connection.await.expect("status connection task");
            }
        });

        StatusTestDaemon {
            paths: status_test_paths(socket),
            controls,
            active,
            task,
            _env: env,
        }
    }

    /// A private test root and a socket path inside it that fits the `sun_path`
    /// limit; the root is removed with its socket when the value drops.
    fn test_socket() -> (TestEnv, PathBuf) {
        let env = TestEnv::new().expect("create the hermetic test environment");
        let path = env
            .socket_path("status.sock")
            .expect("socket path fits the sun_path limit");
        (env, path)
    }

    async fn handle_status_test_connection(
        stream: UnixStream,
        controls: mpsc::UnboundedSender<StatusConnectionControl>,
        active: Arc<AtomicUsize>,
    ) {
        let mut stream = BufReader::new(stream);
        // A status task shut down right after it connected sends nothing.
        let mut first_line = String::new();
        if stream.read_line(&mut first_line).await.unwrap_or(0) == 0 {
            return;
        }
        let first: Request = serde_json::from_str(&first_line).expect("decode status request");
        if first.method() == method::SESSION_INSPECT {
            // The inspect connection answers until the status task closes it;
            // a task shut down mid-request closes it before the answer.
            let mut request = first;
            loop {
                let line = serde_json::to_string(
                    &Response::ok(
                        request.version_range().maximum(),
                        request.id().to_owned(),
                        json!({
                            "id": "s-42",
                            "name": "test",
                            "agent": "claude",
                            "state": "running",
                            "activity": "idle"
                        }),
                    )
                    .expect("valid status response"),
                )
                .expect("serialize status response");
                if stream
                    .get_mut()
                    .write_all(format!("{line}\n").as_bytes())
                    .await
                    .is_err()
                {
                    return;
                }
                let mut line = String::new();
                if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
                    return;
                }
                request = serde_json::from_str(&line).expect("decode status request");
            }
        }
        let subscribe = first;
        write_status_test_response(&mut stream, &subscribe, json!({"subscribed": true})).await;

        let (release_event, release_rx) = oneshot::channel();
        let (closed_tx, closed) = oneshot::channel();
        active.fetch_add(1, Ordering::SeqCst);
        controls
            .send(StatusConnectionControl {
                release_event,
                closed,
            })
            .expect("send status connection control");

        let mut eof = String::new();
        tokio::select! {
            _ = release_rx => {
                let event = serde_json::to_string(&json!({
                    "v": 1,
                    "event": event::AGENT_STATE,
                    "session_id": "s-42",
                    "activity": "working"
                }))
                .expect("serialize status event");
                let _ = stream.get_mut().write_all(event.as_bytes()).await;
                let _ = stream.get_mut().write_all(b"\n").await;
                let _ = stream.get_mut().flush().await;
                let _ = stream.read_line(&mut eof).await;
            }
            _ = stream.read_line(&mut eof) => {}
        }
        active.fetch_sub(1, Ordering::SeqCst);
        let _ = closed_tx.send(());
    }

    async fn read_status_test_request(stream: &mut BufReader<UnixStream>) -> Request {
        let mut line = String::new();
        stream
            .read_line(&mut line)
            .await
            .expect("read status request");
        serde_json::from_str(&line).expect("decode status request")
    }

    async fn write_status_test_response(
        stream: &mut BufReader<UnixStream>,
        request: &Request,
        value: serde_json::Value,
    ) {
        let line = serde_json::to_string(
            &Response::ok(
                request.version_range().maximum(),
                request.id().to_owned(),
                value,
            )
            .expect("valid status response"),
        )
        .expect("serialize status response");
        stream
            .get_mut()
            .write_all(line.as_bytes())
            .await
            .expect("write status response");
        stream
            .get_mut()
            .write_all(b"\n")
            .await
            .expect("write status response newline");
        stream
            .get_mut()
            .flush()
            .await
            .expect("flush status response");
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "test helper takes the json! literal by value to keep call sites terse"
    )]
    fn assert_request(request: &Request, method_name: &str, params: serde_json::Value) {
        assert_eq!(request.version_range(), protocol::CLIENT_PROTOCOL_VERSIONS);
        assert_eq!(request.method(), method_name, "method");
        assert_eq!(request.params(), &params, "params");
        // The id is a unique per-call SDK correlation id; assert only its
        // stable, log-greppable `sdk-<method>-` prefix.
        assert!(
            request.id().starts_with(&format!("sdk-{method_name}-")),
            "id {:?} must be prefixed by the method",
            request.id()
        );
    }

    #[test]
    fn attach_request_includes_origin_when_present() {
        let target: Target = "local/s-42".parse().expect("target");
        let request = build_attach_request(
            &target,
            Some(TerminalDimensions::new(120, 40).expect("valid dimensions")),
            Some(SessionId("s-42".to_owned())),
            Some("daemon-xyz".to_owned()),
            Some("worker-xyz".to_owned()),
            None,
            None,
            None,
            None,
        )
        .expect("request");

        assert_request(
            &request,
            method::SESSION_ATTACH,
            json!({
                "session_id": "s-42",
                "initial_dimensions": { "cols": 120, "rows": 40 },
                "origin_session_id": "s-42",
                "origin_daemon_id": "daemon-xyz",
                "origin_worker_id": "worker-xyz"
            }),
        );
    }

    #[test]
    fn self_feedback_origin_reports_stable_worker_when_present() {
        // Inside a session's PTY: report both so the daemon can pin the loop.
        assert_eq!(
            self_feedback_origin_from(
                Some("s-7".to_owned()),
                Some("daemon-1".to_owned()),
                Some("worker-1".to_owned())
            ),
            (
                Some(SessionId("s-7".to_owned())),
                Some("daemon-1".to_owned()),
                Some("worker-1".to_owned())
            )
        );
        // Not inside any session (env unset or empty): nothing to report.
        assert_eq!(
            self_feedback_origin_from(None, None, None),
            (None, None, None)
        );
        assert_eq!(
            self_feedback_origin_from(
                Some(String::new()),
                Some(String::new()),
                Some(String::new())
            ),
            (None, None, None)
        );
        // A session id without a daemon id cannot be pinned to an instance; it is
        // still forwarded, and the daemon declines to reject without a daemon id.
        assert_eq!(
            self_feedback_origin_from(Some("s-7".to_owned()), None, None),
            (Some(SessionId("s-7".to_owned())), None, None)
        );
    }

    #[test]
    fn attach_request_extracts_session_id_regardless_of_host() {
        // The attach request carries only the session id; the host selects
        // the transport and never enters the request body.
        let remote: Target = "host-b/s-42".parse().expect("target");
        let request = build_attach_request(&remote, None, None, None, None, None, None, None, None)
            .expect("request");

        assert_request(
            &request,
            method::SESSION_ATTACH,
            json!({
                "session_id": "s-42"
            }),
        );
    }

    #[test]
    fn resize_request_extracts_session_id_regardless_of_host() {
        let remote: Target = "host-b/s-42".parse().expect("target");
        let request = build_resize_request(&remote, 120, 40, None).expect("request");

        assert_request(
            &request,
            method::SESSION_RESIZE,
            json!({
                "session_id": "s-42",
                "cols": 120,
                "rows": 40
            }),
        );
    }

    #[test]
    fn resize_after_signal_registration_only_applies_changed_dimensions() {
        let initial = TerminalDimensions::new(120, 40).expect("initial dimensions");
        let changed = TerminalDimensions::new(100, 30).expect("changed dimensions");

        assert_eq!(
            resize_after_signal_registration(Some(initial), Some(initial)),
            None
        );
        assert_eq!(
            resize_after_signal_registration(Some(initial), Some(changed)),
            Some(changed)
        );
        assert_eq!(
            resize_after_signal_registration(None, Some(changed)),
            Some(changed)
        );
        assert_eq!(resize_after_signal_registration(Some(initial), None), None);
    }

    #[test]
    fn attach_config_reads_reconnect_values() {
        let guard = pohunek_test_support::tempdir().expect("create config dir");
        let root = guard.path().to_path_buf();
        std::fs::write(
            root.join(ATTACH_CONF_FILE),
            "attach_reconnect_seconds=12\n\
             attach_reconnect_interval_seconds=0.75\n\
             attach_reconnect_max_attempts=7\n",
        )
        .expect("write config");

        let config = AttachConfig::load_from_config_dir(&root).expect("load config");

        assert_eq!(config.reconnect.window, std::time::Duration::from_secs(12));
        assert_eq!(
            config.reconnect.interval,
            std::time::Duration::from_millis(750)
        );
        assert_eq!(config.reconnect.max_attempts, 7);
    }

    #[test]
    fn installed_attach_conf_template_parses_to_the_defaults() {
        let guard = pohunek_test_support::tempdir().expect("create config dir");
        let root = guard.path().to_path_buf();
        let uncommented = crate::commands::setup::ATTACH_CONF
            .lines()
            .map(|line| {
                line.strip_prefix('#')
                    .filter(|rest| rest.contains('='))
                    .unwrap_or(line)
            })
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(root.join(ATTACH_CONF_FILE), uncommented).expect("write config");

        let config = AttachConfig::load_from_config_dir(&root).expect("load config");

        assert_eq!(config, AttachConfig::defaults());
    }

    #[test]
    fn attach_config_rejects_zero_reconnect_attempts() {
        let guard = pohunek_test_support::tempdir().expect("create config dir");
        let root = guard.path().to_path_buf();
        std::fs::write(
            root.join(ATTACH_CONF_FILE),
            "attach_reconnect_max_attempts=0\n",
        )
        .expect("write config");

        let err = AttachConfig::load_from_config_dir(&root)
            .expect_err("zero reconnect attempts must fail configuration validation");

        assert!(
            err.to_string().contains("must be greater than zero"),
            "err: {err}"
        );
    }

    #[test]
    fn attach_config_reads_liveness_values() {
        let guard = pohunek_test_support::tempdir().expect("create config dir");
        let root = guard.path().to_path_buf();
        std::fs::write(
            root.join(ATTACH_CONF_FILE),
            "attach_liveness_timeout_seconds=6\n\
             attach_liveness_interval_seconds=2\n",
        )
        .expect("write config");

        let config = AttachConfig::load_from_config_dir(&root).expect("load config");

        assert_eq!(config.liveness.interval, Duration::from_secs(2));
        assert_eq!(config.liveness.timeout, Duration::from_secs(6));
    }

    #[test]
    fn attach_config_rejects_a_liveness_timeout_under_two_intervals() {
        let guard = pohunek_test_support::tempdir().expect("create config dir");
        let root = guard.path().to_path_buf();
        std::fs::write(
            root.join(ATTACH_CONF_FILE),
            "attach_liveness_interval_seconds=10\n\
             attach_liveness_timeout_seconds=15\n",
        )
        .expect("write config");

        let err = AttachConfig::load_from_config_dir(&root)
            .expect_err("a timeout under two intervals must fail validation");

        assert!(
            err.to_string()
                .contains("must be at least twice attach_liveness_interval_seconds"),
            "err: {err}"
        );
    }

    #[test]
    fn attach_config_accepts_a_disabled_or_unset_liveness_interval() {
        let guard = pohunek_test_support::tempdir().expect("create config dir");
        let root = guard.path().to_path_buf();
        // A zero timeout turns the detection off, so the interval is unused and
        // may stay at zero; a zero interval with a set timeout is refused.
        std::fs::write(
            root.join(ATTACH_CONF_FILE),
            "attach_liveness_interval_seconds=0\nattach_liveness_timeout_seconds=0\n",
        )
        .expect("write config");
        let disabled = AttachConfig::load_from_config_dir(&root).expect("load disabled config");
        assert!(!disabled.liveness.is_enabled());

        std::fs::write(
            root.join(ATTACH_CONF_FILE),
            "attach_liveness_interval_seconds=0\nattach_liveness_timeout_seconds=30\n",
        )
        .expect("write config");
        let err = AttachConfig::load_from_config_dir(&root)
            .expect_err("a zero interval with a set timeout must fail validation");
        assert!(
            err.to_string()
                .contains("attach_liveness_interval_seconds must be greater than zero"),
            "err: {err}"
        );
    }

    #[test]
    fn attach_liveness_probe_count_fills_the_timeout() {
        let liveness = |interval, timeout| AttachLivenessConfig {
            interval: Duration::from_secs(interval),
            timeout: Duration::from_secs(timeout),
        };

        assert_eq!(AttachLivenessConfig::default().probe_count(), 2);
        assert_eq!(liveness(1, 3).probe_count(), 2);
        assert_eq!(liveness(10, 20).probe_count(), 1);
        assert_eq!(liveness(5, 60).probe_count(), 11);
        assert_eq!(liveness(1, 128).probe_count(), MAX_KEEPALIVE_PROBES);
    }

    #[test]
    fn attach_liveness_recovery_bound_is_the_timeout_or_the_window() {
        let liveness = |interval, timeout| AttachLivenessConfig {
            interval: Duration::from_secs(interval),
            timeout: Duration::from_secs(timeout),
        };
        let window = Duration::from_secs(60);

        // With the detection on, the timeout bounds a healthy stream.
        assert_eq!(
            liveness(1, 3).recovery_bound(window),
            Duration::from_secs(3)
        );
        // With it off there is no timeout to measure against.
        assert_eq!(liveness(0, 0).recovery_bound(window), window);
    }

    /// Attach settings of the reset-cap tests.
    ///
    /// The production defaults keep every budget wide enough that nothing here
    /// races the host, and they make the default liveness timeout the recovery
    /// bound the tests compare against.
    fn cap_test_config(max_attempts: usize) -> AttachConfig {
        AttachConfig {
            reconnect: AttachReconnectConfig {
                window: DEFAULT_ATTACH_RECONNECT_WINDOW,
                interval: DEFAULT_ATTACH_RECONNECT_INTERVAL,
                max_attempts,
            },
            liveness: AttachLivenessConfig::default(),
            program_status: false,
        }
    }

    #[test]
    fn reset_reconnect_budget_caps_consecutive_short_streams() {
        let config = cap_test_config(1);
        let mut budget_resets = 0;
        let mut reconnect = AttachReconnectBudget::default();

        // Short-lived streams spend one reset each, and every one of them starts
        // a fresh budget, so the attempt cap never sees the spent attempt.
        for spent in 1..=MAX_RECONNECT_BUDGET_RESETS {
            reset_reconnect_budget(
                Duration::from_millis(10),
                &config,
                &mut budget_resets,
                &mut reconnect,
            );
            assert_eq!(budget_resets, spent);
            assert!(matches!(
                reconnect.next(&config.reconnect, time::Instant::now()),
                AttachReconnectPermit::Retry { attempt: 1, .. }
            ));
        }

        // A further short-lived stream leaves the count alone: the budget it was
        // handed stays spent, which is what ends a repaint-then-die path.
        let mut spent = AttachReconnectBudget::default();
        assert!(matches!(
            spent.next(&config.reconnect, time::Instant::now()),
            AttachReconnectPermit::Retry { attempt: 1, .. }
        ));
        let mut reconnect = spent;
        reset_reconnect_budget(
            Duration::from_millis(10),
            &config,
            &mut budget_resets,
            &mut reconnect,
        );
        assert_eq!(budget_resets, MAX_RECONNECT_BUDGET_RESETS);
        assert!(matches!(
            reconnect.next(&config.reconnect, time::Instant::now()),
            AttachReconnectPermit::AttemptsExhausted
        ));
    }

    #[test]
    fn reset_reconnect_budget_clears_the_cap_after_a_long_stream() {
        let config = cap_test_config(1);
        let mut budget_resets = 0;
        let mut reconnect = AttachReconnectBudget::default();
        for _ in 0..MAX_RECONNECT_BUDGET_RESETS {
            reset_reconnect_budget(
                Duration::from_millis(10),
                &config,
                &mut budget_resets,
                &mut reconnect,
            );
        }
        assert_eq!(budget_resets, MAX_RECONNECT_BUDGET_RESETS);

        // A stream that outlived the recovery bound clears the count, and the
        // attempt it spends starts a budget that grants again.
        reset_reconnect_budget(
            DEFAULT_ATTACH_LIVENESS_TIMEOUT,
            &config,
            &mut budget_resets,
            &mut reconnect,
        );
        assert_eq!(budget_resets, 1);
        assert!(matches!(
            reconnect.next(&config.reconnect, time::Instant::now()),
            AttachReconnectPermit::Retry { attempt: 1, .. }
        ));

        // One millisecond short of the bound is still a short-lived stream.
        let just_short = DEFAULT_ATTACH_LIVENESS_TIMEOUT
            .checked_sub(Duration::from_millis(1))
            .expect("the default timeout is longer than a millisecond");
        assert_eq!(
            config.liveness.recovery_bound(config.reconnect.window),
            DEFAULT_ATTACH_LIVENESS_TIMEOUT
        );
        reset_reconnect_budget(just_short, &config, &mut budget_resets, &mut reconnect);
        assert_eq!(budget_resets, 2);
    }

    #[test]
    fn attach_config_rejects_liveness_values_the_kernel_cannot_take() {
        let guard = pohunek_test_support::tempdir().expect("create config dir");
        let root = guard.path().to_path_buf();
        // A fractional value would be truncated before it reaches the kernel:
        // an idle time of 0.5 s sets TCP_KEEPIDLE=0, which Linux refuses.
        std::fs::write(
            root.join(ATTACH_CONF_FILE),
            "attach_liveness_interval_seconds=0.5\nattach_liveness_timeout_seconds=30\n",
        )
        .expect("write config");
        let err = AttachConfig::load_from_config_dir(&root)
            .expect_err("a fractional interval must fail validation");
        assert!(
            err.to_string()
                .contains("attach_liveness_interval_seconds must be a whole number of seconds"),
            "err: {err}"
        );

        // The kernel's range is 1..=32767 whole seconds.
        std::fs::write(
            root.join(ATTACH_CONF_FILE),
            "attach_liveness_interval_seconds=10\nattach_liveness_timeout_seconds=40000\n",
        )
        .expect("write config");
        let err = AttachConfig::load_from_config_dir(&root)
            .expect_err("a timeout above the kernel range must fail validation");
        assert!(
            err.to_string()
                .contains("attach_liveness_timeout_seconds must not ask for more than 32767"),
            "err: {err}"
        );

        // One keepalive setup carries at most 127 probes; asking for more is
        // refused instead of silently shortening the bound.
        std::fs::write(
            root.join(ATTACH_CONF_FILE),
            "attach_liveness_interval_seconds=1\nattach_liveness_timeout_seconds=1000\n",
        )
        .expect("write config");
        let err = AttachConfig::load_from_config_dir(&root)
            .expect_err("a probe count above the kernel ceiling must fail validation");
        assert!(
            err.to_string()
                .contains("for more than 127 keepalive probes"),
            "err: {err}"
        );
    }

    #[test]
    fn attach_reconnect_budget_keeps_one_deadline_and_caps_attempts() {
        let config = AttachReconnectConfig {
            window: Duration::from_secs(20),
            interval: Duration::from_millis(500),
            max_attempts: 3,
        };
        let now = time::Instant::now();
        let mut budget = AttachReconnectBudget::default();

        let first = budget.next(&config, now);
        let deadline = match first {
            AttachReconnectPermit::Retry {
                deadline,
                attempt: 1,
            } => deadline,
            other => panic!("expected first retry permit, got {other:?}"),
        };
        assert_eq!(
            budget.next(&config, now + Duration::from_secs(1)),
            AttachReconnectPermit::Retry {
                deadline,
                attempt: 2
            }
        );
        assert_eq!(
            budget.next(&config, now + Duration::from_secs(2)),
            AttachReconnectPermit::Retry {
                deadline,
                attempt: 3
            }
        );
        assert_eq!(
            budget.next(&config, now + Duration::from_secs(3)),
            AttachReconnectPermit::AttemptsExhausted
        );
    }

    #[test]
    fn attach_reconnect_budget_expires_original_window() {
        let config = AttachReconnectConfig {
            window: Duration::from_secs(2),
            interval: Duration::from_millis(500),
            max_attempts: 10,
        };
        let now = time::Instant::now();
        let mut budget = AttachReconnectBudget::default();
        assert!(matches!(
            budget.next(&config, now),
            AttachReconnectPermit::Retry { attempt: 1, .. }
        ));

        assert_eq!(
            budget.next(&config, now + config.window),
            AttachReconnectPermit::WindowExpired
        );
    }

    #[test]
    fn attach_reconnect_delay_backs_off_and_stays_within_window() {
        let interval = Duration::from_millis(500);

        assert_eq!(
            reconnect_attempt_delay(interval, 1, Duration::from_secs(20)),
            Duration::from_millis(500)
        );
        assert_eq!(
            reconnect_attempt_delay(interval, 3, Duration::from_secs(20)),
            Duration::from_millis(1_500)
        );
        assert_eq!(
            reconnect_attempt_delay(interval, 3, Duration::from_millis(800)),
            Duration::from_millis(800)
        );
    }

    #[test]
    fn attach_reconnect_decision_from_probe_state() {
        assert_eq!(
            reconnect_decision_from_state(protocol::SessionState::Running),
            AttachReconnectDecision::Reattach
        );
        assert_eq!(
            reconnect_decision_from_state(protocol::SessionState::Starting),
            AttachReconnectDecision::Retry
        );
        assert_eq!(
            reconnect_decision_from_state(protocol::SessionState::Done),
            AttachReconnectDecision::Finish
        );
        let local = |code: &str| {
            CliError::Protocol(protocol::ProtocolError::new(
                protocol::ErrorClass::Runtime,
                code,
                format!("test {code}"),
                None,
            ))
        };
        let remote = |code: &str| {
            CliError::Client(pohunek_client::ClientError::RemoteProtocol {
                host: "peer".to_owned(),
                source: protocol::ProtocolError::new(
                    protocol::ErrorClass::Runtime,
                    code,
                    format!("test {code}"),
                    None,
                ),
            })
        };
        for make in [local, remote] {
            assert_eq!(
                reconnect_decision_from_error(&make("session_not_running")),
                AttachReconnectDecision::Retry
            );
            assert_eq!(
                reconnect_decision_from_error(&make("session_not_found")),
                AttachReconnectDecision::Finish
            );
            assert_eq!(
                reconnect_decision_from_error(&make("daemon_shutting_down")),
                AttachReconnectDecision::Retry
            );
            assert!(is_session_ended_refusal(&make("session_not_found")));
            assert!(is_session_ended_refusal(&make("session_not_running")));
            assert!(!is_session_ended_refusal(&make("daemon_shutting_down")));
        }
        assert_eq!(
            reconnect_decision_from_error(&local("daemon_shutting_down")),
            AttachReconnectDecision::Retry
        );
    }

    #[test]
    fn detach_stream_error_is_typed_and_not_reconnectable() {
        let source = protocol::ProtocolError::new(
            protocol::ErrorClass::Transport,
            "worker_stream_failed",
            "worker data payload exceeded the frame limit",
            None,
        );
        let err = stream_error_from_detach(SessionDetachResult {
            detached: false,
            error: Some(source.clone()),
        })
        .expect("stream failure must surface");

        assert!(matches!(
            &err,
            CliError::Protocol(protocol_error) if protocol_error == &source
        ));
        assert_eq!(
            reconnect_decision_from_error(&err),
            AttachReconnectDecision::Fail
        );
    }

    #[tokio::test]
    async fn status_shutdown_returns_subscription_connections_to_baseline() {
        const ATTEMPTS: usize = 3;
        let mut daemon = spawn_status_test_daemon(ATTEMPTS);

        for _ in 0..ATTEMPTS {
            let updates = spawn_status_updates(
                PinnedHost::local(),
                daemon.paths.clone(),
                "s-42".to_owned(),
                AttachStatusSnapshot::unknown("local", "s-42"),
            );
            let control = time::timeout(Duration::from_secs(2), daemon.controls.recv())
                .await
                .expect("status subscription established promptly")
                .expect("status daemon control remains open");
            assert_eq!(daemon.active.load(Ordering::SeqCst), 1);

            updates.shutdown().await;
            time::timeout(Duration::from_secs(2), control.closed)
                .await
                .expect("status connection closes after shutdown")
                .expect("status connection reports close");
            assert_eq!(daemon.active.load(Ordering::SeqCst), 0);
        }

        time::timeout(Duration::from_secs(2), &mut daemon.task)
            .await
            .expect("status daemon exits after all attempts")
            .expect("status daemon task succeeds");
    }

    #[tokio::test]
    async fn dropping_status_receiver_terminates_subscription_task() {
        let mut daemon = spawn_status_test_daemon(1);
        let updates = spawn_status_updates(
            PinnedHost::local(),
            daemon.paths.clone(),
            "s-42".to_owned(),
            AttachStatusSnapshot::unknown("local", "s-42"),
        );
        let control = time::timeout(Duration::from_secs(2), daemon.controls.recv())
            .await
            .expect("status subscription established promptly")
            .expect("status daemon control remains open");
        let StatusUpdates {
            receiver,
            cancel,
            task,
        } = updates;
        drop(receiver);
        control
            .release_event
            .send(())
            .expect("release status event");

        time::timeout(Duration::from_secs(2), task)
            .await
            .expect("dropped receiver terminates status task")
            .expect("status task exits normally");
        drop(cancel);
        time::timeout(Duration::from_secs(2), control.closed)
            .await
            .expect("status connection closes after receiver drop")
            .expect("status connection reports close");
        assert_eq!(daemon.active.load(Ordering::SeqCst), 0);
        time::timeout(Duration::from_secs(2), &mut daemon.task)
            .await
            .expect("status daemon exits")
            .expect("status daemon task succeeds");
    }

    #[test]
    fn attach_dialog_header_lists_session_identity_then_live_state() {
        let mut snapshot = AttachStatusSnapshot::unknown("local", "s-42");
        snapshot.update_from_session_value(&json!({
            "id": "s-42",
            "name": "review branch",
            "agent": "claude",
            "state": "running",
            "activity": "blocked",
            "project_id": "p-abc123",
            "project_label": "ui",
            "branch": "feature/menu"
        }));

        assert_eq!(
            render_dialog_header(&snapshot),
            vec![
                "session: review branch (s-42)",
                "host: local",
                "project: ui",
                "branch: feature/menu",
                "agent: claude  state: running  activity: blocked",
            ]
        );
    }

    #[test]
    fn attach_dialog_header_omits_branch_for_sessions_without_one() {
        let mut snapshot = AttachStatusSnapshot::unknown("local", "s-37");
        snapshot.update_from_session_value(&json!({
            "id": "s-37",
            "agent": "codex",
            "state": "running",
            "activity": "idle",
            "project_id": "p-8d0114ca"
        }));

        let header = render_dialog_header(&snapshot);

        assert!(header.iter().all(|row| !row.starts_with("branch:")));
        assert_eq!(header[0], "session: s-37");
        assert_eq!(header[2], "project: p-8d0114ca");
    }

    #[test]
    fn attach_menu_open_state_swallows_mouse_reports() {
        let mut state = MenuState::open_root();

        let effects = handle_menu_input_chunk(&mut state, b"\x1b[<64;7;2M");

        assert_eq!(state, MenuState::Root { selected: 0 });
        assert!(effects.is_empty());
    }

    #[test]
    fn attach_menu_open_state_routes_keyboard_to_effects() {
        let mut state = MenuState::open_root();

        let effects = handle_menu_input_chunk(&mut state, b"d");

        assert_eq!(state, MenuState::Closed);
        assert_eq!(effects, vec![MenuEffect::RunDetach, MenuEffect::Close]);
    }

    fn placeholder_menu_task(generation: u64, action: MenuTaskAction) -> MenuTask {
        MenuTask {
            generation,
            action,
            handle: tokio::spawn(async { Ok(MenuOutcome::Killed) }),
        }
    }

    #[test]
    fn attach_menu_open_state_routes_remove_hotkey_through_confirmation() {
        let mut state = MenuState::open_root();

        let effects = handle_menu_input_chunk(&mut state, b"t");
        assert_eq!(state, MenuState::ConfirmRemove);
        assert!(effects.is_empty());

        let effects = handle_menu_input_chunk(&mut state, b"y");
        assert_eq!(effects, vec![MenuEffect::RunRemove]);
    }

    #[test]
    fn batched_input_cannot_confirm_a_destructive_action() {
        for (keys, confirm) in [
            (b"ty".as_slice(), MenuState::ConfirmRemove),
            (b"ky", MenuState::ConfirmKill),
        ] {
            let mut state = MenuState::open_root();

            let effects = handle_menu_input_chunk(&mut state, keys);

            assert_eq!(state, confirm);
            assert!(effects.is_empty(), "{keys:?}");
        }
    }

    /// A terminal shorter than the menu rows sends no resume point on the next
    /// attach; a taller or non-tty one keeps it. (#2536 R21)
    #[test]
    fn a_small_terminal_drops_the_resume_point() {
        assert!(!resume_allowed_for_terminal(Some(MIN_ROWS_FOR_MENU - 1)));
        assert!(resume_allowed_for_terminal(Some(MIN_ROWS_FOR_MENU)));
        assert!(resume_allowed_for_terminal(Some(40)));
        assert!(
            resume_allowed_for_terminal(None),
            "a non-tty keeps the resume"
        );
    }

    /// Only a framed stream that ended as a plain close with a resume point
    /// keeps the terminal across the reconnect; every other combination
    /// restores the modes as today. (#2536 R19, review finding 2)
    #[test]
    fn only_a_resumable_framed_close_keeps_the_terminal() {
        assert!(keeps_terminal_across_reconnect(true, true, true));
        assert!(!keeps_terminal_across_reconnect(true, true, false));
        assert!(!keeps_terminal_across_reconnect(true, false, true));
        assert!(!keeps_terminal_across_reconnect(false, true, true));
    }

    /// A reattach whose outcome is a snapshot resets the terminal modes before
    /// the repaint, so the repaint lands on a clean terminal: the cleanup
    /// bytes precede the repaint payload. (#2536 R20)
    #[tokio::test]
    async fn a_resume_that_falls_back_resets_modes_before_the_repaint() {
        let (stream, mut daemon_end) = tokio::io::duplex(STREAM_BUFFER_BYTES);
        let (_typed, terminal_input) = tokio::io::duplex(1);
        let terminal = GatedTerminal::with_room(1024 * 1024);
        let probe = terminal.clone();
        run_attach_against_framed(
            stream,
            terminal_input,
            terminal,
            None,
            true,
            true,
            async move {
                daemon_end
                    .write_all(&runtime_frame())
                    .await
                    .expect("send runtime frame");
                let snapshot = snapshot_frame(100, None, b"\x1b[2J\x1b[HREPAINT");
                daemon_end
                    .write_all(&snapshot)
                    .await
                    .expect("send snapshot frame");
                pohunek_test_support::wait::wait_until(
                    "the repaint arrives behind the mode reset",
                    || async {
                        let out = probe.taken();
                        let reset = out
                            .windows(ATTACH_TERMINAL_MODE_CLEANUP.len())
                            .position(|window| window == ATTACH_TERMINAL_MODE_CLEANUP);
                        reset.and_then(|at| {
                            out[at + ATTACH_TERMINAL_MODE_CLEANUP.len()..]
                                .windows(b"REPAINT".len())
                                .any(|window| window == b"REPAINT")
                                .then_some(())
                        })
                    },
                )
                .await;
            },
        )
        .await;
    }

    /// A repaint split over several frames and reads gets one mode reset in
    /// front of its first frame: a later reset would switch off the modes the
    /// first frames set. (#2715)
    #[tokio::test]
    async fn a_fragmented_repaint_resets_the_kept_modes_once() {
        let (stream, mut daemon_end) = tokio::io::duplex(STREAM_BUFFER_BYTES);
        let (_typed, terminal_input) = tokio::io::duplex(1);
        let terminal = GatedTerminal::with_room(1024 * 1024);
        let probe = terminal.clone();
        run_attach_against_framed(
            stream,
            terminal_input,
            terminal,
            None,
            true,
            true,
            async move {
                daemon_end
                    .write_all(&runtime_frame())
                    .await
                    .expect("send runtime frame");
                for (offset, payload) in [(0_u64, b"FIRST-HALF"), (10, b"SECOND-HLF")] {
                    let fragment = protocol::AttachRepaintFragment {
                        offset,
                        total_bytes: 20,
                    };
                    daemon_end
                        .write_all(&snapshot_frame(100, Some(fragment), payload))
                        .await
                        .expect("send snapshot fragment");
                    pohunek_test_support::wait::wait_until("the fragment arrives", || async {
                        probe
                            .taken()
                            .windows(payload.len())
                            .any(|window| window == payload)
                            .then_some(())
                    })
                    .await;
                }
                let out = probe.taken();
                let resets = out
                    .windows(ATTACH_TERMINAL_MODE_CLEANUP.len())
                    .filter(|window| *window == ATTACH_TERMINAL_MODE_CLEANUP)
                    .count();
                assert_eq!(resets, 1, "one reset: {}", String::from_utf8_lossy(&out));
            },
        )
        .await;
    }

    /// A repaint cut inside its fragments, then a `Gap` and a new repaint (the
    /// subscriber overflow of the worker), resets the modes again before the
    /// new repaint. (#2715)
    #[tokio::test]
    async fn a_gap_after_a_cut_repaint_rearms_the_mode_reset() {
        let (stream, mut daemon_end) = tokio::io::duplex(STREAM_BUFFER_BYTES);
        let (_typed, terminal_input) = tokio::io::duplex(1);
        let terminal = GatedTerminal::with_room(1024 * 1024);
        let probe = terminal.clone();
        run_attach_against_framed(
            stream,
            terminal_input,
            terminal,
            None,
            true,
            true,
            async move {
                daemon_end
                    .write_all(&runtime_frame())
                    .await
                    .expect("send runtime frame");
                let cut = protocol::AttachRepaintFragment {
                    offset: 0,
                    total_bytes: 20,
                };
                let gap =
                    protocol::AttachStreamFrame::metadata(protocol::AttachStreamFrameKind::Gap {
                        missing_start: protocol::OutputOffset::new(10),
                        missing_end: protocol::OutputOffset::new(100),
                        watermark: protocol::OutputOffset::new(100),
                    })
                    .expect("gap frame")
                    .encode()
                    .expect("encode gap frame");
                let frames = [
                    (
                        snapshot_frame(100, Some(cut), b"CUT-REPAINT"),
                        &b"CUT-REPAINT"[..],
                    ),
                    (gap, &b""[..]),
                    (
                        snapshot_frame(100, None, b"NEW-REPAINT"),
                        &b"NEW-REPAINT"[..],
                    ),
                ];
                for (frame, marker) in frames {
                    daemon_end.write_all(&frame).await.expect("send frame");
                    if marker.is_empty() {
                        continue;
                    }
                    pohunek_test_support::wait::wait_until("the repaint arrives", || async {
                        probe
                            .taken()
                            .windows(marker.len())
                            .any(|window| window == marker)
                            .then_some(())
                    })
                    .await;
                }
                let out = probe.taken();
                let resets = out
                    .windows(ATTACH_TERMINAL_MODE_CLEANUP.len())
                    .filter(|window| *window == ATTACH_TERMINAL_MODE_CLEANUP)
                    .count();
                assert_eq!(
                    resets,
                    2,
                    "one reset per repaint: {}",
                    String::from_utf8_lossy(&out)
                );
            },
        )
        .await;
    }

    /// A second complete repaint in one stream of a kept terminal gets its own
    /// mode reset. (#2715)
    #[tokio::test]
    async fn a_second_repaint_of_a_kept_terminal_resets_the_modes_again() {
        let (stream, mut daemon_end) = tokio::io::duplex(STREAM_BUFFER_BYTES);
        let (_typed, terminal_input) = tokio::io::duplex(1);
        let terminal = GatedTerminal::with_room(1024 * 1024);
        let probe = terminal.clone();
        run_attach_against_framed(
            stream,
            terminal_input,
            terminal,
            None,
            true,
            true,
            async move {
                daemon_end
                    .write_all(&runtime_frame())
                    .await
                    .expect("send runtime frame");
                for payload in [&b"FIRST-REPAINT"[..], &b"SECOND-REPNT"[..]] {
                    daemon_end
                        .write_all(&snapshot_frame(100, None, payload))
                        .await
                        .expect("send snapshot frame");
                    pohunek_test_support::wait::wait_until("the repaint arrives", || async {
                        probe
                            .taken()
                            .windows(payload.len())
                            .any(|window| window == payload)
                            .then_some(())
                    })
                    .await;
                }
                let out = probe.taken();
                let resets = out
                    .windows(ATTACH_TERMINAL_MODE_CLEANUP.len())
                    .filter(|window| *window == ATTACH_TERMINAL_MODE_CLEANUP)
                    .count();
                assert_eq!(
                    resets,
                    2,
                    "one reset per repaint: {}",
                    String::from_utf8_lossy(&out)
                );
            },
        )
        .await;
    }

    /// A repaint on a stream whose terminal was not kept does not write the
    /// mode reset before it: the reset belongs to a kept terminal only.
    /// (#2536 R20 control)
    #[tokio::test]
    async fn a_fresh_attach_repaint_does_not_reset_modes_first() {
        let (stream, mut daemon_end) = tokio::io::duplex(STREAM_BUFFER_BYTES);
        let (_typed, terminal_input) = tokio::io::duplex(1);
        let terminal = GatedTerminal::with_room(1024 * 1024);
        let probe = terminal.clone();
        run_attach_against_framed(
            stream,
            terminal_input,
            terminal,
            None,
            true,
            false,
            async move {
                daemon_end
                    .write_all(&runtime_frame())
                    .await
                    .expect("send runtime frame");
                let snapshot = snapshot_frame(100, None, b"\x1b[2J\x1b[HREPAINT");
                daemon_end
                    .write_all(&snapshot)
                    .await
                    .expect("send snapshot frame");
                pohunek_test_support::wait::wait_until("the repaint arrives", || async {
                    probe
                        .taken()
                        .windows(b"REPAINT".len())
                        .any(|window| window == b"REPAINT")
                        .then_some(())
                })
                .await;
                let out = probe.taken();
                assert!(
                    !out.windows(ATTACH_TERMINAL_MODE_CLEANUP.len())
                        .any(|window| window == ATTACH_TERMINAL_MODE_CLEANUP),
                    "a fresh attach writes no mode cleanup before its repaint: {}",
                    String::from_utf8_lossy(&out)
                );
            },
        )
        .await;
    }

    /// While the menu is open at the disconnect, replayed bytes go to the
    /// modal's pending output instead of the terminal, so closing the menu
    /// shows the exact screen. (#2536 R22)
    #[tokio::test]
    async fn a_resume_with_the_menu_open_buffers_the_replay_in_the_modal() {
        let (stream, mut daemon_end) = tokio::io::duplex(STREAM_BUFFER_BYTES);
        let (_typed, terminal_input) = tokio::io::duplex(1);
        let terminal = GatedTerminal::with_room(1024 * 1024);
        let mut modal = Some(ModalState {
            compositor: Compositor::new(80, 24),
            snapshot: AttachStatusSnapshot::unknown("local", "s-42"),
            pending_output: Vec::new(),
            active: true,
        });
        let probe = terminal.clone();
        run_attach_against_framed(
            stream,
            terminal_input,
            terminal,
            modal.take(),
            true,
            true,
            async move {
                daemon_end
                    .write_all(&runtime_frame())
                    .await
                    .expect("send runtime frame");
                let output = protocol::AttachStreamFrame::with_payload(
                    protocol::AttachStreamFrameKind::Output {
                        offset: protocol::OutputOffset::new(10),
                    },
                    b"REPLAYED-UNDER-MENU",
                )
                .expect("output frame")
                .encode()
                .expect("encode");
                daemon_end
                    .write_all(&output)
                    .await
                    .expect("send output frame");
                // The read loop shares this runtime: once it parks after the
                // frame, every applied byte is either in the modal's buffer or
                // on the tty, so a scheduler-quiescence barrier replaces a
                // wall-clock wait.
                settle().await;
                assert!(
                    !probe
                        .taken()
                        .windows(b"REPLAYED-UNDER-MENU".len())
                        .any(|window| window == b"REPLAYED-UNDER-MENU"),
                    "the open menu never receives the replayed bytes directly"
                );
            },
        )
        .await;
    }

    /// The framed decoder buffers split length prefixes, applies frames in
    /// order and fills the resume memory the next attach presents. (#2536)
    #[test]
    fn framed_decoder_buffers_and_applies_frames() {
        let identity = protocol::SessionRuntimeIdentity::new(
            "worker-resume",
            protocol::RuntimeGeneration::new(3),
        )
        .expect("runtime identity");
        let runtime =
            protocol::AttachStreamFrame::metadata(protocol::AttachStreamFrameKind::Runtime {
                runtime: identity.clone(),
            })
            .expect("runtime frame")
            .encode()
            .expect("encode runtime frame");
        let output = protocol::AttachStreamFrame::with_payload(
            protocol::AttachStreamFrameKind::Output {
                offset: protocol::OutputOffset::new(10),
            },
            b"hello",
        )
        .expect("output frame")
        .encode()
        .expect("encode output frame");
        let exit = protocol::AttachStreamFrame::metadata(protocol::AttachStreamFrameKind::Exit)
            .expect("exit frame")
            .encode()
            .expect("encode exit frame");

        let mut decoder = Some(FramedDecoder::new());
        let mut resume = FramedResume::default();
        assert!(resume.resume_point().is_none(), "nothing applied yet");

        // The length prefix may arrive split across reads.
        assert!(feed_framed_events(&runtime[..2], &mut decoder, &mut resume)
            .expect("prefix head")
            .is_empty());
        let events =
            feed_framed_events(&runtime[2..], &mut decoder, &mut resume).expect("prefix tail");
        assert_eq!(events.len(), 1);
        assert_eq!(resume.runtime.as_ref(), Some(&identity));
        assert!(resume.resume_point().is_none(), "no offset applied yet");

        let events = feed_framed_events(&output, &mut decoder, &mut resume).expect("output frame");
        assert_eq!(events.len(), 1);
        // The read loop records what it applied, exactly like this.
        let FramedEvent::Bytes {
            next: Some(next), ..
        } = events[0]
        else {
            panic!("expected applied bytes, got {:?}", events[0]);
        };
        resume.last_offset = Some(next);
        assert_eq!(resume.last_offset, Some(protocol::OutputOffset::new(15)));
        let point = resume.resume_point().expect("resume point");
        assert_eq!(point.worker_instance_id(), "worker-resume");
        assert_eq!(
            point.runtime_generation(),
            protocol::RuntimeGeneration::new(3)
        );
        assert_eq!(point.after_offset(), protocol::OutputOffset::new(15));

        let events = feed_framed_events(&exit, &mut decoder, &mut resume).expect("exit frame");
        assert_eq!(events.len(), 1);
        assert!(matches!(events[0], FramedEvent::Exit));
    }

    /// A refused redeem's JSON line can arrive split across reads; the
    /// decoder waits for its newline instead of reading the partial line as a
    /// frame length, and gives up once the line outgrows its bound. (review
    /// round 4, `refusal-line-split`)
    #[test]
    fn a_split_refusal_line_is_reported_as_the_daemon_error() {
        let refusal = protocol::Response::err(
            protocol::PROTOCOL_VERSION,
            "attach-refused",
            protocol::ProtocolError::new(
                protocol::ErrorClass::Runtime,
                "session_not_running",
                "the session is not running",
                None,
            ),
        )
        .expect("encode the refusal response");
        let mut line = serde_json::to_vec(&refusal).expect("encode the refusal line");
        // The daemon writes the response followed by a newline.
        line.push(b'\n');
        let mut decoder = Some(FramedDecoder::new());
        let mut resume = FramedResume::default();

        let (head, tail) = line.split_at(line.len() / 2);
        assert!(
            feed_framed_events(head, &mut decoder, &mut resume)
                .expect("the partial line is buffered")
                .is_empty(),
            "a partial refusal line yields no events"
        );
        let error = feed_framed_events(tail, &mut decoder, &mut resume)
            .expect_err("the completed line is the daemon's refusal");
        match error {
            CliError::Protocol(error) => assert_eq!(error.code, "session_not_running"),
            other => panic!("expected the typed refusal, got {other:?}"),
        }

        // A stream that starts with `{` and never ends its line is not a
        // refusal and must not grow without bound.
        let mut decoder = Some(FramedDecoder::new());
        let mut resume = FramedResume::default();
        let flood = vec![b'{'; MAX_REFUSAL_LINE_BYTES + 1];
        let error = feed_framed_events(&flood, &mut decoder, &mut resume)
            .expect_err("an unbounded line fails");
        assert!(
            format!("{error:?}").contains("refusal line exceeds"),
            "the bound is reported: {error:?}"
        );
    }

    fn snapshot_frame(
        watermark: u64,
        fragment: Option<protocol::AttachRepaintFragment>,
        payload: &[u8],
    ) -> Vec<u8> {
        let snapshot = protocol::AttachSnapshot {
            watermark: protocol::OutputOffset::new(watermark),
            dimensions: protocol::TerminalDimensions::new(80, 24).expect("dimensions"),
            cursor: protocol::TerminalCursor {
                row: 0,
                col: 0,
                visible: true,
            },
            alternate_screen: false,
            model: None,
            format_version: None,
            title: None,
            progress: None,
            visible_lines: Vec::new(),
        };
        protocol::AttachStreamFrame::with_payload(
            protocol::AttachStreamFrameKind::Snapshot {
                snapshot: Box::new(snapshot),
                fragment,
            },
            payload,
        )
        .expect("snapshot frame")
        .encode()
        .expect("encode snapshot frame")
    }

    fn runtime_frame() -> Vec<u8> {
        protocol::AttachStreamFrame::metadata(protocol::AttachStreamFrameKind::Runtime {
            runtime: protocol::SessionRuntimeIdentity::new(
                "worker-resume",
                protocol::RuntimeGeneration::new(3),
            )
            .expect("runtime identity"),
        })
        .expect("runtime frame")
        .encode()
        .expect("encode runtime frame")
    }

    /// A multi-fragment repaint records the watermark only after its last
    /// fragment; a cut inside the repaint leaves no resume point. (#2536
    /// R14, R25, review finding 3)
    #[test]
    fn a_multi_fragment_repaint_records_the_watermark_at_its_end() {
        let mut decoder = Some(FramedDecoder::new());
        let mut resume = FramedResume::default();
        let runtime = runtime_frame();
        let events = feed_framed_events(&runtime, &mut decoder, &mut resume).expect("runtime");
        assert!(matches!(events[0], FramedEvent::Runtime(_)));

        // First fragment of a 6-byte repaint: not complete, no resume point.
        let first = snapshot_frame(
            100,
            Some(protocol::AttachRepaintFragment {
                offset: 0,
                total_bytes: 6,
            }),
            b"\x1b[2J",
        );
        let events = feed_framed_events(&first, &mut decoder, &mut resume).expect("fragment 1");
        let FramedEvent::Repaint {
            payload,
            watermark,
            complete: false,
            ..
        } = &events[0]
        else {
            panic!(
                "expected an incomplete repaint fragment, got {:?}",
                events[0]
            );
        };
        assert_eq!(payload, b"\x1b[2J");
        assert_eq!(*watermark, protocol::OutputOffset::new(100));
        // The read loop applies the fragment but records no resume point yet,
        // and clears any earlier one: a cut here must not resume.
        resume.last_offset = None;
        assert!(
            resume.resume_point().is_none(),
            "mid-repaint there is no resume point"
        );

        // Last fragment completes the repaint: the watermark becomes the point.
        let last = snapshot_frame(
            100,
            Some(protocol::AttachRepaintFragment {
                offset: 3,
                total_bytes: 6,
            }),
            b"abc",
        );
        let events = feed_framed_events(&last, &mut decoder, &mut resume).expect("fragment 2");
        let FramedEvent::Repaint {
            complete: true,
            watermark,
            ..
        } = &events[0]
        else {
            panic!("expected a complete repaint fragment, got {:?}", events[0]);
        };
        resume.last_offset = Some(*watermark);
        let point = resume
            .resume_point()
            .expect("resume point after the full repaint");
        assert_eq!(point.after_offset(), protocol::OutputOffset::new(100));
    }

    /// A connection cut inside an output frame keeps the previous resume
    /// point: the incomplete frame is buffered, never applied. (#2536 R15)
    #[test]
    fn a_cut_frame_keeps_the_previous_resume_point() {
        let mut decoder = Some(FramedDecoder::new());
        let mut resume = FramedResume::default();
        let runtime = runtime_frame();
        feed_framed_events(&runtime, &mut decoder, &mut resume).expect("runtime");
        let output = protocol::AttachStreamFrame::with_payload(
            protocol::AttachStreamFrameKind::Output {
                offset: protocol::OutputOffset::new(10),
            },
            b"hello",
        )
        .expect("output frame")
        .encode()
        .expect("encode");
        let events = feed_framed_events(&output, &mut decoder, &mut resume).expect("full frame");
        let FramedEvent::Bytes {
            next: Some(next), ..
        } = events[0]
        else {
            panic!("expected applied bytes");
        };
        resume.last_offset = Some(next);
        assert_eq!(resume.last_offset, Some(protocol::OutputOffset::new(15)));

        // The next frame arrives cut inside its payload: no event, the point
        // stays at the previous frame end.
        let bigger = protocol::AttachStreamFrame::with_payload(
            protocol::AttachStreamFrameKind::Output {
                offset: protocol::OutputOffset::new(15),
            },
            b"world!",
        )
        .expect("output frame")
        .encode()
        .expect("encode");
        let cut = &bigger[..bigger.len() - 3];
        let events = feed_framed_events(cut, &mut decoder, &mut resume).expect("cut frame");
        assert!(events.is_empty(), "a cut frame decodes to nothing");
        assert_eq!(
            resume.resume_point().map(|point| point.after_offset()),
            Some(protocol::OutputOffset::new(15)),
            "the resume point stays at the previous frame end"
        );
        // The tail completes the frame and advances the point.
        let events = feed_framed_events(&bigger[bigger.len() - 3..], &mut decoder, &mut resume)
            .expect("tail");
        let FramedEvent::Bytes {
            next: Some(next), ..
        } = events[0]
        else {
            panic!("expected applied bytes");
        };
        assert_eq!(next, protocol::OutputOffset::new(21));
    }

    /// A frame kind a newer daemon added decodes tolerantly to `Unknown`, is
    /// ignored whole, and later frames still apply. (#2536 R24, review
    /// finding 4)
    #[test]
    fn an_unknown_frame_kind_is_ignored_whole() {
        let mut decoder = Some(FramedDecoder::new());
        let mut resume = FramedResume::default();
        let runtime = runtime_frame();
        feed_framed_events(&runtime, &mut decoder, &mut resume).expect("runtime");

        // A future frame kind with a payload this build does not know.
        let mut unknown_document =
            br#"{"kind":"rewrite-all","offset":"30","bytes":"eHl6"}"#.to_vec();
        let mut unknown = u32::try_from(unknown_document.len())
            .expect("length")
            .to_be_bytes()
            .to_vec();
        unknown.append(&mut unknown_document);

        let output = protocol::AttachStreamFrame::with_payload(
            protocol::AttachStreamFrameKind::Output {
                offset: protocol::OutputOffset::new(30),
            },
            b"after",
        )
        .expect("output frame")
        .encode()
        .expect("encode");

        let mut stream = unknown;
        stream.extend_from_slice(&output);
        let events = feed_framed_events(&stream, &mut decoder, &mut resume).expect("mixed stream");
        assert_eq!(events.len(), 1, "the unknown frame produced no event");
        let FramedEvent::Bytes {
            payload,
            next: Some(next),
        } = &events[0]
        else {
            panic!(
                "expected the later output frame to apply, got {:?}",
                events[0]
            );
        };
        assert_eq!(payload, b"after");
        assert_eq!(*next, protocol::OutputOffset::new(35));
        // Plain strict decode still refuses the unknown kind.
        let document = br#"{"kind":"rewrite-all","offset":"30","bytes":"eHl6"}"#;
        assert!(
            protocol::AttachStreamFrame::decode_document(document).is_err(),
            "plain decode stays strict"
        );
    }

    #[test]
    fn bracketed_paste_never_reaches_the_menu() {
        let mut state = MenuState::open_root();
        let mut decoder = MenuInputDecoder::new();

        let outcome =
            handle_menu_input_chunk_with_decoder(&mut state, &mut decoder, b"\x1b[200~ty\x1b[201~");

        assert_eq!(state, MenuState::open_root());
        assert!(outcome.effects.is_empty());
        assert!(!decoder.in_paste);
    }

    #[test]
    fn bracketed_paste_split_across_reads_never_reaches_the_menu() {
        let input = b"\x1b[200~ty\x1b[201~";
        // A lone leading Escape byte is the Escape key by design, so splits
        // start after the two-byte CSI introducer.
        for split in 2..input.len() {
            let mut state = MenuState::open_root();
            let mut decoder = MenuInputDecoder::new();

            let mut effects = Vec::new();
            for chunk in [&input[..split], &input[split..]] {
                effects.extend(
                    handle_menu_input_chunk_with_decoder(&mut state, &mut decoder, chunk).effects,
                );
            }

            assert_eq!(state, MenuState::open_root(), "split={split}");
            assert!(effects.is_empty(), "split={split}");
            assert!(!decoder.in_paste, "split={split}");
        }
    }

    #[test]
    fn menu_keys_work_again_after_a_paste() {
        let mut state = MenuState::open_root();
        let mut decoder = MenuInputDecoder::new();

        handle_menu_input_chunk_with_decoder(&mut state, &mut decoder, b"\x1b[200~x\x1b[201~");
        handle_menu_input_chunk_with_decoder(&mut state, &mut decoder, b"t");

        assert_eq!(state, MenuState::ConfirmRemove);
    }

    fn removed_outcome() -> MenuOutcome {
        MenuOutcome::Removed {
            worktrees_removed: 1,
            worktrees_failed: 2,
        }
    }

    #[tokio::test]
    async fn successful_remove_ends_the_attach_as_removed() {
        let mut menu_task = Some(placeholder_menu_task(
            FIRST_MENU_GENERATION,
            MenuTaskAction::Remove,
        ));
        let mut menu_state = Some(MenuState::open_root());
        let target: Target = "host-a/s-42".parse().expect("target");

        let end = handle_menu_task_result(
            Some(MenuTaskResult {
                generation: FIRST_MENU_GENERATION,
                action: MenuTaskAction::Remove,
                outcome: Ok(removed_outcome()),
            }),
            &target,
            &mut menu_task,
            &mut menu_state,
            &mut None,
            &mut None,
            &mut Vec::new(),
        )
        .await
        .expect("handle task result");

        assert_eq!(
            end,
            Some(AttachStreamEnd::SessionRemoved {
                worktrees_failed: 2
            })
        );
    }

    #[tokio::test]
    async fn failed_remove_is_shown_in_the_dialog_and_keeps_the_attach() {
        let mut menu_task = Some(placeholder_menu_task(
            FIRST_MENU_GENERATION,
            MenuTaskAction::Remove,
        ));
        let mut menu_state = Some(MenuState::Busy {
            label: "Terminating and deleting session".to_owned(),
        });
        let target: Target = "host-a/s-42".parse().expect("target");

        let end = handle_menu_task_result(
            Some(MenuTaskResult {
                generation: FIRST_MENU_GENERATION,
                action: MenuTaskAction::Remove,
                outcome: Err("unconfirmed cleanup".to_owned()),
            }),
            &target,
            &mut menu_task,
            &mut menu_state,
            &mut None,
            &mut None,
            &mut Vec::new(),
        )
        .await
        .expect("handle task result");

        assert_eq!(end, None);
        assert_eq!(
            menu_state,
            Some(MenuState::Result {
                message: "Error: unconfirmed cleanup".to_owned()
            })
        );
    }

    #[tokio::test]
    async fn stream_close_during_remove_settles_to_removed_instead_of_reconnecting() {
        let mut menu = MenuRuntime::new(true);
        menu.task = Some(MenuTask {
            generation: FIRST_MENU_GENERATION,
            action: MenuTaskAction::Remove,
            handle: tokio::spawn(async { Ok(removed_outcome()) }),
        });
        let target: Target = "host-a/s-42".parse().expect("target");

        let end = settle_stream_close(
            AttachStreamEnd::StreamClosed,
            &target,
            &mut menu,
            &mut None,
            &mut None,
            &mut Vec::new(),
        )
        .await
        .expect("settle");

        assert_eq!(
            end,
            AttachStreamEnd::SessionRemoved {
                worktrees_failed: 2
            }
        );
    }

    #[tokio::test]
    async fn stream_close_during_a_failed_remove_reports_the_failure() {
        let mut menu = MenuRuntime::new(true);
        menu.task = Some(MenuTask {
            generation: FIRST_MENU_GENERATION,
            action: MenuTaskAction::Remove,
            handle: tokio::spawn(async { Err("cleanup unconfirmed".to_owned()) }),
        });
        let target: Target = "host-a/s-42".parse().expect("target");

        let err = settle_stream_close(
            AttachStreamEnd::StreamClosed,
            &target,
            &mut menu,
            &mut None,
            &mut None,
            &mut Vec::new(),
        )
        .await
        .expect_err("a failed termination must not look like an ordinary close");

        let text = err.to_string();
        assert!(
            text.contains("remove failed") && text.contains("cleanup unconfirmed"),
            "{text}"
        );
        assert!(menu.task.is_none());
    }

    #[tokio::test]
    async fn stream_close_without_a_terminating_task_stays_a_stream_loss() {
        let mut menu = MenuRuntime::new(true);
        let target: Target = "host-a/s-42".parse().expect("target");

        let end = settle_stream_close(
            AttachStreamEnd::StreamClosed,
            &target,
            &mut menu,
            &mut None,
            &mut None,
            &mut Vec::new(),
        )
        .await
        .expect("settle");

        assert_eq!(end, AttachStreamEnd::StreamClosed);
    }

    #[tokio::test]
    async fn menu_task_result_from_abandoned_generation_resolves_reopened_busy() {
        let old_generation = FIRST_MENU_GENERATION;
        let mut menu_task = Some(placeholder_menu_task(
            old_generation,
            MenuTaskAction::NewSession,
        ));
        let mut menu_state = Some(MenuState::Busy {
            label: "Starting session".to_owned(),
        });
        let mut modal = None;
        let mut terminal = None;
        let mut stdout = Vec::new();
        let target: Target = "host-a/s-42".parse().expect("target");

        let end = handle_menu_task_result(
            Some(MenuTaskResult {
                generation: old_generation,
                action: MenuTaskAction::NewSession,
                outcome: Ok(MenuOutcome::NewSession {
                    id: "s-created".to_owned(),
                }),
            }),
            &target,
            &mut menu_task,
            &mut menu_state,
            &mut modal,
            &mut terminal,
            &mut stdout,
        )
        .await
        .expect("handle task result");

        assert_eq!(end, None);
        assert_eq!(
            menu_state,
            Some(MenuState::Result {
                message: "New session created: s-created".to_owned()
            })
        );
        assert!(
            menu_task.is_none(),
            "completed menu task must clear the slot"
        );
    }

    #[tokio::test]
    async fn closed_menu_task_failure_keeps_modal_closed_and_clears_task() {
        let generation = FIRST_MENU_GENERATION;
        let mut menu_task = Some(placeholder_menu_task(generation, MenuTaskAction::Rename));
        let mut menu_state = Some(MenuState::Closed);
        let mut modal = None;
        let mut terminal = None;
        let mut stdout = Vec::new();
        let target: Target = "host-a/s-42".parse().expect("target");

        let end = handle_menu_task_result(
            Some(MenuTaskResult {
                generation,
                action: MenuTaskAction::Rename,
                outcome: Err("rename failed".to_owned()),
            }),
            &target,
            &mut menu_task,
            &mut menu_state,
            &mut modal,
            &mut terminal,
            &mut stdout,
        )
        .await
        .expect("handle task result");

        assert_eq!(end, None);
        assert_eq!(menu_state, Some(MenuState::Closed));
        assert!(
            menu_task.is_none(),
            "failed abandoned task must clear the slot"
        );
    }

    #[tokio::test]
    async fn dismissed_termination_failure_is_shown_again_in_the_dialog() {
        for action in [MenuTaskAction::Kill, MenuTaskAction::Remove] {
            let mut menu_task = Some(placeholder_menu_task(FIRST_MENU_GENERATION, action));
            let mut menu_state = Some(MenuState::Closed);
            let target: Target = "host-a/s-42".parse().expect("target");

            let end = handle_menu_task_result(
                Some(MenuTaskResult {
                    generation: FIRST_MENU_GENERATION,
                    action,
                    outcome: Err("refused".to_owned()),
                }),
                &target,
                &mut menu_task,
                &mut menu_state,
                &mut None,
                &mut None,
                &mut Vec::new(),
            )
            .await
            .expect("handle task result");

            assert_eq!(end, None);
            assert_eq!(
                menu_state,
                Some(MenuState::Result {
                    message: "Error: refused".to_owned()
                }),
                "{action:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stream_close_with_an_unanswered_remove_reports_the_unknown_outcome() {
        let mut menu = MenuRuntime::new(true);
        menu.task = Some(MenuTask {
            generation: FIRST_MENU_GENERATION,
            action: MenuTaskAction::Remove,
            handle: tokio::spawn(std::future::pending()),
        });
        let target: Target = "host-a/s-42".parse().expect("target");

        let err = settle_stream_close(
            AttachStreamEnd::StreamClosed,
            &target,
            &mut menu,
            &mut None,
            &mut None,
            &mut Vec::new(),
        )
        .await
        .expect_err("an unanswered remove must not look like an ordinary close");

        let text = err.to_string();
        assert!(
            text.contains("remove failed") && text.contains("no reply"),
            "{text}"
        );
        assert!(menu.task.is_none());
    }

    #[tokio::test]
    async fn menu_task_result_surfaces_when_modal_is_open_but_not_busy() {
        let generation = FIRST_MENU_GENERATION;
        let mut menu_task = Some(placeholder_menu_task(generation, MenuTaskAction::Rename));
        let mut menu_state = Some(MenuState::open_root());
        let mut modal = None;
        let mut terminal = None;
        let mut stdout = Vec::new();
        let target: Target = "host-a/s-42".parse().expect("target");

        let end = handle_menu_task_result(
            Some(MenuTaskResult {
                generation,
                action: MenuTaskAction::Rename,
                outcome: Ok(MenuOutcome::Renamed {
                    name: Some("renamed".to_owned()),
                }),
            }),
            &target,
            &mut menu_task,
            &mut menu_state,
            &mut modal,
            &mut terminal,
            &mut stdout,
        )
        .await
        .expect("handle task result");

        assert_eq!(end, None);
        assert_eq!(
            menu_state,
            Some(MenuState::Result {
                message: "Session renamed: renamed".to_owned()
            })
        );
        assert!(
            menu_task.is_none(),
            "completed menu task must clear the slot"
        );
    }

    #[test]
    fn menu_new_session_request_reuses_source_worktree_and_agent() {
        let target: Target = "host-a/s-42".parse().expect("target");
        let source: SessionInfo = serde_json::from_value(json!({
            "id": "s-42",
            "external": false,
            "agent": "claude",
            "agent_base": "claude",
            "cwd": "/work/tree",
            "pid": 4242,
            "cols": 120,
            "rows": 39,
            "state": "running",
            "state_source": "process",
            "created_at": "2026-07-07T00:00:00Z",
            "updated_at": "2026-07-07T00:00:00Z"
        }))
        .expect("session info");

        let request = build_menu_new_session_request(&target, &source, 100, 30).expect("request");

        assert_request(
            &request,
            method::SESSION_NEW,
            json!({
                "agent": "claude",
                "cwd": "/work/tree",
                "cols": 100,
                "rows": 30
            }),
        );
    }

    /// Daemon-side duration of a menu stop or remove, above the 5 s default
    /// response timeout of a shared connection.
    const SLOW_MENU_ACTION: Duration = Duration::from_secs(6);

    #[tokio::test(start_paused = true)]
    async fn menu_stop_and_remove_wait_on_a_dedicated_budget() {
        use pohunek_test_support::time::AutoAdvanceInhibitor;

        let removed = json!({
            "removed": true,
            "stopped": true,
            "worktrees_removed": 1,
            "worktrees_failed": 2
        });
        let cases = [
            (
                MenuTaskAction::Kill,
                MenuTaskArgs::Kill,
                method::SESSION_STOP,
                json!({"stopped": true}),
                MenuOutcome::Killed,
            ),
            (
                MenuTaskAction::Remove,
                MenuTaskArgs::Remove,
                method::SESSION_REMOVE,
                removed,
                removed_outcome(),
            ),
        ];
        let inhibitor = AutoAdvanceInhibitor::new();
        for (action, args, expected_method, result, expected_outcome) in cases {
            let mut daemon = crate::test_daemon::HeldDaemon::start(result);
            let control = AttachControlContext {
                host: PinnedHost::local(),
                paths: daemon.paths.clone(),
                target: "local/s-42".parse().expect("target"),
            };
            let task = spawn_menu_task(FIRST_MENU_GENERATION, action, &control, args);

            let received = daemon.request().await;
            assert_eq!(received.request.method(), expected_method);
            assert!(
                !received.on_shared_connection,
                "{expected_method} must not use the shared 5 s connection"
            );
            tokio::time::advance(SLOW_MENU_ACTION).await;
            daemon.release();

            let outcome = task.handle.await.expect("menu task");
            assert_eq!(outcome, Ok(expected_outcome), "{expected_method}");
        }
        inhibitor.release().await;
    }

    #[tokio::test]
    async fn attach_modal_buffers_and_replays_agent_output() {
        let mut modal = Some(ModalState {
            compositor: Compositor::new(80, 24),
            snapshot: AttachStatusSnapshot::unknown("local", "s-42"),
            pending_output: Vec::new(),
            active: false,
        });
        let mut stdout = Vec::new();
        let mut menu = MenuRuntime::new(true);

        handle_socket_output(b"before", &mut stdout, &mut modal, &mut menu)
            .await
            .expect("forward passthrough output");
        assert_eq!(stdout, b"before");

        {
            let state = modal.as_mut().expect("modal state");
            state
                .compositor
                .set_overlay(MenuState::open_root().to_overlay_frame());
            open_modal(&mut stdout, Some(state))
                .await
                .expect("open modal");
        };
        stdout.clear();

        let during = b"\x1b[?1049h\x1b[2;20r\x1b[?1006hduring";
        handle_socket_output(during, &mut stdout, &mut modal, &mut menu)
            .await
            .expect("buffer modal output");
        assert!(
            stdout.is_empty(),
            "agent output must stay hidden during modal"
        );

        let state = modal.as_mut().expect("modal state");
        close_modal(&mut stdout, Some(state))
            .await
            .expect("close modal");
        assert!(
            stdout.ends_with(during),
            "buffered screen, margin, and mouse modes must replay byte-for-byte"
        );
        assert!(state.pending_output.is_empty());
        assert!(!state.active);
    }

    #[tokio::test]
    async fn unexpected_attach_eof_emits_terminal_mode_cleanup() {
        let mut stdout = Vec::new();
        let mut modal = None;
        let mut menu = MenuRuntime::new(false);
        let mut output = TerminalOutputGuard::new(true);

        let end = handle_socket_output(&[], &mut stdout, &mut modal, &mut menu)
            .await
            .expect("handle attach EOF");
        assert_eq!(end, Some(AttachStreamEnd::StreamClosed));
        output
            .restore(&mut stdout)
            .await
            .expect("restore terminal modes");

        assert_eq!(stdout, ATTACH_TERMINAL_MODE_CLEANUP);
        for disabled_mode in [
            b"\x1b[?1003l".as_slice(),
            b"\x1b[?1006l".as_slice(),
            b"\x1b[?1004l".as_slice(),
            b"\x1b[?2004l".as_slice(),
            b"\x1b[?1049l".as_slice(),
        ] {
            assert!(
                stdout
                    .windows(disabled_mode.len())
                    .any(|window| window == disabled_mode),
                "cleanup must contain {disabled_mode:?}"
            );
        }
    }

    #[tokio::test]
    async fn manual_detach_cleanup_follows_buffered_modal_output() {
        let mut stdout = Vec::new();
        let mut modal = ModalState {
            compositor: Compositor::new(80, 24),
            snapshot: AttachStatusSnapshot::unknown("local", "s-42"),
            pending_output: b"\x1b[?1003h\x1b[?1049hbuffered".to_vec(),
            active: true,
        };
        let mut output = TerminalOutputGuard::new(true);

        close_modal(&mut stdout, Some(&mut modal))
            .await
            .expect("replay modal output");
        output
            .restore(&mut stdout)
            .await
            .expect("restore after detach");

        assert!(
            stdout.ends_with(ATTACH_TERMINAL_MODE_CLEANUP),
            "terminal cleanup must follow buffered mode-enabling output"
        );
    }

    #[tokio::test]
    async fn non_tty_output_guard_emits_no_cleanup() {
        let mut stdout = Vec::new();
        let mut output = TerminalOutputGuard::new(false);

        output.restore(&mut stdout).await.expect("non-TTY no-op");

        assert!(stdout.is_empty());
    }

    #[tokio::test]
    async fn attach_modal_buffer_cap_resumes_passthrough_without_dropping_input() {
        let mut modal = Some(ModalState {
            compositor: Compositor::new(80, 24),
            snapshot: AttachStatusSnapshot::unknown("local", "s-42"),
            pending_output: Vec::new(),
            active: false,
        });
        let mut stdout = Vec::new();
        let mut menu = MenuRuntime::new(true);
        *menu.state.as_mut().expect("menu state") = MenuState::open_root();
        {
            let state = modal.as_mut().expect("modal state");
            state
                .compositor
                .set_overlay(MenuState::open_root().to_overlay_frame());
            open_modal(&mut stdout, Some(state))
                .await
                .expect("open modal");
            state.pending_output.resize(MAX_MODAL_BUFFER_BYTES, b'x');
        };
        stdout.clear();

        handle_socket_output(b"latest", &mut stdout, &mut modal, &mut menu)
            .await
            .expect("resume passthrough at buffer cap");

        assert!(stdout.ends_with(b"latest"));
        assert_eq!(menu.state, Some(MenuState::Closed));
        let state = modal.as_ref().expect("modal state");
        assert!(!state.active);
        assert!(state.pending_output.is_empty());
    }

    #[test]
    fn attach_status_snapshot_updates_from_inspect_and_event_payloads() {
        let mut snapshot = AttachStatusSnapshot::unknown("local", "s-42");

        snapshot.update_from_session_value(&json!({
            "id": "s-42",
            "name": "review branch",
            "agent": "claude",
            "active_agent": "codex",
            "state": "running",
            "activity": "working",
            "project_id": "p-abc123",
            "project_label": "ui"
        }));
        assert!(
            render_dialog_header(&snapshot).contains(&"project: ui".to_owned()),
            "header should include the project label"
        );
        assert_eq!(snapshot.agent, "claude->codex");
        assert_eq!(snapshot.state, "running");
        assert_eq!(snapshot.activity, "working");

        snapshot.update_from_event_value(&json!({
            "event": "agent_state",
            "session_id": "s-42",
            "activity": "blocked"
        }));
        assert_eq!(snapshot.activity, "blocked");

        snapshot.update_from_event_value(&json!({
            "event": "session_updated",
            "session": {
                "id": "s-42",
                "agent": "shell",
                "active_agent": "claude",
                "state": "done"
            }
        }));
        assert_eq!(snapshot.agent, "shell->claude");
        assert_eq!(snapshot.state, "done");
        assert_eq!(snapshot.activity, "blocked");

        snapshot.update_from_event_value(&json!({
            "event": "agent_state",
            "session_id": "s-99",
            "activity": "idle"
        }));
        assert_eq!(snapshot.activity, "blocked");
    }
}
