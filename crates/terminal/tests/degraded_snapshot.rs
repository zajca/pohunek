//! The degraded error snapshot at the public `TerminalTracker` boundary
//! (issue #2593 finding 8): after a resize, `degraded_snapshot` reports the
//! post-resize size and carries the same `CSI 2J CSI H` clear the repaints
//! carry (issue #2538 M13), so an attach on a degraded snapshot still wipes
//! the client screen.

// Rust guideline compliant 2026-11-28

use pohunek_terminal::{ModelKind, TerminalTracker};

#[test]
fn the_degraded_snapshot_clears_the_screen_and_reports_the_post_resize_size() {
    let mut tracker = TerminalTracker::with_model(ModelKind::Vt100, 24, 80);
    tracker.resize(10, 40);
    let snapshot = tracker.degraded_snapshot(7);
    assert_eq!(snapshot.watermark, 7);
    assert_eq!(
        (snapshot.rows, snapshot.cols),
        (10, 40),
        "the degraded snapshot reports the post-resize size, not the initial one"
    );
    assert!(
        snapshot
            .ansi
            .windows(b"\x1b[2J\x1b[H".len())
            .any(|window| window == b"\x1b[2J\x1b[H"),
        "the degraded repaint carries the CSI 2J CSI H clear: {:?}",
        String::from_utf8_lossy(&snapshot.ansi)
    );
    assert!(
        snapshot.visible_text.is_empty(),
        "the degraded snapshot carries no screen text"
    );
}
