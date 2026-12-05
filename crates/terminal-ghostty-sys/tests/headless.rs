//! Hermetic tests of the safe wrapper against the prebuilt libghostty-vt
//! library named by `LIBGHOSTTY_VT_DIR` (issue #2538, scenario S6 at the sys
//! boundary). The whole file is gated on the `libghostty` feature: without it
//! the crate links nothing, so these tests do not exist either. Nothing is
//! fetched at build or test time; the library comes from
//! `scripts/build-libghostty-vt`.

#![cfg(feature = "libghostty")]

use base64::Engine as _;
use pohunek_terminal_ghostty_sys::{
    HeadlessConfig, HeadlessTerminal, FORMATTER_EXTRAS_ALL, FORMATTER_EXTRAS_ATTACH,
};

/// M14: the attach extras mask omits the palette — a repaint must not send
/// OSC 4 sets that overwrite the user's colors — while `EXTRAS_ALL` still
/// carries them for callers that want the full state.
#[test]
fn the_attach_repaint_extras_omit_the_palette() {
    let mut terminal =
        HeadlessTerminal::new(&HeadlessConfig::default(), 24, 80).expect("the terminal inits");
    terminal.feed(b"hello\r\n");
    let attach = terminal
        .format_vt(true, false, FORMATTER_EXTRAS_ATTACH)
        .expect("the attach repaint formats");
    assert!(
        !attach.windows(4).any(|window| window == b"\x1b]4;"),
        "the attach repaint carries no OSC 4 palette set"
    );
    let full = terminal
        .format_vt(true, false, FORMATTER_EXTRAS_ALL)
        .expect("the full repaint formats");
    assert!(
        full.windows(4).any(|window| window == b"\x1b]4;"),
        "EXTRAS_ALL still restores the palette"
    );
}

/// S6: an OSC 52 clipboard flood is answered with a bounded record — one
/// counter plus the decoded size of the last write, never one entry per
/// write — and every write is denied. A `?` read request records nothing.
#[test]
fn an_osc52_flood_is_recorded_as_a_bounded_counter() {
    const WRITES: usize = 4096;
    const PAYLOAD_BYTES: usize = 1024;
    let payload = base64::engine::general_purpose::STANDARD.encode([b'x'; PAYLOAD_BYTES]);
    let mut terminal =
        HeadlessTerminal::new(&HeadlessConfig::default(), 24, 80).expect("the terminal inits");
    assert_eq!(terminal.clipboard_write_count(), 0);
    assert_eq!(terminal.last_clipboard_write_bytes(), 0);
    for _ in 0..WRITES {
        let sequence = format!("\x1b]52;c;{payload}\x07");
        terminal.feed(sequence.as_bytes());
    }
    terminal.feed(b"\x1b]52;c;?\x07");
    assert_eq!(
        terminal.clipboard_write_count(),
        WRITES,
        "every OSC 52 write is counted"
    );
    assert_eq!(
        terminal.last_clipboard_write_bytes(),
        PAYLOAD_BYTES,
        "the last write's decoded size is recorded"
    );
}

/// The default history limit is the resize reader's budget: a terminal that
/// is shrunk to a few rows and grown back shows every row again, so a client
/// that attaches with a small window and a later large one loses no output.
#[test]
fn a_row_shrink_and_grow_restores_the_rows_with_the_default_limit() {
    const ROWS: u16 = 200;
    let mut terminal =
        HeadlessTerminal::new(&HeadlessConfig::default(), ROWS, 120).expect("the terminal inits");
    let screen: Vec<String> = (1..=ROWS).map(|row| format!("row-{row:03}")).collect();
    terminal.feed(screen.join("\r\n").as_bytes());
    let before = terminal.visible_text().expect("the text reads");
    terminal.resize(2, 120).expect("the shrink applies");
    terminal.resize(ROWS, 120).expect("the grow applies");
    assert_eq!(
        terminal.visible_text().expect("the text reads"),
        before,
        "the rows the shrink pushed into history come back on the grow"
    );
}

/// The default limit bounds the history a flood leaves behind: far below what
/// the 8 MiB limit of the spike retains for the same output.
#[test]
fn the_default_limit_bounds_the_retained_history() {
    const SPIKE_SCROLLBACK_BYTES: usize = 8 * 1024 * 1024;
    let flood = |config: &HeadlessConfig| {
        let mut terminal = HeadlessTerminal::new(config, 24, 80).expect("the terminal inits");
        let line = format!("{}\r\n", "x".repeat(78));
        for _ in 0..50_000 {
            terminal.feed(line.as_bytes());
        }
        terminal.scrollback_rows().expect("the rows read")
    };
    let default_rows = flood(&HeadlessConfig::default());
    let spike_rows = flood(&HeadlessConfig {
        scrollback_max_bytes: SPIKE_SCROLLBACK_BYTES,
        ..HeadlessConfig::default()
    });
    assert!(default_rows > 0, "resize needs some history");
    assert!(
        default_rows * 4 < spike_rows,
        "the default retains {default_rows} rows, the 8 MiB limit {spike_rows}"
    );
}

/// The two text views of one terminal: `visible_text` covers the active
/// screen rows only (the `session.screen` definition), `format_plain` is the
/// history view and still contains the scrolled-off rows.
#[test]
fn visible_text_is_the_active_rows_and_format_plain_the_history() {
    let mut terminal =
        HeadlessTerminal::new(&HeadlessConfig::default(), 4, 20).expect("the terminal inits");
    for index in 0..50 {
        let line = format!("line-{index:02}\r\n");
        terminal.feed(line.as_bytes());
    }
    let visible = terminal.visible_text().expect("the active text reads");
    assert!(
        visible.contains("line-49"),
        "the last line is on the active screen: {visible:?}"
    );
    assert!(
        !visible.contains("line-00"),
        "scrolled-off rows are not in visible_text: {visible:?}"
    );
    // One cell's text is far below 32 bytes; 4 bytes per UTF-8 code point is
    // the safety margin on top.
    assert!(
        visible.len() <= 4 * (20 * 128 + 1),
        "visible_text of {} bytes is bounded by the 4x20 active screen",
        visible.len()
    );
    let history = String::from_utf8_lossy(&terminal.format_plain().expect("the history formats"))
        .into_owned();
    assert!(
        history.contains("line-00"),
        "format_plain keeps the history view"
    );
}

/// The attach repaint formatter: `format_vt` replays the retained history,
/// `format_vt_active` only the active screen rows.
#[test]
fn format_vt_active_leaves_out_the_history_rows() {
    let mut terminal =
        HeadlessTerminal::new(&HeadlessConfig::default(), 4, 20).expect("the terminal inits");
    for index in 0..50 {
        let line = format!("line-{index:02}\r\n");
        terminal.feed(line.as_bytes());
    }
    let full = terminal
        .format_vt(true, false, FORMATTER_EXTRAS_ATTACH)
        .expect("the full repaint formats");
    let active = terminal
        .format_vt_active(true, false, FORMATTER_EXTRAS_ATTACH)
        .expect("the active repaint formats");
    let full = String::from_utf8_lossy(&full);
    let active = String::from_utf8_lossy(&active);
    assert!(
        full.contains("line-00"),
        "format_vt keeps the history: {full:?}"
    );
    assert!(
        !active.contains("line-00") && !active.contains("line-45"),
        "scrolled-off rows are not in the active repaint: {active:?}"
    );
    assert!(
        active.contains("line-49"),
        "the last line is on the active screen: {active:?}"
    );
    assert!(active.len() < full.len());
}

/// S6: malformed escape sequences and a kitty APC are parsed without
/// aborting, and the terminal keeps reporting a usable screen afterwards.
#[test]
fn malformed_sequences_do_not_abort_the_terminal() {
    let mut terminal =
        HeadlessTerminal::new(&HeadlessConfig::default(), 24, 80).expect("the terminal inits");
    terminal.feed(b"\x1b[12;34\x1b]8;;https://example.com\x07link\x1b[?8m\x1b_Ga=1;i=1\x1b\\");
    terminal.feed(b"still alive\r\n");
    // An unterminated OSC swallows what follows it, so it goes last.
    terminal.feed(b"\x1b]52;c;not base64!\x07\x1b[99999999999999999999H\x1b]0;unterminated");
    assert_eq!(terminal.size().expect("the size reads"), (24, 80));
    let text = terminal.format_plain().expect("the text formats");
    let text = String::from_utf8_lossy(&text);
    assert!(
        text.contains("still alive"),
        "the terminal still parses plain output: {text:?}"
    );
}
