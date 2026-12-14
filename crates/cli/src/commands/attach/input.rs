//! Routes local terminal input to the attach stream or the menu.

// Rust guideline compliant 2026-12-07

use super::menu::{
    handle_menu_effects, handle_menu_input_chunk_with_decoder, next_menu_generation,
    sync_menu_view, MenuEffectContext, MenuInputDecoder, MenuRuntime, ModalState,
};
use super::reconnect::AttachStreamEnd;
use super::shortcut::{MenuInputMode, Shortcut, ShortcutDecoder};
use super::terminal::RawTerminal;
use super::AttachControlContext;
use crate::client::Client;
use crate::error::CliError;
use pohunek_terminal::{MenuEffect, MenuState};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::time;

/// Terminal input queued for an attach stream whose program does not read. The
/// loop reads no further stdin beyond it, so a detach shortcut typed behind
/// more than this many unread bytes is seen only once the stream takes input.
const PENDING_STDIN_LIMIT_BYTES: usize = 1024 * 1024;

/// Maximum ambiguity delay for a split terminal shortcut sequence.
///
/// Physical stdin is local, so bytes from one key report normally arrive in a
/// single read. Twenty-five milliseconds still accommodates a split CSI-u
/// report without making a standalone Escape key perceptibly sluggish.
const SHORTCUT_SEQUENCE_TIMEOUT: Duration = Duration::from_millis(25);

/// Terminal input routed to the attach stream and not yet written to it.
///
/// The attach loop writes it from an arm of its own, so the daemon's output
/// keeps being shown while a paste waits for the program to read it. It keeps
/// reading stdin while the queue holds fewer than [`PENDING_STDIN_LIMIT_BYTES`],
/// so a detach shortcut typed behind an unread paste is seen; the detach drops
/// what the stream did not take.
#[derive(Debug, Default)]
pub(super) struct PendingStreamInput {
    pub(super) bytes: Vec<u8>,
    /// Stdin ended: the stream's write half shuts down once `bytes` is written.
    pub(super) closing: bool,
    /// The stream's write half was shut down; the attach ends when the daemon
    /// closes the stream after delivering the input.
    pub(super) shut_down: bool,
    /// The detach shortcut was typed: the loop writes what the stream takes
    /// without waiting, drops the rest and sends the detach request.
    pub(super) detaching: bool,
}

impl PendingStreamInput {
    /// Whether the attach loop reads the next terminal input.
    pub(super) fn accepts_stdin(&self) -> bool {
        self.bytes.len() < PENDING_STDIN_LIMIT_BYTES && !self.closing && !self.detaching
    }

    /// Drops the `written` bytes the attach stream took from the queue.
    pub(super) fn take_written(&mut self, written: usize) -> Result<(), CliError> {
        if written == 0 {
            return Err(CliError::Io(std::io::ErrorKind::WriteZero.into()));
        }
        self.bytes.drain(..written);
        Ok(())
    }
}

#[derive(Debug)]
pub(super) struct StdinInputContext<'a, O> {
    pub(super) stream_input: &'a mut PendingStreamInput,
    pub(super) stdout: &'a mut O,
    pub(super) client: &'a mut Client,
    pub(super) stream_id: &'a str,
    pub(super) terminal: &'a mut Option<RawTerminal>,
    pub(super) modal: &'a mut Option<ModalState>,
    pub(super) menu: &'a mut MenuRuntime,
    pub(super) shortcuts: &'a mut ShortcutDecoder,
    pub(super) shortcut_deadline: &'a mut Option<time::Instant>,
    pub(super) control: &'a AttachControlContext,
}

impl<O> StdinInputContext<'_, O> {
    fn reborrow(&mut self) -> StdinInputContext<'_, O> {
        StdinInputContext {
            stream_input: self.stream_input,
            stdout: self.stdout,
            client: self.client,
            stream_id: self.stream_id,
            terminal: self.terminal,
            modal: self.modal,
            menu: self.menu,
            shortcuts: self.shortcuts,
            shortcut_deadline: self.shortcut_deadline,
            control: self.control,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StdinEvent {
    Input(usize),
    ShortcutTimeout,
}

pub(super) fn update_shortcut_deadline(
    decoder: &ShortcutDecoder,
    deadline: &mut Option<time::Instant>,
) {
    if decoder.has_pending() {
        *deadline = Some(time::Instant::now() + SHORTCUT_SEQUENCE_TIMEOUT);
    } else {
        *deadline = None;
    }
}

pub(super) async fn read_stdin_event<R>(
    stdin: &mut R,
    buffer: &mut [u8],
    shortcut_deadline: Option<time::Instant>,
) -> std::io::Result<StdinEvent>
where
    R: AsyncRead + Unpin,
{
    let Some(deadline) = shortcut_deadline else {
        return stdin.read(buffer).await.map(StdinEvent::Input);
    };
    tokio::select! {
        read = stdin.read(buffer) => read.map(StdinEvent::Input),
        () = time::sleep_until(deadline) => Ok(StdinEvent::ShortcutTimeout),
    }
}

pub(super) async fn handle_stdin_input<O>(
    input: &[u8],
    mut ctx: StdinInputContext<'_, O>,
) -> Result<Option<AttachStreamEnd>, CliError>
where
    O: AsyncWrite + Unpin,
{
    let menu_mode = match ctx.menu.state.as_ref() {
        None => MenuInputMode::Unavailable,
        Some(MenuState::Closed) => MenuInputMode::Closed,
        Some(_) => MenuInputMode::Open,
    };
    let decoded = ctx.shortcuts.push(input, menu_mode);
    update_shortcut_deadline(ctx.shortcuts, ctx.shortcut_deadline);

    if let Some(shortcut) = decoded.shortcut {
        // Process only the prefix before the first local shortcut. Its suffix
        // is intentionally discarded to preserve the historical behavior.
        if let Some(end) = route_stdin_input(&decoded.bytes, ctx.reborrow()).await? {
            return Ok(Some(end));
        }
        if ctx.stream_input.detaching {
            // A detach chosen in the menu ends the attach before the shortcut.
            return Ok(None);
        }
        match shortcut {
            Shortcut::Detach => {
                // The attach loop writes what the stream takes of the input
                // typed before the shortcut, drops the rest and sends the
                // detach request.
                ctx.stream_input.detaching = true;
                return Ok(None);
            }
            Shortcut::Menu => {
                ctx.menu.generation = next_menu_generation(ctx.menu.generation);
                ctx.menu.decoder = MenuInputDecoder::new();
                ctx.shortcuts.clear_pending_releases();
                if let Some(state) = ctx.menu.state.as_mut() {
                    *state = MenuState::open_root();
                    sync_menu_view(state, ctx.modal, ctx.stdout).await?;
                }
                return Ok(None);
            }
        }
    }

    route_stdin_input(&decoded.bytes, ctx).await
}

async fn route_stdin_input<O>(
    input: &[u8],
    ctx: StdinInputContext<'_, O>,
) -> Result<Option<AttachStreamEnd>, CliError>
where
    O: AsyncWrite + Unpin,
{
    if input.is_empty() {
        return Ok(None);
    }

    if let Some(state) = ctx
        .menu
        .state
        .as_mut()
        .filter(|state| **state != MenuState::Closed)
    {
        let outcome = handle_menu_input_chunk_with_decoder(state, &mut ctx.menu.decoder, input);
        if outcome.changed {
            sync_menu_view(state, ctx.modal, ctx.stdout).await?;
        }
        if outcome
            .effects
            .iter()
            .any(|effect| matches!(effect, MenuEffect::RunDetach))
        {
            // The loop detaches the way the shortcut does, dropping the input
            // the stream did not take and reporting how much.
            ctx.stream_input.detaching = true;
            return Ok(None);
        }
        handle_menu_effects(
            outcome.effects,
            MenuEffectContext {
                menu_task: &mut ctx.menu.task,
                generation: ctx.menu.generation,
                control: ctx.control,
                modal: ctx.modal.as_ref(),
                stream_id: ctx.stream_id,
            },
        );
        return Ok(None);
    }

    ctx.stream_input.bytes.extend_from_slice(input);
    Ok(None)
}

pub(super) async fn handle_stdin_read<O>(
    bytes_read: usize,
    buffer: &mut [u8],
    mut ctx: StdinInputContext<'_, O>,
) -> Result<Option<AttachStreamEnd>, CliError>
where
    O: AsyncWrite + Unpin,
{
    if bytes_read == 0 {
        *ctx.shortcut_deadline = None;
        let pending = ctx.shortcuts.flush();
        if let Some(end) = route_stdin_input(&pending, ctx.reborrow()).await? {
            return Ok(Some(end));
        }
        ctx.stream_input.closing = true;
        return Ok(None);
    }
    handle_stdin_input(&buffer[..bytes_read], ctx).await
}

pub(super) async fn flush_shortcut_input<O>(
    ctx: StdinInputContext<'_, O>,
) -> Result<Option<AttachStreamEnd>, CliError>
where
    O: AsyncWrite + Unpin,
{
    *ctx.shortcut_deadline = None;
    let pending = ctx.shortcuts.flush();
    route_stdin_input(&pending, ctx).await
}

pub(super) async fn handle_stdin_event<O>(
    event: StdinEvent,
    buffer: &mut [u8],
    ctx: StdinInputContext<'_, O>,
) -> Result<Option<AttachStreamEnd>, CliError>
where
    O: AsyncWrite + Unpin,
{
    match event {
        StdinEvent::Input(bytes_read) => handle_stdin_read(bytes_read, buffer, ctx).await,
        StdinEvent::ShortcutTimeout => flush_shortcut_input(ctx).await,
    }
}
