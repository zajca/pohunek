//! The tracker recognizes the three basic terminal queries of a PTY child.
//!
//! Each scenario feeds real output bytes to a [`TerminalTracker`] and checks
//! exactly the queries the terminal-protocol spec names, in order. The
//! expected results come from the protocol, not from the tracker: the three
//! queries are DA1 (`CSI c`, `CSI 0 c`), DSR 5 (`CSI 5 n`) and CPR
//! (`CSI 6 n`), and nothing else completes one.

// Rust guideline compliant 2026-11-29

use pohunek_terminal::{cursor_reply, CompletedQuery, ModelKind, Query, TerminalTracker};

fn tracker() -> TerminalTracker {
    // The vt100 model keeps the scenario independent of the libghostty
    // library the default build links.
    TerminalTracker::with_model(ModelKind::Vt100, 24, 80)
}

fn kinds(queries: &[CompletedQuery]) -> Vec<Query> {
    queries.iter().map(|completed| completed.query).collect()
}

#[test]
fn the_three_basic_queries_are_recognized_in_order() {
    let mut tracker = tracker();
    let completed = tracker.feed_queries(b"prefix \x1b[c \x1b[5n \x1b[6n suffix");

    assert_eq!(
        kinds(&completed),
        vec![Query::Attributes, Query::Status, Query::Cursor],
    );
    // A second feed of the same bytes completes them again, once each.
    let completed = tracker.feed_queries(b"\x1b[c\x1b[5n\x1b[6n");
    assert_eq!(
        kinds(&completed),
        vec![Query::Attributes, Query::Status, Query::Cursor]
    );
}

#[test]
fn a_query_split_across_feeds_is_recognized_once() {
    for (sequence, at, expected) in [
        (&b"\x1b[c"[..], 1, Query::Attributes),
        (&b"\x1b[c"[..], 2, Query::Attributes),
        (&b"\x1b[5n"[..], 3, Query::Status),
        (&b"\x1b[6n"[..], 3, Query::Cursor),
    ] {
        let mut tracker = tracker();
        let completed = tracker.feed_queries(&sequence[..at]);
        assert_eq!(
            kinds(&completed),
            vec![],
            "no query before the second half of {sequence:?} @{at}"
        );
        let completed = tracker.feed_queries(&sequence[at..]);
        assert_eq!(
            kinds(&completed),
            vec![expected],
            "the completed query {sequence:?} @{at}"
        );
    }
}

#[test]
fn da1_with_the_default_parameter_is_recognized() {
    let mut tracker = tracker();
    let completed = tracker.feed_queries(b"\x1b[0c\x1b[c");

    assert_eq!(
        kinds(&completed),
        vec![Query::Attributes, Query::Attributes]
    );
}

#[test]
fn other_csi_sequences_are_not_queries() {
    let mut tracker = tracker();
    // SGR colour, cursor movement, a private mode, and the DEC private
    // query forms no screen model answers for a detached program.
    let completed = tracker.feed_queries(
        b"\x1b[38;5;196m\x1b[2;4H\x1b[?1049h\x1b[?6n\x1b[?c\x1b[7n\x1b[55n\x1b[50;6n",
    );

    assert!(completed.is_empty());
}

#[test]
fn a_query_after_an_interrupted_sequence_is_recognized() {
    let mut tracker = tracker();
    // An ESC inside a CSI restarts a sequence; CAN and SUB abort it. Both
    // must leave the tracker ready for the query that follows.
    for interrupt in [&b"\x1b["[..], b"\x1b[1;\x18", b"\x1b[1;\x1a"] {
        tracker.feed_queries(interrupt);
        let completed = tracker.feed_queries(b"\x1b[6n");
        assert_eq!(kinds(&completed), vec![Query::Cursor], "{interrupt:?}");
    }
}

#[test]
fn a_cursor_query_carries_the_cursor_at_the_query() {
    // The program positions the cursor at 2;5, prints one character (now at
    // 2;6, one based), asks for the position and then prints more, all in
    // one burst. The query must be answered from where it was asked.
    let mut tracker = tracker();
    let completed = tracker.feed_queries(b"\x1b[2;5Hx\x1b[6nDUMP:");

    assert_eq!(kinds(&completed), vec![Query::Cursor]);
    assert_eq!(completed[0].cursor, Some((1, 5)));
    assert_eq!(
        cursor_reply(completed[0].cursor.expect("the cursor at the query")),
        b"\x1b[2;6R".to_vec(),
    );
    // The home position reads as CPR 1;1, what a real terminal answers.
    assert_eq!(cursor_reply((0, 0)), b"\x1b[1;1R".to_vec());
}

#[test]
fn a_status_query_carries_no_cursor() {
    let mut tracker = tracker();
    let completed = tracker.feed_queries(b"\x1b[5n");

    assert_eq!(completed[0].cursor, None);
}
