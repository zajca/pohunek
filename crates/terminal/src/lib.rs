//! Terminal screen modeling shared by the pohunek daemon and CLI.
//!
//! Two concerns live here so the daemon and CLI share one screen model
//! instead of drifting copies:
//!
//! - [`ScreenTracker`] scrapes visible text and agent prompt/rule structure from
//!   a PTY byte stream; the daemon uses it for activity detection, reading
//!   every region of one evaluation from a single scrape through [`lines`].
//! - [`Compositor`] shadows raw attach output and temporarily draws the session
//!   menu without sacrificing native terminal scrollback between menu opens.
//!
//! [`TerminalTracker`] runs one of two screen backends (issue #2538): the
//! pure-Rust `vt100` parser by default, or libghostty-vt through the
//! `libghostty` feature and `pohunek-terminal-ghostty-sys`.

#![forbid(unsafe_code)]

// Rust guideline compliant 2026-10-03

mod compositor;
#[cfg(feature = "libghostty")]
mod ghostty_screen;
pub mod lines;
mod links;
mod menu;
mod program_status;
mod query;
mod screen;
mod snapshot;
mod vt100_size;

#[doc(inline)]
pub use compositor::{Compositor, OverlayFrame, OverlayLine, MIN_ROWS};
#[doc(inline)]
pub use links::{LinkSource, ScreenLink, MAX_LINK_URL_BYTES, MAX_SCREEN_LINKS};
#[doc(inline)]
pub use menu::{step, MenuEffect, MenuEvent, MenuKey, MenuOutcome, MenuState};
pub use program_status::{
    is_valid_app as is_valid_program_status_app, parse_payload as parse_program_status,
    strip_probe_replies, BlockedKind, ProbeGuard, ProbeSpan, ProgramState, ProgramStatusRecord,
    ProgramStatusReport, PROBE_REPLY, PROGRAM_STATUS_COMMAND,
};
pub use query::{cursor_reply, CompletedQuery, Query, ATTRIBUTES_REPLY, STATUS_REPLY};
#[doc(inline)]
pub use screen::{ScreenObservation, ScreenRegion, ScreenTracker};
pub use snapshot::{
    ModelKind, ScreenModelId, SnapshotError, TerminalSnapshot, TerminalTracker,
    CURRENT_FORMAT_VERSION,
};
pub use vt100::{MouseProtocolEncoding, MouseProtocolMode};
