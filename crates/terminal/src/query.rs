//! The terminal queries a program asks its terminal, and the replies to them.
//!
//! A program running in a session asks its terminal for the primary device
//! attributes (DA1, `CSI c`), the operator status (DSR 5, `CSI 5 n`) and the
//! cursor position (CPR, `CSI 6 n`) and waits for the reply. While no client
//! is attached, the worker answers these three (issue #2535); the replies
//! below are the only sequences it ever writes for a query. Everything else a
//! program asks stays unanswered while detached, and is forwarded unchanged
//! once a client is attached.

// Rust guideline compliant 2026-11-29

/// The queries the tracker recognizes in a PTY's output.
///
/// Only the ANSI forms are recognized: `CSI c`, `CSI 0 c`, `CSI 5 n` and
/// `CSI 6 n`. The DEC private forms (`CSI ? ... c`, `CSI ? 6 n`) carry no
/// parameter the worker's screen model can answer safely, so they are not
/// queries here and stay unanswered while detached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Query {
    /// Primary device attributes (DA1), asked by `CSI c` or `CSI 0 c`.
    Attributes,
    /// Device status report 5, the operator status, asked by `CSI 5 n`.
    Status,
    /// Cursor position report, asked by `CSI 6 n`.
    Cursor,
}

/// The reply to [`Query::Attributes`]: `CSI ? 62 c`.
///
/// A deliberately conservative identity: a VT200-class terminal with no
/// optional DEC feature. Every real terminal claims this level or a newer one
/// (Ghostty answers `CSI ? 62 ; 22 ; 52 c`, xterm a VT420-class set), and a
/// program reads its finer capabilities from `TERM`, so claiming no feature
/// cannot steer a program into something the session's screen does not
/// deliver. Adding a parameter here is a behaviour change for every detached
/// program and needs an owner decision.
pub const ATTRIBUTES_REPLY: &[u8] = b"\x1b[?62c";

/// The reply to [`Query::Status`]: `CSI 0 n`, "no malfunction".
///
/// The answer every terminal sends for DSR 5 when it is working; there is no
/// other useful status the worker could report.
pub const STATUS_REPLY: &[u8] = b"\x1b[0n";

/// One completed terminal query of a feed, with the answer inputs ready.
///
/// A cursor query carries the tracked cursor at the query, not at the end of
/// the feed: the bytes a program prints after the query must not move the
/// position the answer reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompletedQuery {
    /// The query that completed.
    pub query: Query,
    /// The tracked cursor at the query, when the query asks for the cursor
    /// and the backend read succeeded.
    pub cursor: Option<(u16, u16)>,
    /// Stream offset just after the query's final byte. Replies are written
    /// in this order, so a program that asks several things in one burst
    /// reads the answers in the order it asked, like on a real terminal.
    pub end: u64,
}

/// Composes the reply to [`Query::Cursor`]: `CSI <row> ; <col> R`.
///
/// `cursor` is the tracker's zero-based position; CPR is one-based, so both
/// coordinates are shifted by one. A position beyond the 16-bit CPR encoding
/// cannot occur in a session, so the shift saturates instead of panicking.
#[must_use]
pub fn cursor_reply(cursor: (u16, u16)) -> Vec<u8> {
    let (row, col) = cursor;
    let row = row.saturating_add(1);
    let col = col.saturating_add(1);
    format!("\x1b[{row};{col}R").into_bytes()
}
