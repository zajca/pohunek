//! Raw terminal mode, terminal size and resize handling.

// Rust guideline compliant 2026-12-07

use super::menu::{close_modal, MenuRuntime, ModalState};
use super::requests::build_resize_request;
use super::resume::{restore_terminal_output_modes, ATTACH_TERMINAL_MODE_CLEANUP};
use super::status::shutdown_status_updates;
use super::status::StatusUpdates;
use super::OUTPUT_FLUSH_BEFORE_RESTORE_TIMEOUT;
use crate::client::Client;
use crate::error::CliError;
use crate::target::Target;
use pohunek_terminal::MenuState;
use protocol::TerminalDimensions;
use std::os::fd::RawFd;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::signal::unix::{signal, SignalKind};
use tokio::time;

pub(super) async fn prepare_attach_terminal(
    updates: &mut Option<StatusUpdates>,
) -> Result<
    (
        Option<RawTerminal>,
        TerminalOutputGuard,
        tokio::signal::unix::Signal,
    ),
    CliError,
> {
    let terminal = match RawTerminal::enable(libc::STDIN_FILENO) {
        Ok(terminal) => terminal,
        Err(error) => {
            shutdown_status_updates(updates).await;
            return Err(error);
        }
    };
    let winch = match signal(SignalKind::window_change()) {
        Ok(winch) => winch,
        Err(error) => {
            shutdown_status_updates(updates).await;
            return Err(CliError::Io(error));
        }
    };
    // Output cleanup follows the physical output terminal independently of
    // whether stdin could enter raw mode (for example, piped stdin with a TTY
    // stdout can still receive mode-enabling agent output).
    let output = TerminalOutputGuard::new(is_tty(libc::STDOUT_FILENO));
    Ok((terminal, output, winch))
}

/// Writes as much of `queue` to `stream` as it takes without waiting and leaves
/// the rest in the queue.
pub(super) async fn write_available<W>(stream: &mut W, queue: &mut Vec<u8>) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    std::future::poll_fn(|cx| {
        while !queue.is_empty() {
            match std::pin::Pin::new(&mut *stream).poll_write(cx, queue) {
                std::task::Poll::Pending => break,
                std::task::Poll::Ready(Ok(0)) => {
                    return std::task::Poll::Ready(Err(std::io::ErrorKind::WriteZero.into()));
                }
                std::task::Poll::Ready(Ok(written)) => {
                    queue.drain(..written);
                }
                std::task::Poll::Ready(Err(error)) => return std::task::Poll::Ready(Err(error)),
            }
        }
        std::task::Poll::Ready(Ok(()))
    })
    .await
}

/// Writes the queued output before the terminal leaves raw mode, so it is not
/// processed by the restored line discipline. A write error surfaces on the
/// next write.
pub(super) async fn flush_output_before_restore<W>(stdout: &mut W)
where
    W: AsyncWrite + Unpin,
{
    let _ = time::timeout(OUTPUT_FLUSH_BEFORE_RESTORE_TIMEOUT, stdout.flush()).await;
}

/// Applies a window-size change to the shadow grid and daemon PTY.
///
/// An open modal is closed first because its background uses the old geometry.
pub(super) async fn apply_terminal_resize<W>(
    client: &mut Client,
    target: &Target,
    stream_id: &str,
    modal: &mut Option<ModalState>,
    menu: &mut MenuRuntime,
    stdout: &mut W,
) -> Result<(), CliError>
where
    W: AsyncWrite + Unpin,
{
    let Some(dimensions) = current_terminal_dimensions() else {
        return Ok(());
    };
    apply_terminal_dimensions(client, target, stream_id, modal, menu, stdout, dimensions).await
}

/// Applies known dimensions to the shadow grid and daemon PTY.
///
/// An open modal is closed first because its background uses the old geometry.
async fn apply_terminal_dimensions<W>(
    client: &mut Client,
    target: &Target,
    stream_id: &str,
    modal: &mut Option<ModalState>,
    menu: &mut MenuRuntime,
    stdout: &mut W,
    dimensions: TerminalDimensions,
) -> Result<(), CliError>
where
    W: AsyncWrite + Unpin,
{
    let cols = dimensions.cols();
    let rows = dimensions.rows();
    close_modal(stdout, modal.as_mut()).await?;
    if let Some(state) = menu.state.as_mut() {
        *state = MenuState::Closed;
    }
    if let Some(modal) = modal.as_mut() {
        modal.compositor.resize(cols, rows);
    }
    // The resize is attributed to this attach stream, so the daemon applies it
    // only when this client owns the session and refuses it otherwise.
    send_terminal_resize(client, target, stream_id, dimensions).await;
    Ok(())
}

/// Sends `dimensions` for `stream_id`, attributed to that stream.
async fn send_terminal_resize(
    client: &mut Client,
    target: &Target,
    stream_id: &str,
    dimensions: TerminalDimensions,
) {
    let cols = dimensions.cols();
    let rows = dimensions.rows();
    if let Ok(request) = build_resize_request(target, cols, rows, Some(stream_id)) {
        let _ = client.request(&request).await;
    }
}

/// Tells the daemon this terminal's size after the stream took the session.
///
/// [`apply_terminal_resize`] also resizes the shadow grid, which needs the modal
/// closed; a claim keeps the dialog (and its new `role:` row) on screen, so only
/// the daemon PTY is told, with the request attributed to the stream that now
/// owns it (#2911).
pub(super) async fn push_owned_terminal_resize(
    client: &mut Client,
    target: &Target,
    stream_id: &str,
) {
    let Some(dimensions) = current_terminal_dimensions() else {
        return;
    };
    send_terminal_resize(client, target, stream_id, dimensions).await;
}

pub(super) fn current_terminal_dimensions() -> Option<TerminalDimensions> {
    terminal_size(libc::STDOUT_FILENO)
        .and_then(|(cols, rows)| TerminalDimensions::new(cols, rows).ok())
}

pub(super) fn resize_after_signal_registration(
    initial: Option<TerminalDimensions>,
    current: Option<TerminalDimensions>,
) -> Option<TerminalDimensions> {
    current.filter(|dimensions| Some(*dimensions) != initial)
}

pub(super) async fn apply_resize_after_signal_registration<W>(
    client: &mut Client,
    target: &Target,
    stream_id: &str,
    ui: (&mut Option<ModalState>, &mut MenuRuntime, &mut W),
    initial_dimensions: Option<TerminalDimensions>,
) -> Result<(), CliError>
where
    W: AsyncWrite + Unpin,
{
    let (modal, menu, stdout) = ui;
    let Some(dimensions) =
        resize_after_signal_registration(initial_dimensions, current_terminal_dimensions())
    else {
        return Ok(());
    };
    apply_terminal_dimensions(client, target, stream_id, modal, menu, stdout, dimensions).await
}

#[derive(Debug)]
pub(crate) struct RawTerminal {
    fd: RawFd,
    original: libc::termios,
}

impl RawTerminal {
    /// Raw mode that drops the input typed ahead of it, restored on drop. A
    /// descriptor that is no terminal is left alone.
    pub(crate) fn enable_discarding_input(fd: RawFd) -> Result<Option<Self>, CliError> {
        let raw = Self::enable(fd)?;
        if raw.is_some() {
            discard_input(fd)?;
        }
        Ok(raw)
    }

    fn enable(fd: RawFd) -> Result<Option<Self>, CliError> {
        if !is_tty(fd) {
            return Ok(None);
        }

        let mut original = zeroed_termios();
        tcgetattr(fd, &mut original)?;
        let mut raw = original;
        make_raw(&mut raw);
        tcsetattr(fd, &raw)?;

        Ok(Some(Self { fd, original }))
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        let _ = tcsetattr(self.fd, &self.original);
    }
}

#[derive(Debug)]
pub(super) struct TerminalOutputGuard {
    enabled: bool,
    restored: bool,
}

impl TerminalOutputGuard {
    pub(super) const fn new(enabled: bool) -> Self {
        Self {
            enabled,
            restored: false,
        }
    }

    /// Marks the cleanup as done without writing it.
    pub(super) fn give_up(&mut self) {
        self.restored = true;
    }

    pub(super) async fn restore<W>(&mut self, writer: &mut W) -> Result<(), CliError>
    where
        W: AsyncWrite + Unpin,
    {
        if self.restored || !self.enabled {
            self.restored = true;
            return Ok(());
        }
        restore_terminal_output_modes(writer).await?;
        self.restored = true;
        Ok(())
    }
}

impl Drop for TerminalOutputGuard {
    fn drop(&mut self) {
        if self.enabled && !self.restored {
            let mut stdout = std::io::stdout().lock();
            let _ = std::io::Write::write_all(&mut stdout, ATTACH_TERMINAL_MODE_CLEANUP);
            let _ = std::io::Write::flush(&mut stdout);
        }
    }
}

#[expect(
    unsafe_code,
    reason = "calls libc::isatty, the sole way to probe a tty"
)]
pub(super) fn is_tty(fd: RawFd) -> bool {
    // SAFETY: `isatty` only reads the file descriptor value and does not require
    // any Rust-side aliasing or lifetime guarantees.
    unsafe { libc::isatty(fd) == 1 }
}

#[expect(unsafe_code, reason = "zero-initializes a plain C termios struct")]
fn zeroed_termios() -> libc::termios {
    // SAFETY: `termios` is a plain C data struct. It is immediately initialized
    // by `tcgetattr` before any field is read.
    unsafe { std::mem::zeroed() }
}

#[expect(
    unsafe_code,
    reason = "calls libc::tcgetattr to read terminal attributes"
)]
fn tcgetattr(fd: RawFd, termios: &mut libc::termios) -> Result<(), CliError> {
    // SAFETY: `termios` points to valid writable memory for the duration of the
    // call, and `fd` is checked by libc.
    if unsafe { libc::tcgetattr(fd, termios) } == -1 {
        Err(CliError::Io(std::io::Error::last_os_error()))
    } else {
        Ok(())
    }
}

#[expect(
    unsafe_code,
    reason = "calls libc::tcsetattr to apply terminal attributes"
)]
fn tcsetattr(fd: RawFd, termios: &libc::termios) -> Result<(), CliError> {
    // SAFETY: `termios` points to valid initialized memory for the duration of
    // the call, and `fd` is checked by libc.
    if unsafe { libc::tcsetattr(fd, libc::TCSANOW, termios) } == -1 {
        Err(CliError::Io(std::io::Error::last_os_error()))
    } else {
        Ok(())
    }
}

#[expect(unsafe_code, reason = "calls libc::tcflush to drop unread input")]
fn discard_input(fd: RawFd) -> Result<(), CliError> {
    // SAFETY: `tcflush` takes a descriptor libc checks and no memory.
    if unsafe { libc::tcflush(fd, libc::TCIFLUSH) } == -1 {
        Err(CliError::Io(std::io::Error::last_os_error()))
    } else {
        Ok(())
    }
}

fn make_raw(termios: &mut libc::termios) {
    termios.c_iflag &= !(libc::BRKINT | libc::ICRNL | libc::INPCK | libc::ISTRIP | libc::IXON);
    termios.c_oflag &= !libc::OPOST;
    termios.c_cflag |= libc::CS8;
    termios.c_lflag &= !(libc::ECHO | libc::ICANON | libc::IEXTEN | libc::ISIG);
    termios.c_cc[libc::VMIN] = 1;
    termios.c_cc[libc::VTIME] = 0;
}

#[expect(
    unsafe_code,
    reason = "zero-inits winsize and calls libc::ioctl(TIOCGWINSZ)"
)]
pub(super) fn terminal_size(fd: RawFd) -> Option<(u16, u16)> {
    if !is_tty(fd) {
        return None;
    }

    // SAFETY: `winsize` is a plain C data struct filled by `ioctl` before its
    // fields are read.
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    // SAFETY: `size` points to valid writable memory for the duration of the
    // call, and `fd` is checked by libc.
    if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut size) } == -1 {
        return None;
    }

    if size.ws_col == 0 || size.ws_row == 0 {
        None
    } else {
        Some((size.ws_col, size.ws_row))
    }
}
