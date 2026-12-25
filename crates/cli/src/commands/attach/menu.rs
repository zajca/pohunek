//! The attach menu: modal state, key decoding and menu actions.

// Rust guideline compliant 2026-12-07

use super::buffered_output::{BufferedOutput, OUTPUT_QUEUE_BYTES};
use super::ownership::AttachRole;
use super::reconnect::AttachStreamEnd;
use super::requests::build_inspect_request;
use super::shortcut::arrow_event;
use super::status::{render_dialog_header, AttachStatusSnapshot};
use super::terminal::{flush_output_before_restore, push_owned_terminal_resize, RawTerminal};
use super::AttachControlContext;
use crate::client::Client;
use crate::commands::request_with_params;
use crate::error::CliError;
use crate::target::Target;
use pohunek_terminal::{step, Compositor, MenuEffect, MenuEvent, MenuKey, MenuOutcome, MenuState};
use protocol::{
    method, HostInspectParams, Request, SessionClaimOwnershipParams, SessionClaimOwnershipResult,
    SessionId, SessionInfo, SessionNewParams, SessionNewResult, SessionRemoveResult,
    SessionRenameParams, SessionRenameResult, SessionWarningKind,
};
use std::time::Duration;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::task::JoinHandle;
use tokio::time;

/// Longest wait for a stop or remove reply after the daemon closed the stream.
///
/// The daemon closes the attach stream while it executes the request, so the
/// close can be read before the reply. The wait only bridges that ordering gap;
/// when it elapses the close is handled as an ordinary stream loss.
const MENU_TASK_SETTLE_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum agent output retained while the attach menu is open.
///
/// Four MiB covers sustained repaint bursts while preventing an unattended
/// modal from growing memory without bound. Reaching the cap closes the modal
/// and resumes raw passthrough without dropping bytes.
pub(super) const MAX_MODAL_BUFFER_BYTES: usize = 4 * 1024 * 1024;

/// Starting diagnostic generation for menu RPCs.
///
/// Result delivery is governed by the single in-flight task slot and current
/// modal state; the generation is retained only for log correlation.
pub(super) const FIRST_MENU_GENERATION: u64 = 0;

/// Diagnostic generation increment for each explicit menu open.
const MENU_GENERATION_STEP: u64 = 1;

/// ASCII Escape starts keyboard CSI sequences and mouse reports.
const MENU_ESC_BYTE: u8 = 0x1b;

/// Opens a bracketed paste (`ESC [ 200 ~`).
const MENU_PASTE_START: &[u8] = b"\x1b[200~";

/// Closes a bracketed paste (`ESC [ 201 ~`).
const MENU_PASTE_END: &[u8] = b"\x1b[201~";

/// CSI sequences handled by the attach menu use `ESC [`.
const MENU_CSI_OPEN: u8 = b'[';

/// SS3 reports use `ESC O`, used by application cursor mode.
const MENU_SS3_OPEN: u8 = b'O';

/// Bytes of the `ESC [` or `ESC O` prefix of a menu terminal sequence.
const MENU_CSI_PREFIX_LEN: usize = 2;

/// SS3 reports are `ESC O <final>`.
const MENU_SS3_REPORT_LEN: usize = 3;

/// CSI final bytes occupy the inclusive ECMA-48 `0x40..=0x7e` range.
const MENU_CSI_FINAL_START: u8 = 0x40;

/// Upper bound of the ECMA-48 CSI final-byte range.
const MENU_CSI_FINAL_END: u8 = 0x7e;

/// Kitty event type `3` is a key release.
const MENU_EVENT_RELEASE: u32 = 3;

/// Parameter bytes of a CSI stop at the first byte below the parameter range.
const MENU_CSI_PARAM_START: u8 = 0x20;

/// Parameter bytes of a CSI stop at the first byte above the parameter range.
const MENU_CSI_PARAM_END: u8 = 0x3f;

/// Largest incomplete menu CSI retained between reads.
///
/// A CSI longer than this cannot be a key report, so it is abandoned the
/// same way the shortcut decoder abandons an oversized pending sequence.
const MENU_MAX_PENDING_CSI: usize = 64;

/// Up-arrow CSI final byte.
const MENU_ARROW_UP: u8 = b'A';

/// Down-arrow CSI final byte.
const MENU_ARROW_DOWN: u8 = b'B';

/// SGR mouse press, wheel, and motion reports end with uppercase `M`.
const MENU_SGR_EVENT_FINAL: u8 = b'M';

/// SGR mouse release reports end with lowercase `m`.
const MENU_SGR_RELEASE_FINAL: u8 = b'm';

/// Legacy mouse reports are exactly `ESC [ M Cb Cx Cy`.
const MENU_LEGACY_MOUSE_REPORT_LEN: usize = 6;

/// Carriage return is the Enter byte in raw mode on many terminals.
const MENU_ENTER_CR: u8 = b'\r';

/// Line feed is accepted as Enter for testability and terminal variance.
const MENU_ENTER_LF: u8 = b'\n';

/// Delete-left byte emitted by common terminals for Backspace.
const MENU_BACKSPACE_DEL: u8 = 0x7f;

/// Ctrl-H is another common delete-left byte.
const MENU_BACKSPACE_CTRL_H: u8 = 0x08;

/// Transient attach-modal state driving the [`Compositor`].
///
/// Agent bytes are forwarded directly while `active` is false. While the modal
/// is active they are buffered until the frozen physical screen is restored.
#[derive(Debug)]
pub(super) struct ModalState {
    pub(super) compositor: Compositor,
    pub(super) snapshot: AttachStatusSnapshot,
    pub(super) pending_output: Vec<u8>,
    pub(super) active: bool,
}

#[derive(Debug)]
pub(super) struct MenuInputDecoder {
    pub(super) pending: Vec<u8>,
    /// Inside a bracketed paste, whose payload never counts as menu keys.
    pub(super) in_paste: bool,
}

#[derive(Debug)]
pub(super) struct MenuInputOutcome {
    pub(super) effects: Vec<MenuEffect>,
    pub(super) changed: bool,
}

#[derive(Debug)]
pub(super) struct MenuTask {
    pub(super) generation: u64,
    pub(super) action: MenuTaskAction,
    pub(super) handle: JoinHandle<Result<MenuOutcome, String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MenuTaskAction {
    Kill,
    Remove,
    NewSession,
    Rename,
    ClaimOwnership,
}

impl MenuTaskAction {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Kill => "kill",
            Self::Remove => "remove",
            Self::NewSession => "new_session",
            Self::Rename => "rename",
            Self::ClaimOwnership => "claim_ownership",
        }
    }
}

#[derive(Debug)]
pub(super) struct MenuTaskResult {
    pub(super) generation: u64,
    pub(super) action: MenuTaskAction,
    pub(super) outcome: Result<MenuOutcome, String>,
}

#[derive(Debug)]
pub(super) struct MenuRuntime {
    pub(super) state: Option<MenuState>,
    pub(super) decoder: MenuInputDecoder,
    pub(super) generation: u64,
    pub(super) task: Option<MenuTask>,
}

#[derive(Debug)]
pub(super) struct MenuEffectContext<'a> {
    pub(super) menu_task: &'a mut Option<MenuTask>,
    pub(super) generation: u64,
    pub(super) control: &'a AttachControlContext,
    pub(super) modal: Option<&'a ModalState>,
    /// Attach stream this terminal watches; a claim promotes it in place.
    pub(super) stream_id: &'a str,
}

pub(super) fn build_menu_new_session_params(
    source: &SessionInfo,
    cols: u16,
    rows: u16,
) -> SessionNewParams {
    SessionNewParams {
        client_request_id: None,
        agent: source.agent.clone(),
        name: None,
        cwd: Some(source.cwd.clone()),
        cols,
        rows,
        project: None,
        repo: None,
        branch: None,
        base_branch: None,
        input: None,
        extended_input_ready_wait: None,
        branch_source: None,
        on_diverged: None,
        input_ack_timeout_ms: None,
        metadata: std::collections::BTreeMap::new(),
        secret_env: protocol::SessionSecretEnv::default(),
        context_package_digest: None,
        fetch_ref: None,
        agent_options: std::collections::BTreeMap::new(),
        skip_repo_hooks: false,
        sandbox: false,
        sandbox_login: None,
    }
}

#[cfg(test)]
pub(super) fn build_menu_new_session_request(
    _target: &Target,
    source: &SessionInfo,
    cols: u16,
    rows: u16,
) -> Result<Request, CliError> {
    request_with_params(
        method::SESSION_NEW,
        &build_menu_new_session_params(source, cols, rows),
    )
}

fn build_menu_rename_request(target: &Target, name: &str) -> Result<Request, CliError> {
    request_with_params(
        method::SESSION_RENAME,
        &SessionRenameParams {
            session_id: SessionId(target.session_id.clone()),
            name: Some(name.to_owned()),
        },
    )
}

/// Whether a dialog frame may be queued: an open dialog adds a frame per key or
/// status event, so it waits while the terminal holds a full queue. Terminal
/// input without a dialog is never held back.
pub(super) fn menu_may_paint<O>(modal: Option<&ModalState>, stdout: &BufferedOutput<O>) -> bool
where
    O: AsyncWrite + Unpin,
{
    stdout.queued() < OUTPUT_QUEUE_BYTES || !modal.is_some_and(|modal| modal.active)
}

/// Renders the active modal dialog with its session header.
pub(super) async fn paint_modal<W>(writer: &mut W, modal: &mut ModalState) -> Result<(), CliError>
where
    W: AsyncWrite + Unpin,
{
    if !modal.active {
        return Ok(());
    }
    modal
        .compositor
        .set_overlay_header(render_dialog_header(&modal.snapshot));
    let frame = modal.compositor.render();
    writer.write_all(&frame).await?;
    Ok(())
}

/// Restores passthrough and replays output received while the modal was open.
pub(super) async fn close_modal<W>(
    writer: &mut W,
    modal: Option<&mut ModalState>,
) -> Result<(), CliError>
where
    W: AsyncWrite + Unpin,
{
    let Some(modal) = modal.filter(|modal| modal.active) else {
        return Ok(());
    };
    writer.write_all(&modal.compositor.restore()).await?;
    writer.write_all(&modal.pending_output).await?;
    modal.pending_output.clear();
    modal.active = false;
    Ok(())
}

/// Opens the modal and paints its frozen background immediately.
pub(super) async fn open_modal<W>(
    writer: &mut W,
    modal: Option<&mut ModalState>,
) -> Result<(), CliError>
where
    W: AsyncWrite + Unpin,
{
    if let Some(modal) = modal {
        modal.active = true;
        paint_modal(writer, modal).await?;
    }
    Ok(())
}

/// Lets an in-flight stop or remove finish before a closed stream is treated
/// as a loss to reconnect from.
///
/// A deliberate termination ends the attach for good; reconnecting to a removed
/// session would only fail with `session_not_found`.
pub(super) async fn settle_stream_close<W>(
    end: AttachStreamEnd,
    target: &Target,
    menu: &mut MenuRuntime,
    modal: &mut Option<ModalState>,
    terminal: &mut Option<RawTerminal>,
    stdout: &mut W,
) -> Result<AttachStreamEnd, CliError>
where
    W: AsyncWrite + Unpin,
{
    let terminating = menu
        .task
        .as_ref()
        .is_some_and(|task| matches!(task.action, MenuTaskAction::Kill | MenuTaskAction::Remove));
    if end != AttachStreamEnd::StreamClosed || !terminating {
        return Ok(end);
    }
    let action = menu.task.as_ref().map(|task| task.action);
    let Ok(result) =
        time::timeout(MENU_TASK_SETTLE_TIMEOUT, wait_for_menu_task(&mut menu.task)).await
    else {
        menu.task = None;
        flush_output_before_restore(stdout).await;
        terminal.take();
        let message = format!(
            "no reply within {}s; check the session state with `pohunek session list`",
            MENU_TASK_SETTLE_TIMEOUT.as_secs()
        );
        return Err(termination_failed(
            action.unwrap_or(MenuTaskAction::Kill),
            &message,
        ));
    };
    if let Some(MenuTaskResult {
        action,
        outcome: Err(message),
        ..
    }) = &result
    {
        menu.task = None;
        flush_output_before_restore(stdout).await;
        terminal.take();
        return Err(termination_failed(*action, message));
    }
    let settled = handle_menu_task_result(
        result,
        target,
        &mut menu.task,
        &mut menu.state,
        modal,
        terminal,
        stdout,
    )
    .await?;
    Ok(settled.unwrap_or(end))
}

/// The daemon closed the stream for a stop or remove that then failed, so the
/// attach cannot continue and the failure must reach the operator.
fn termination_failed(action: MenuTaskAction, message: &str) -> CliError {
    CliError::Io(std::io::Error::other(format!(
        "session {} failed after the attach stream closed: {message}",
        action.as_str()
    )))
}

pub(super) async fn wait_for_menu_task(task: &mut Option<MenuTask>) -> Option<MenuTaskResult> {
    let Some(task) = task.as_mut() else {
        return std::future::pending().await;
    };
    let outcome = match (&mut task.handle).await {
        Ok(outcome) => outcome,
        Err(err) => Err(format!("menu action task failed: {err}")),
    };
    Some(MenuTaskResult {
        generation: task.generation,
        action: task.action,
        outcome,
    })
}

impl MenuRuntime {
    pub(super) fn new(active: bool) -> Self {
        Self {
            state: active.then_some(MenuState::Closed),
            decoder: MenuInputDecoder::new(),
            generation: FIRST_MENU_GENERATION,
            task: None,
        }
    }
}

impl MenuInputDecoder {
    pub(super) fn new() -> Self {
        Self {
            pending: Vec::new(),
            in_paste: false,
        }
    }

    /// Skips pasted text so it can never act as menu keys. Returns whether the
    /// whole remaining input was consumed (the paste is still open).
    fn skip_paste(&mut self, bytes: &[u8], index: &mut usize) -> bool {
        let rest = &bytes[*index..];
        if let Some(end) = rest
            .windows(MENU_PASTE_END.len())
            .position(|window| window == MENU_PASTE_END)
        {
            *index += end + MENU_PASTE_END.len();
            self.in_paste = false;
            return false;
        }
        // Keep a possible split terminator for the next read.
        let keep = rest.len().min(MENU_PASTE_END.len() - 1);
        self.pending.extend_from_slice(&rest[rest.len() - keep..]);
        *index = bytes.len();
        true
    }

    fn push(&mut self, input: &[u8]) -> Vec<MenuEvent> {
        let mut bytes = Vec::with_capacity(self.pending.len() + input.len());
        bytes.append(&mut self.pending);
        bytes.extend_from_slice(input);

        let mut events = Vec::new();
        let mut index = 0;
        while index < bytes.len() {
            if self.in_paste {
                if self.skip_paste(&bytes, &mut index) {
                    break;
                }
                continue;
            }
            let rest = &bytes[index..];
            if rest.starts_with(MENU_PASTE_START) {
                self.in_paste = true;
                index += MENU_PASTE_START.len();
                continue;
            }
            if rest.len() > 2
                && rest.len() < MENU_PASTE_START.len()
                && MENU_PASTE_START.starts_with(rest)
            {
                self.pending.extend_from_slice(rest);
                break;
            }
            let parsed = parse_menu_key(rest);
            if parsed.pending {
                self.pending.extend_from_slice(&bytes[index..]);
                break;
            }
            index += parsed.consumed;
            if let Some(key) = parsed.key {
                events.push(MenuEvent::Key(key));
            }
        }
        events
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParsedMenuKey {
    consumed: usize,
    pending: bool,
    key: Option<MenuKey>,
}

fn parse_menu_key(input: &[u8]) -> ParsedMenuKey {
    if input[0] != MENU_ESC_BYTE {
        return parse_plain_menu_key(input[0]);
    }
    if input.len() == 1 {
        return ParsedMenuKey {
            consumed: 1,
            pending: false,
            key: Some(MenuKey::Esc),
        };
    }
    if input[1] == MENU_SS3_OPEN {
        return parse_ss3_menu_key(input);
    }
    if input[1] != MENU_CSI_OPEN {
        return ParsedMenuKey {
            consumed: 1,
            pending: false,
            key: Some(MenuKey::Esc),
        };
    }
    parse_csi_menu_key(input)
}

fn parse_ss3_menu_key(input: &[u8]) -> ParsedMenuKey {
    if input.len() < MENU_SS3_REPORT_LEN {
        return ParsedMenuKey {
            consumed: 0,
            pending: true,
            key: None,
        };
    }
    if !(MENU_CSI_FINAL_START..=MENU_CSI_FINAL_END).contains(&input[MENU_CSI_PREFIX_LEN]) {
        // An SS3 final byte uses the CSI final-byte range; anything else is
        // not an SS3 final: the Escape is a lone Escape and the rest is
        // re-parsed, so a following Escape or detach byte is not swallowed.
        return ParsedMenuKey {
            consumed: 1,
            pending: false,
            key: Some(MenuKey::Esc),
        };
    }
    let key = match input[MENU_CSI_PREFIX_LEN] {
        MENU_ARROW_UP => Some(MenuKey::Up),
        MENU_ARROW_DOWN => Some(MenuKey::Down),
        _ => None,
    };
    ParsedMenuKey {
        consumed: MENU_SS3_REPORT_LEN,
        pending: false,
        key,
    }
}

fn parse_csi_menu_key(input: &[u8]) -> ParsedMenuKey {
    // The CSI body runs over ECMA-48 parameter and intermediate bytes only.
    // A byte outside the parameter range before any final byte (CR, DEL, a
    // fresh ESC, ...) aborts the sequence: only `ESC [` is consumed and the
    // rest is re-parsed, so a stray byte can no longer buffer Escape, Enter,
    // Backspace or digits indefinitely.
    let Some(body_end) = input[MENU_CSI_PREFIX_LEN..]
        .iter()
        .position(|byte| !(MENU_CSI_PARAM_START..=MENU_CSI_PARAM_END).contains(byte))
    else {
        return pending_menu_csi(input);
    };
    let body_end = body_end + MENU_CSI_PREFIX_LEN;
    let body = &input[MENU_CSI_PREFIX_LEN..body_end];
    let final_byte = input[body_end];
    let is_final = (MENU_CSI_FINAL_START..=MENU_CSI_FINAL_END).contains(&final_byte);
    if !is_final {
        return ParsedMenuKey {
            consumed: MENU_CSI_PREFIX_LEN,
            pending: false,
            key: None,
        };
    }
    let consumed = body_end + 1;
    match final_byte {
        MENU_ARROW_UP | MENU_ARROW_DOWN => {
            // Kitty event-typed arrows (`ESC [ 1 ; <mods> [ : <event> ] A`) are
            // a press, a repeat, or a release to swallow.
            if arrow_event(body) == MENU_EVENT_RELEASE {
                return ParsedMenuKey {
                    consumed,
                    pending: false,
                    key: None,
                };
            }
            ParsedMenuKey {
                consumed,
                pending: false,
                key: Some(if final_byte == MENU_ARROW_UP {
                    MenuKey::Up
                } else {
                    MenuKey::Down
                }),
            }
        }
        MENU_SGR_EVENT_FINAL | MENU_SGR_RELEASE_FINAL => {
            // A bare `ESC [ M` is a legacy mouse head, never an SGR report.
            if body.is_empty() {
                ParsedMenuKey {
                    consumed: input.len().min(MENU_LEGACY_MOUSE_REPORT_LEN),
                    pending: input.len() < MENU_LEGACY_MOUSE_REPORT_LEN,
                    key: Some(MenuKey::Mouse),
                }
            } else {
                parse_sgr_menu_mouse(input)
            }
        }
        _ => ParsedMenuKey {
            // A complete unrecognized CSI is swallowed whole: focus reports
            // (`ESC [ I/O`), colour-scheme reports and other finals must not
            // leak their parameter bytes into the menu as literal keys.
            consumed,
            pending: false,
            key: None,
        },
    }
}

fn pending_menu_csi(input: &[u8]) -> ParsedMenuKey {
    // An incomplete CSI waits for more bytes only while it can still become
    // a key report. Once it grows past the largest valid report it is
    // abandoned and re-parsed from the first parameter byte.
    if input.len() <= MENU_MAX_PENDING_CSI {
        ParsedMenuKey {
            consumed: 0,
            pending: true,
            key: None,
        }
    } else {
        ParsedMenuKey {
            consumed: MENU_CSI_PREFIX_LEN,
            pending: false,
            key: None,
        }
    }
}

fn parse_plain_menu_key(byte: u8) -> ParsedMenuKey {
    let key = match byte {
        MENU_ENTER_CR | MENU_ENTER_LF => MenuKey::Enter,
        MENU_BACKSPACE_DEL | MENU_BACKSPACE_CTRL_H => MenuKey::Backspace,
        other => MenuKey::Byte(other),
    };
    ParsedMenuKey {
        consumed: 1,
        pending: false,
        key: Some(key),
    }
}

fn parse_sgr_menu_mouse(input: &[u8]) -> ParsedMenuKey {
    let final_index = input
        .iter()
        .position(|byte| matches!(*byte, MENU_SGR_EVENT_FINAL | MENU_SGR_RELEASE_FINAL));
    ParsedMenuKey {
        consumed: final_index.map_or(0, |index| index + 1),
        pending: final_index.is_none(),
        key: Some(MenuKey::Mouse),
    }
}

#[cfg(test)]
pub(super) fn handle_menu_input_chunk(state: &mut MenuState, input: &[u8]) -> Vec<MenuEffect> {
    let mut decoder = MenuInputDecoder::new();
    handle_menu_input_chunk_with_decoder(state, &mut decoder, input).effects
}

pub(super) fn handle_menu_input_chunk_with_decoder(
    state: &mut MenuState,
    decoder: &mut MenuInputDecoder,
    input: &[u8],
) -> MenuInputOutcome {
    let mut effects = Vec::new();
    let mut changed = false;
    for event in decoder.push(input) {
        let before = state.clone();
        let (next, mut next_effects) = step(before.clone(), event);
        changed |= next != before;
        let entered_confirmation = next != before && next.is_destructive_confirmation();
        *state = next;
        effects.append(&mut next_effects);
        // A confirmation needs its own deliberate key press; bytes batched in
        // the same read (a paste or key repeat) must not confirm it.
        if entered_confirmation {
            break;
        }
    }
    MenuInputOutcome { effects, changed }
}

pub(super) async fn sync_menu_view<W>(
    menu_state: &MenuState,
    modal: &mut Option<ModalState>,
    stdout: &mut W,
) -> Result<(), CliError>
where
    W: AsyncWrite + Unpin,
{
    if let Some(modal) = modal.as_mut() {
        modal.compositor.set_overlay(menu_state.to_overlay_frame());
        if *menu_state == MenuState::Closed {
            close_modal(stdout, Some(modal)).await?;
        } else if modal.active {
            paint_modal(stdout, modal).await?;
        } else {
            open_modal(stdout, Some(modal)).await?;
        }
    }
    Ok(())
}

pub(super) fn next_menu_generation(generation: u64) -> u64 {
    generation.wrapping_add(MENU_GENERATION_STEP)
}

pub(super) fn handle_status_update(
    snapshot: AttachStatusSnapshot,
    modal: &mut Option<ModalState>,
) -> bool {
    if let Some(modal) = modal.as_mut() {
        modal.snapshot = snapshot;
        return modal.active;
    }
    false
}

pub(super) fn handle_menu_effects(effects: Vec<MenuEffect>, ctx: MenuEffectContext<'_>) {
    let MenuEffectContext {
        menu_task,
        generation,
        control,
        modal,
        stream_id,
    } = ctx;
    for effect in effects {
        match effect {
            MenuEffect::RunKill => {
                if menu_task.is_none() {
                    *menu_task = Some(spawn_menu_task(
                        generation,
                        MenuTaskAction::Kill,
                        control,
                        MenuTaskArgs::Kill,
                    ));
                }
            }
            MenuEffect::RunRemove => {
                if menu_task.is_none() {
                    *menu_task = Some(spawn_menu_task(
                        generation,
                        MenuTaskAction::Remove,
                        control,
                        MenuTaskArgs::Remove,
                    ));
                }
            }
            MenuEffect::RunNewSession => {
                if let (None, Some(modal)) = (menu_task.as_ref(), modal) {
                    let (rows, cols) = modal.compositor.grid_size();
                    *menu_task = Some(spawn_menu_task(
                        generation,
                        MenuTaskAction::NewSession,
                        control,
                        MenuTaskArgs::NewSession { cols, rows },
                    ));
                }
            }
            MenuEffect::RunRename(name) => {
                if menu_task.is_none() {
                    *menu_task = Some(spawn_menu_task(
                        generation,
                        MenuTaskAction::Rename,
                        control,
                        MenuTaskArgs::Rename { name },
                    ));
                }
            }
            MenuEffect::RunClaimOwnership => {
                if menu_task.is_none() {
                    *menu_task = Some(spawn_menu_task(
                        generation,
                        MenuTaskAction::ClaimOwnership,
                        control,
                        MenuTaskArgs::ClaimOwnership {
                            stream_id: stream_id.to_owned(),
                        },
                    ));
                }
            }
            // The caller turns a detach into a request of the attach loop.
            MenuEffect::RunDetach | MenuEffect::Close => {}
        }
    }
}

pub(super) async fn handle_menu_task_result<W>(
    result: Option<MenuTaskResult>,
    target: &Target,
    menu_task: &mut Option<MenuTask>,
    menu_state: &mut Option<MenuState>,
    modal: &mut Option<ModalState>,
    terminal: &mut Option<RawTerminal>,
    stdout: &mut W,
) -> Result<Option<AttachStreamEnd>, CliError>
where
    W: AsyncWrite + Unpin,
{
    let Some(result) = result else {
        return Ok(None);
    };
    *menu_task = None;
    if let Ok(outcome) = &result.outcome {
        match (result.action, outcome) {
            (MenuTaskAction::Kill, _) => {
                flush_output_before_restore(stdout).await;
                terminal.take();
                return Ok(Some(AttachStreamEnd::SessionStopped));
            }
            (
                MenuTaskAction::Remove,
                MenuOutcome::Removed {
                    worktrees_failed, ..
                },
            ) => {
                flush_output_before_restore(stdout).await;
                terminal.take();
                return Ok(Some(AttachStreamEnd::SessionRemoved {
                    worktrees_failed: *worktrees_failed,
                }));
            }
            _ => {}
        }
    }

    // The claim task already pushed this terminal's size to the PTY it now
    // owns; the header follows the role the task reported.
    let claimed_ownership = matches!(
        (&result.action, &result.outcome),
        (
            MenuTaskAction::ClaimOwnership,
            Ok(MenuOutcome::ClaimedOwnership { is_owner: true })
        )
    );
    if claimed_ownership {
        if let Some(modal) = modal.as_mut() {
            modal.snapshot.role = AttachRole::Owner;
        }
    }

    let Some(state) = menu_state.as_mut() else {
        log_abandoned_menu_task_result(target, &result);
        return Ok(None);
    };
    if *state == MenuState::Closed {
        // A failed stop or remove must stay visible even when its dialog was
        // dismissed; a log line alone leaves the operator believing it worked.
        if !(result.outcome.is_err()
            && matches!(result.action, MenuTaskAction::Kill | MenuTaskAction::Remove))
        {
            log_abandoned_menu_task_result(target, &result);
            return Ok(None);
        }
        *state = MenuState::Busy {
            label: "Session termination".to_owned(),
        };
    }

    let event = menu_event_from_task_outcome(result.outcome);
    let before = state.clone();
    let (next, effects) = step(before.clone(), event);
    *state = next;
    if *state != before {
        sync_menu_view(state, modal, stdout).await?;
    }
    debug_assert!(
        effects.is_empty(),
        "RPC completion events must not request new menu effects"
    );
    Ok(None)
}

fn menu_event_from_task_outcome(outcome: Result<MenuOutcome, String>) -> MenuEvent {
    match outcome {
        Ok(outcome) => MenuEvent::RpcDone(outcome),
        Err(message) => MenuEvent::RpcFailed(message),
    }
}

fn log_abandoned_menu_task_result(target: &Target, result: &MenuTaskResult) {
    match &result.outcome {
        Err(message) => {
            tracing::warn!(
                session_id = %target.session_id,
                action = result.action.as_str(),
                generation = result.generation,
                error = %message,
                "abandoned attach menu task failed"
            );
        }
        Ok(MenuOutcome::NewSession { id, .. }) => {
            tracing::info!(
                session_id = %target.session_id,
                action = result.action.as_str(),
                generation = result.generation,
                created_session_id = %id,
                "abandoned attach menu task created a session"
            );
        }
        Ok(MenuOutcome::Renamed { name }) => {
            tracing::info!(
                session_id = %target.session_id,
                action = result.action.as_str(),
                generation = result.generation,
                name = name.as_deref().unwrap_or_default(),
                name_cleared = name.is_none(),
                "abandoned attach menu task renamed the session"
            );
        }
        Ok(MenuOutcome::Killed | MenuOutcome::ClaimedOwnership { .. }) => {}
        Ok(MenuOutcome::Removed {
            worktrees_removed,
            worktrees_failed,
        }) => {
            tracing::info!(
                session_id = %target.session_id,
                action = result.action.as_str(),
                generation = result.generation,
                worktrees_removed,
                worktrees_failed,
                "abandoned attach menu task removed the session"
            );
        }
    }
}

async fn send_menu_new_session(
    client: &mut Client,
    target: &Target,
    cols: u16,
    rows: u16,
) -> Result<SessionNewResult, CliError> {
    let inspect = build_inspect_request(target)?;
    let value = client.request(&inspect).await?;
    let source: SessionInfo = protocol::tolerant::from_value(value)?;
    let params = build_menu_new_session_params(&source, cols, rows);
    client.session_new(params).await
}

/// Whether the daemon behind `client` offers `session.claim_ownership`.
///
/// The menu checks the capability before it sends the method, so a daemon that
/// predates the method reports a typed refusal in the dialog instead of an
/// unknown-method error. (#2911, review LOW)
async fn claim_ownership_supported(client: &mut Client) -> Result<bool, CliError> {
    let capabilities = client
        .host_inspect_with(HostInspectParams {
            skip_runtime_probes: Some(true),
        })
        .await?;
    Ok(capabilities.session_claim_ownership_supported)
}

/// The dialog's refusal when the daemon predates `session.claim_ownership`.
pub(super) const CLAIM_UNSUPPORTED: &str =
    "this daemon predates session.claim_ownership; update the host to take ownership";

/// Asks the daemon to make this attach stream the owner of its session.
///
/// The caller checks the capability first. A daemon that no longer holds the
/// stream answers `is_owner: false`, which leaves the dialog a viewer and
/// reports through the menu outcome.
async fn send_menu_claim_ownership(
    client: &mut Client,
    stream_id: &str,
) -> Result<SessionClaimOwnershipResult, CliError> {
    let request = request_with_params(
        method::SESSION_CLAIM_OWNERSHIP,
        &SessionClaimOwnershipParams {
            stream_id: stream_id.to_owned(),
        },
    )?;
    let value = client.request(&request).await?;
    Ok(protocol::tolerant::from_value(value)?)
}

async fn send_menu_rename(
    client: &mut Client,
    target: &Target,
    name: String,
) -> Result<SessionRenameResult, CliError> {
    let request = build_menu_rename_request(target, &name)?;
    let value = client.request(&request).await?;
    Ok(protocol::tolerant::from_value(value)?)
}

pub(super) fn spawn_menu_task(
    generation: u64,
    action: MenuTaskAction,
    control: &AttachControlContext,
    args: MenuTaskArgs,
) -> MenuTask {
    let control = control.clone();
    let handle = tokio::spawn(async move {
        let mut client = Client::connect_pinned(&control.host, &control.paths)
            .await
            .map_err(|err| err.to_string())?;
        match args {
            MenuTaskArgs::Kill => {
                send_stop(&mut client, &control.target)
                    .await
                    .map_err(|err| err.to_string())?;
                Ok(MenuOutcome::Killed)
            }
            MenuTaskArgs::Remove => {
                let removed = send_remove(&mut client, &control.target)
                    .await
                    .map_err(|err| err.to_string())?;
                Ok(MenuOutcome::Removed {
                    worktrees_removed: removed.worktrees_removed,
                    worktrees_failed: removed.worktrees_failed,
                })
            }
            MenuTaskArgs::NewSession { cols, rows } => {
                let created = send_menu_new_session(&mut client, &control.target, cols, rows)
                    .await
                    .map_err(|err| err.to_string())?;
                // The dialog cannot take an answer; it says what is off.
                let notice = created
                    .session
                    .warnings
                    .iter()
                    .find(|warning| warning.kind == SessionWarningKind::Hook)
                    .map(|warning| warning.message.clone());
                Ok(MenuOutcome::NewSession {
                    id: created.session.id.0,
                    notice,
                })
            }
            MenuTaskArgs::Rename { name } => {
                let renamed = send_menu_rename(&mut client, &control.target, name)
                    .await
                    .map_err(|err| err.to_string())?;
                Ok(MenuOutcome::Renamed {
                    name: renamed.session.name,
                })
            }
            MenuTaskArgs::ClaimOwnership { stream_id } => {
                if !claim_ownership_supported(&mut client)
                    .await
                    .map_err(|err| err.to_string())?
                {
                    return Err(CLAIM_UNSUPPORTED.to_owned());
                }
                let claimed = send_menu_claim_ownership(&mut client, &stream_id)
                    .await
                    .map_err(|err| err.to_string())?;
                if claimed.is_owner {
                    // The stream drives the PTY now, so it reports the size of
                    // the terminal that just took the session (#2911).
                    push_owned_terminal_resize(&mut client, &control.target, &stream_id).await;
                }
                Ok(MenuOutcome::ClaimedOwnership {
                    is_owner: claimed.is_owner,
                })
            }
        }
    });
    MenuTask {
        generation,
        action,
        handle,
    }
}

#[derive(Debug)]
pub(super) enum MenuTaskArgs {
    Kill,
    Remove,
    NewSession { cols: u16, rows: u16 },
    Rename { name: String },
    ClaimOwnership { stream_id: String },
}

async fn send_stop(client: &mut Client, target: &Target) -> Result<(), CliError> {
    client
        .call::<method::SessionStop>(SessionId(target.session_id.clone()))
        .await
        .map(drop)
}

/// Evicts the session through the refusing `session.remove`; consent to
/// unconfirmed cleanup is never implied by a menu keypress.
async fn send_remove(
    client: &mut Client,
    target: &Target,
) -> Result<SessionRemoveResult, CliError> {
    client
        .call::<method::SessionRemove>(SessionId(target.session_id.clone()).into())
        .await
}
