//! Recorded PTY traces replayed through `ScreenTracker::feed_observed`, the
//! seam the detector's pending-startup and live output paths drive.
//!
//! Every `crates/terminal/tests/fixtures/*.trace` file (the `PHTRACE` format
//! `screen_backend.rs` reads) is replayed chunk by chunk. The observed grid must
//! match a plain `feed` replay, and the observer must run only when the grid
//! text changed. Nothing here sleeps.

// Rust guideline compliant 2026-12-09

use pohunek_terminal::ScreenTracker;
use pohunek_test_support::workspace_root;

/// First seven bytes of every trace file.
const MAGIC: &[u8; 7] = b"PHTRACE";
/// The trace format version this reader accepts.
const VERSION: u16 = 1;
/// Record tag of an `Output` record.
const TAG_OUTPUT: u8 = 1;
/// Record tag of a `Resize` record.
const TAG_RESIZE: u8 = 2;
/// Largest row or column count a trace may declare.
const MAX_DIMENSION: u16 = 500;
/// Fixture directory relative to the workspace root.
const FIXTURE_DIR: &str = "crates/terminal/tests/fixtures";
/// Agent fixtures that must stay committed next to the generic ones.
const AGENT_FIXTURES: [&str; 3] = ["codex.trace", "hermes.trace", "pi.trace"];

#[derive(Debug, Clone, PartialEq, Eq)]
enum Record {
    Output(Vec<u8>),
    Resize { rows: u16, cols: u16 },
}

#[derive(Debug)]
struct Trace {
    rows: u16,
    cols: u16,
    records: Vec<Record>,
}

/// Cursor over the trace bytes that panics with the failing offset.
struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn take(&mut self, len: usize, part: &str) -> &[u8] {
        let end = self.at + len;
        assert!(
            end <= self.bytes.len(),
            "trace ends inside {part} at {}",
            self.at
        );
        let slice = &self.bytes[self.at..end];
        self.at = end;
        slice
    }

    fn u16(&mut self, part: &str) -> u16 {
        u16::from_le_bytes(self.take(2, part).try_into().expect("two bytes"))
    }

    fn u32(&mut self, part: &str) -> u32 {
        u32::from_le_bytes(self.take(4, part).try_into().expect("four bytes"))
    }
}

fn parse_trace(bytes: &[u8]) -> Trace {
    let mut reader = Reader { bytes, at: 0 };
    assert_eq!(reader.take(MAGIC.len(), "the magic"), MAGIC, "bad magic");
    assert_eq!(reader.u16("the version"), VERSION, "unsupported version");
    let rows = reader.u16("the rows");
    let cols = reader.u16("the cols");
    assert!((1..=MAX_DIMENSION).contains(&rows) && (1..=MAX_DIMENSION).contains(&cols));
    let mut records = Vec::new();
    while reader.at < bytes.len() {
        let start = reader.at;
        records.push(match reader.take(1, "a record tag")[0] {
            TAG_OUTPUT => {
                let len = reader.u32("an output length") as usize;
                Record::Output(reader.take(len, "an output record").to_vec())
            }
            TAG_RESIZE => Record::Resize {
                rows: reader.u16("a resize record"),
                cols: reader.u16("a resize record"),
            },
            tag => panic!("unknown record tag {tag} at {start}"),
        });
    }
    Trace {
        rows,
        cols,
        records,
    }
}

/// The committed traces, sorted by file name.
fn fixture_traces() -> Vec<(String, Trace)> {
    let dir = workspace_root().join(FIXTURE_DIR);
    let mut out = Vec::new();
    for entry in std::fs::read_dir(&dir).expect("the fixture directory reads") {
        let path = entry.expect("a fixture entry").path();
        if path.extension().is_some_and(|ext| ext == "trace") {
            let name = path
                .file_name()
                .expect("a file name")
                .to_string_lossy()
                .into_owned();
            let bytes = std::fs::read(&path).expect("a fixture reads");
            out.push((name, parse_trace(&bytes)));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// What one observed replay produced.
struct Replay {
    tracker: ScreenTracker,
    /// Visible lines the observer saw, one entry per observer call.
    observed: Vec<Vec<String>>,
    /// Observer calls that reported a positive-width print.
    drew: usize,
}

fn replay_observed(trace: &Trace) -> Replay {
    let mut tracker = ScreenTracker::new(trace.rows, trace.cols);
    let mut observed = Vec::new();
    let mut drew = 0;
    for record in &trace.records {
        match record {
            Record::Output(bytes) => {
                tracker.feed_observed(bytes, &mut |screen, observation| {
                    observed.push(screen.visible_lines());
                    drew += usize::from(observation.drew_chars);
                });
            }
            Record::Resize { rows, cols } => tracker.resize(*rows, *cols),
        }
    }
    Replay {
        tracker,
        observed,
        drew,
    }
}

fn replay_plain(trace: &Trace) -> ScreenTracker {
    let mut tracker = ScreenTracker::new(trace.rows, trace.cols);
    for record in &trace.records {
        match record {
            Record::Output(bytes) => {
                tracker.feed(bytes);
            }
            Record::Resize { rows, cols } => tracker.resize(*rows, *cols),
        }
    }
    tracker
}

fn text(lines: &[String]) -> String {
    lines.join("\n")
}

/// Every fixture: the observed replay leaves the same grid as a plain replay,
/// the observer runs at least once, and a trace that prints reports a draw.
#[test]
fn every_fixture_replays_through_feed_observed_like_a_plain_feed() {
    let traces = fixture_traces();
    for agent in AGENT_FIXTURES {
        assert!(
            traces.iter().any(|(name, _)| name == agent),
            "{agent} must stay committed"
        );
    }
    for (name, trace) in &traces {
        let observed = replay_observed(trace);
        let plain = replay_plain(trace);
        assert_eq!(
            observed.tracker.visible_lines(),
            plain.visible_lines(),
            "{name}: feed_observed changed the grid the plain feed produces"
        );
        assert_eq!(
            observed.tracker.bracketed_paste(),
            plain.bracketed_paste(),
            "{name}: bracketed paste state diverged"
        );
        assert!(
            !observed.observed.is_empty(),
            "{name}: the observer never ran"
        );
        assert!(observed.drew > 0, "{name}: no print was reported");
    }
}

/// The synthetic agent traces end on the screens the detector keys on.
#[test]
fn agent_traces_end_on_their_expected_screens() {
    let traces = fixture_traces();
    for (agent, expected) in [
        ("codex.trace", "Done. Tests pass."),
        ("hermes.trace", "Files: a.txt b.txt"),
        ("pi.trace", "Done: hello from pi"),
    ] {
        let (_, trace) = traces
            .iter()
            .find(|(name, _)| name == agent)
            .unwrap_or_else(|| panic!("{agent} is committed"));
        let screen = text(&replay_observed(trace).tracker.visible_lines());
        assert!(
            screen.contains(expected),
            "{agent}: the final screen lacks {expected:?}:\n{screen}"
        );
    }
}

/// Feeds one chunk and appends the screen text of every observer call to `seen`.
fn feed_and_collect(tracker: &mut ScreenTracker, bytes: &[u8], seen: &mut Vec<String>) {
    tracker.feed_observed(bytes, &mut |screen: &ScreenTracker, _| {
        seen.push(text(&screen.visible_lines()));
    });
}

/// Regression: entering the alternate screen reports the main-screen text
/// before the buffer switch hides it, and an OSC title alone reports nothing.
#[test]
fn alternate_screen_entry_is_observed_before_the_switch_hides_the_prompt() {
    let mut tracker = ScreenTracker::new(4, 40);
    let mut seen = Vec::new();

    feed_and_collect(&mut tracker, b"\x1b]0;synthetic title\x07", &mut seen);
    assert!(seen.is_empty(), "an OSC title changes no grid text");

    feed_and_collect(&mut tracker, b"main prompt> ", &mut seen);
    feed_and_collect(&mut tracker, b"\x1b[?1049h", &mut seen);
    feed_and_collect(&mut tracker, b"alt content", &mut seen);

    assert!(
        seen.iter().any(|screen| screen.contains("main prompt>")),
        "the main-screen prompt was never observed: {seen:?}"
    );
    let last = seen.last().expect("an observation after the switch");
    assert!(last.contains("alt content") && !last.contains("main prompt>"));
}

/// Regression: an escape sequence split across two chunks is one control to
/// the observer, so the text it erases is still observed first.
#[test]
fn a_control_split_across_chunks_still_observes_the_text_before_it() {
    let mut tracker = ScreenTracker::new(3, 20);
    let mut seen = Vec::new();

    feed_and_collect(&mut tracker, b"before\x1b[", &mut seen);
    feed_and_collect(&mut tracker, b"2Jafter", &mut seen);

    assert!(
        seen.iter().any(|screen| screen.contains("before")),
        "text erased by the split clear was never observed: {seen:?}"
    );
    assert!(tracker
        .visible_lines()
        .iter()
        .any(|line| line.contains("after")));
}
