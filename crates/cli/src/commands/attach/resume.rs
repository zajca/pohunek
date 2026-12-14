//! Keeps, resets and resumes the terminal across reconnects.

// Rust guideline compliant 2026-12-07

use super::menu::ModalState;
use super::MIN_ROWS_FOR_MENU;
use crate::error::CliError;
use tokio::io::{AsyncWrite, AsyncWriteExt};

/// Selective terminal reset emitted whenever raw attach passthrough ends.
///
/// Agent TUIs may enable these DEC modes through ordinary PTY output. Termios
/// restoration does not disable them, so an unexpected stream close would make
/// the parent shell receive mouse, focus, or paste reports as text. This reset
/// returns to the main screen and normal shell-oriented modes without using the
/// destructive full-terminal RIS sequence.
pub(super) const ATTACH_TERMINAL_MODE_CLEANUP: &[u8] = concat!(
    "\x1b[?1000l", // X10 mouse tracking.
    "\x1b[?1001l", // Mouse highlight tracking.
    "\x1b[?1002l", // Button-event mouse tracking.
    "\x1b[?1003l", // Any-event mouse tracking.
    "\x1b[?1004l", // Focus reporting.
    "\x1b[?1005l", // UTF-8 mouse coordinates.
    "\x1b[?1006l", // SGR mouse coordinates.
    "\x1b[?1015l", // urxvt mouse coordinates.
    "\x1b[?1016l", // SGR pixel mouse coordinates.
    "\x1b[?2004l", // Bracketed paste.
    "\x1b[?2026l", // Synchronized terminal updates.
    "\x1b[?1049l", // Alternate screen with saved cursor.
    "\x1b[?1047l", // Alternate screen fallback.
    "\x1b[?47l",   // Legacy alternate screen fallback.
    "\x1b[?1l",    // Normal cursor keys.
    "\x1b>",       // Normal numeric keypad.
    "\x1b[?6l",    // Absolute cursor addressing.
    "\x1b[?7h",    // Normal automatic line wrapping.
    "\x1b[r",      // Full-height scroll region.
    "\x1b[0m",     // Default character attributes.
    "\x1b[?25h",   // Visible cursor.
)
.as_bytes();

/// Writes the mode cleanup when the last stream kept the terminal for a resume
/// that never happened — the reconnect window or the attempt budget ran out —
/// so the shell never inherits the agent's modes. (#2536 R19)
pub(super) fn finish_kept_terminal() {
    use std::io::Write as _;
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(ATTACH_TERMINAL_MODE_CLEANUP);
    let _ = stdout.flush();
}

/// Whether a terminal of `rows` rows may carry a resume point across a
/// reconnect. A terminal shorter than [`MIN_ROWS_FOR_MENU`] is not tracked
/// across reconnects: its next attach starts from a snapshot and sends no
/// resume point (the stderr retry line stays as today). A non-tty output
/// (`None`) keeps the resume: bytes are applied to the pipe either way.
/// (#2536 R21)
pub(super) fn resume_allowed_for_terminal(rows: Option<u16>) -> bool {
    rows.is_none_or(|rows| rows >= MIN_ROWS_FOR_MENU)
}

/// Whether the teardown keeps the terminal (screen and modes) across a
/// reconnect: only a framed stream that ended as a plain close and still has
/// a resume point resumes, so only then is the mode cleanup withheld — it is
/// never written before a resume. (#2536 R19, review finding 2)
pub(super) fn keeps_terminal_across_reconnect(
    framed: bool,
    outcome_closed: bool,
    resume_point: bool,
) -> bool {
    framed && outcome_closed && resume_point
}

/// Resume memory a framed CLI attach carries across reconnects.
///
/// The decoder fills it from the frames it applies; the next attach presents
/// it as a resume point, so a short outage replays only the missing bytes.
#[derive(Debug, Default, Clone)]
pub(super) struct FramedResume {
    pub(super) runtime: Option<protocol::SessionRuntimeIdentity>,
    pub(super) last_offset: Option<protocol::OutputOffset>,
}

impl FramedResume {
    /// The resume point the next attach presents; `None` while the stream
    /// carried no runtime or no applied offset yet.
    pub(super) fn resume_point(&self) -> Option<protocol::AttachResumePoint> {
        let runtime = self.runtime.as_ref()?;
        let last_offset = self.last_offset?;
        protocol::AttachResumePoint::new(
            runtime.worker_instance_id().to_owned(),
            runtime.runtime_generation(),
            last_offset,
        )
        .ok()
    }
}

pub(super) async fn restore_terminal_output_modes<W>(writer: &mut W) -> Result<(), CliError>
where
    W: AsyncWrite + Unpin,
{
    writer.write_all(ATTACH_TERMINAL_MODE_CLEANUP).await?;
    writer.flush().await?;
    Ok(())
}

/// Arming state of the mode reset that belongs in front of a repaint.
///
/// A repaint carries a screen, not modes: it switches keypad, cursor keys and
/// bracketed paste on by itself, changes the mouse protocol only when it
/// differs from the default, and enters the alternate screen but never leaves
/// it. A mode the stream turned off inside a range a `Gap` dropped therefore
/// stays on, so the reset goes in front of the repaint. Only in front of its
/// first fragment: a repaint arrives as several frames over several reads and a
/// reset between them would switch off the modes its first frames just set.
#[derive(Debug)]
pub(super) struct RepaintModes {
    /// The terminal may carry modes this stream's output set.
    at_risk: bool,
    /// A reset already precedes the fragment of the repaint in flight.
    reset_issued: bool,
    /// A fragment of the repaint in flight already arrived.
    in_repaint: bool,
}

impl RepaintModes {
    /// Starts the bookkeeping of one stream. Only a terminal the previous
    /// stream kept carries modes before this stream wrote its first byte.
    pub(super) fn new(kept_terminal: bool) -> Self {
        Self {
            at_risk: kept_terminal,
            reset_issued: false,
            in_repaint: false,
        }
    }

    /// Whether the next fragment opens a repaint instead of continuing one.
    ///
    /// A repaint redraws the screen from scratch, so the shadow grid restarts
    /// with its first fragment; a continuation fragment carries the rest of the
    /// same screen and must not throw away what the first one applied.
    pub(super) fn starts_repaint(&self) -> bool {
        !self.in_repaint
    }

    /// Bytes applied to the terminal may have set modes.
    pub(super) fn output_applied(&mut self) {
        self.at_risk = true;
    }

    /// The stream dropped a range; the off-switches it held are gone, so the
    /// repaint that follows resets again.
    ///
    /// A `Gap` also ends the repaint in flight: the worker abandons the
    /// snapshot it was yielding and starts a new one, so the fragment that
    /// follows opens a repaint instead of continuing the abandoned one.
    pub(super) fn gap(&mut self) {
        self.reset_issued = false;
        self.in_repaint = false;
    }

    /// Writes the reset in front of a repaint fragment when the repaint needs
    /// one; `complete` tells whether the fragment ends the repaint.
    ///
    /// An open menu paints its own screen and buffers the fragment for replay
    /// at `close_modal`, so the reset joins that buffer ahead of the payload
    /// instead of landing on the terminal under the dialog.
    pub(super) async fn repaint<W>(
        &mut self,
        modal: &mut Option<ModalState>,
        writer: &mut W,
        complete: bool,
    ) -> Result<(), CliError>
    where
        W: AsyncWrite + Unpin,
    {
        if self.at_risk && !self.reset_issued {
            if let Some(modal) = modal.as_mut().filter(|modal| modal.active) {
                modal
                    .pending_output
                    .extend_from_slice(ATTACH_TERMINAL_MODE_CLEANUP);
            } else {
                restore_terminal_output_modes(writer).await?;
            }
        }
        // The repaint's own frames set modes as well, and a complete one lets
        // the next repaint of the stream reset again.
        self.at_risk = true;
        self.reset_issued = !complete;
        self.in_repaint = !complete;
        Ok(())
    }
}
