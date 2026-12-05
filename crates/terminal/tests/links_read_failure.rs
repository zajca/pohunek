//! A failed libghostty read reaches the caller of `TerminalTracker::links` as
//! an error: never a panic, never a list that silently lacks links (issue
//! #2723).
//!
//! No input makes a libghostty read fail, so the scenarios arm the sys crate's
//! test-only read fault. Each one sweeps the fault across every read of the
//! operation instead of naming a read count: the fault starts after `allowed`
//! successful reads, so the sweep fails each read position in turn.

// Rust guideline compliant 2026-12-05

#![cfg(feature = "libghostty")]

use pohunek_terminal::{LinkSource, ModelKind, ScreenLink, TerminalTracker, MAX_LINK_URL_BYTES};
use pohunek_terminal_ghostty_sys::fault;

/// Upper bound of the sweep; the operations under test read a few hundred
/// times on the screens below, so reaching it means the sweep never ended.
const SWEEP_LIMIT: u32 = 5_000;

const OUTPUT: &str = "\x1b]8;;http://osc.test/o\x1b\\anchor\x1b]8;;\x1b\\ http://text.test/t\r\n";

/// Disarms the read fault when the scenario ends, however it ends.
struct ArmedFault;

impl ArmedFault {
    fn after(allowed: u32) -> Self {
        fault::fail_reads_after(allowed);
        Self
    }
}

impl Drop for ArmedFault {
    fn drop(&mut self) {
        fault::clear_read_fault();
    }
}

fn link(url: &str, source: LinkSource, row: u16, col: u16) -> ScreenLink {
    ScreenLink {
        url: url.to_owned(),
        source,
        row,
        col,
    }
}

fn expected_links() -> Vec<ScreenLink> {
    vec![
        link("http://osc.test/o", LinkSource::Osc8, 0, 0),
        link("http://text.test/t", LinkSource::Text, 0, 7),
    ]
}

fn tracker_with_output() -> TerminalTracker {
    let mut tracker = TerminalTracker::with_model(ModelKind::Libghostty, 5, 40);
    tracker.feed(OUTPUT.as_bytes());
    tracker
}

#[test]
fn links_reports_a_failed_read_at_every_read_position_and_is_whole_again_once_reads_work() {
    let tracker = tracker_with_output();
    assert_eq!(
        tracker.links(MAX_LINK_URL_BYTES).expect("links read"),
        expected_links(),
        "the unfaulted baseline"
    );

    let mut first_success = None;
    for allowed in 0..SWEEP_LIMIT {
        let fault = ArmedFault::after(allowed);
        let result = tracker.links(MAX_LINK_URL_BYTES);
        drop(fault);
        match result {
            Err(error) => assert!(
                error.to_string().contains("libghostty"),
                "the error names the failed backend: {error}"
            ),
            Ok(links) => {
                assert_eq!(
                    links,
                    expected_links(),
                    "a read that succeeds yields the whole list, never a partial one"
                );
                first_success = Some(allowed);
                break;
            }
        }
    }
    let first_success = first_success.expect("the sweep ends once every read is allowed");
    assert!(
        first_success > 5,
        "links reads every row, so the sweep failed more than the first few reads: {first_success}"
    );
}

#[test]
fn a_read_that_fails_while_an_anchor_is_recorded_makes_links_report_it_until_the_record_is_rebuilt()
{
    let mut first_success = None;
    for allowed in 0..SWEEP_LIMIT {
        let mut tracker = TerminalTracker::with_model(ModelKind::Libghostty, 5, 40);
        let fault = ArmedFault::after(allowed);
        tracker.feed(OUTPUT.as_bytes());
        drop(fault);

        let result = tracker.links(MAX_LINK_URL_BYTES);
        if let Ok(links) = result {
            assert_eq!(
                links,
                expected_links(),
                "an unfaulted record reports the whole list"
            );
            first_success = Some(allowed);
            break;
        }
        // The fault is disarmed, yet the incomplete record keeps reporting.
        assert!(
            tracker.links(MAX_LINK_URL_BYTES).is_err(),
            "the failure is latched, not a one-off (allowed {allowed})"
        );
        // The screen itself stays readable.
        tracker
            .try_snapshot(0)
            .expect("the screen itself stays readable");

        // A resize rebuilds the record from nothing: the anchor is gone, the
        // text link on the screen is not.
        tracker.resize(5, 40);
        let after_resize = tracker
            .links(MAX_LINK_URL_BYTES)
            .expect("a resize clears the latched failure");
        assert!(
            after_resize
                .iter()
                .all(|link| link.source == LinkSource::Text),
            "no OSC 8 anchor survives the rebuilt record: {after_resize:?}"
        );
    }
    assert!(
        first_success.is_some_and(|allowed| allowed > 0),
        "the sweep failed at least the first read of the anchor apply"
    );
}
