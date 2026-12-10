//! The detection manifest rule key `skip_state_update` (issue #61).
//!
//! A rule that marks a viewer overlay wins by priority like any rule, but while
//! it wins the detector keeps the previous state. The scenarios feed screens to
//! a detector on a virtual clock; the package scenario reads a descriptor
//! archive through the function `package.install` validates it with.

// Rust guideline compliant 2026-12-10

use std::sync::Arc;
use std::time::{Duration, Instant};

use package::{build_archive, read_archive, ArchiveEntry, Limits};
use pohunek_daemon::agent::host::{descriptor_from_archive, InputReadiness};
use pohunek_daemon::detect::{
    ActivityTransition, DetectionConfig, Detector, DetectorConfig, Manifest,
};
use protocol::{AgentActivity, StateSource};

const ROWS: u16 = 24;
const COLUMNS: u16 = 100;
const STEP: Duration = Duration::from_millis(10);
const SETTLE_STEP: Duration = Duration::from_millis(100);
const SETTLE_TICKS: u32 = 12;
/// Far beyond every scenario, so no candidate publishes on the cap.
const NEVER: Duration = Duration::from_secs(3600);
/// The `app` of the record scenario's `[program_status]` table.
const APP: &str = "viewer-app";

/// An idle prompt, an approval dialog and a transcript viewer that outranks
/// both and keeps the previous state.
const VIEWER_MANIFEST: &str = r#"
[[rules]]
id = "prompt"
state = "idle"
priority = 300
region = "whole_recent"
contains = ["ask anything"]

[[rules]]
id = "approval"
state = "blocked"
priority = 980
region = "whole_recent"
visible_blocker = true
contains = ["approve this action"]

[[rules]]
id = "viewer"
state = "working"
priority = 990
region = "whole_recent"
skip_state_update = true
contains = ["transcript viewer"]
"#;

/// A viewer that displays `idle`: the winner must still be no idle evidence.
const IDLE_VIEWER_MANIFEST: &str = r#"
[[rules]]
id = "prompt"
state = "idle"
priority = 300
region = "whole_recent"
contains = ["ask anything"]

[[rules]]
id = "viewer"
state = "idle"
priority = 990
region = "whole_recent"
skip_state_update = true
contains = ["transcript viewer"]
"#;

struct Harness {
    detector: Detector,
    now: Instant,
}

impl Harness {
    fn new(manifest: &str, confirmations: usize, readiness: InputReadiness) -> Self {
        let manifest = Manifest::parse_str(manifest).expect("the manifest parses");
        let now = Instant::now();
        let config = DetectorConfig {
            launch_name: None,
            runtime_version: None,
            gate_waived: false,
            detection: DetectionConfig {
                recheck_after: SETTLE_STEP,
                confirmations,
                cap: NEVER,
                stable_visible_refresh: NEVER,
                startup_grace: Duration::ZERO,
            },
            manifest: Some(Arc::new(manifest)),
            input_readiness: readiness,
        };
        let mut detector = Detector::new(ROWS, COLUMNS, now, config);
        detector.finish_initial_input();
        Self { detector, now }
    }

    /// Clears the screen and draws `lines`.
    fn draw(&mut self, lines: &[&str]) -> Vec<ActivityTransition> {
        let mut bytes = b"\x1b[2J\x1b[H".to_vec();
        bytes.extend_from_slice(lines.join("\r\n").as_bytes());
        self.feed(&bytes)
    }

    fn feed(&mut self, bytes: &[u8]) -> Vec<ActivityTransition> {
        self.now += STEP;
        self.detector.feed(self.now, bytes)
    }

    /// One tick one recheck window later.
    fn tick(&mut self) -> Vec<ActivityTransition> {
        self.now += SETTLE_STEP;
        self.detector.tick(self.now)
    }

    fn settle(&mut self) -> Vec<ActivityTransition> {
        (0..SETTLE_TICKS).flat_map(|_| self.tick()).collect()
    }

    /// Draws `lines`, settles, and returns every transition on the way.
    fn draw_and_settle(&mut self, lines: &[&str]) -> Vec<ActivityTransition> {
        let mut transitions = self.draw(lines);
        transitions.extend(self.settle());
        transitions
    }
}

fn activities(transitions: &[ActivityTransition]) -> Vec<AgentActivity> {
    transitions
        .iter()
        .map(|transition| transition.activity)
        .collect()
}

/// A streaming viewer, and a repaint of its unchanged frame, keep the idle
/// state: the bytes are no process fallback.
#[test]
fn a_streaming_viewer_keeps_the_previous_idle() {
    let mut harness = Harness::new(VIEWER_MANIFEST, 1, InputReadiness::ScreenIdle);
    let settled = harness.draw_and_settle(&["ask anything"]);
    assert_eq!(activities(&settled).last(), Some(&AgentActivity::Idle));

    let mut during = Vec::new();
    for line in 0..5 {
        let text = format!("row {line} of the stream");
        during.extend(harness.draw(&["transcript viewer", &text]));
        during.extend(harness.tick());
    }
    // The viewer's frame is repainted without a change of its text.
    during.extend(harness.feed(b"\x1b[H"));
    during.extend(harness.settle());
    assert_eq!(
        activities(&during),
        Vec::<AgentActivity>::new(),
        "a viewer publishes no state"
    );

    // Closing the viewer reads the screen again.
    let after = harness.draw_and_settle(&["ask anything"]);
    assert!(
        after
            .iter()
            .all(|transition| transition.activity == AgentActivity::Idle),
        "{after:?}"
    );
}

/// A pending candidate neither resets nor confirms while a viewer is open, so
/// the observations from before the viewer still count.
#[test]
fn a_pending_blocked_candidate_survives_a_viewer() {
    let mut harness = Harness::new(VIEWER_MANIFEST, 3, InputReadiness::ScreenIdle);
    let settled = harness.draw_and_settle(&["ask anything"]);
    assert_eq!(activities(&settled).last(), Some(&AgentActivity::Idle));

    // Two of the three confirmations.
    let first = harness.draw(&["approve this action?"]);
    let second = harness.tick();
    assert_eq!(activities(&first), Vec::<AgentActivity>::new());
    assert_eq!(activities(&second), Vec::<AgentActivity>::new());

    let mut during = Vec::new();
    for line in 0..4 {
        let text = format!("row {line}");
        during.extend(harness.draw(&["transcript viewer", &text]));
        during.extend(harness.tick());
    }
    assert_eq!(activities(&during), Vec::<AgentActivity>::new());

    // The dialog returns: its third observation publishes at once.
    let third = harness.draw(&["approve this action?"]);
    assert_eq!(activities(&third), vec![AgentActivity::Blocked]);
}

/// A held program-status record is the program's own state, so a viewer does
/// not hide it.
#[test]
fn a_held_record_still_publishes_under_a_viewer() {
    let manifest = format!("{VIEWER_MANIFEST}\n[program_status]\napp = \"{APP}\"\n");
    let mut harness = Harness::new(&manifest, 1, InputReadiness::ScreenIdle);
    let settled = harness.draw_and_settle(&["ask anything"]);
    assert_eq!(activities(&settled).last(), Some(&AgentActivity::Idle));

    let opened = harness.draw_and_settle(&["transcript viewer", "row"]);
    assert_eq!(activities(&opened), Vec::<AgentActivity>::new());

    let record = format!("\x1b]7501;state=working:app={APP}\x1b\\");
    let mut published = harness.feed(record.as_bytes());
    published.extend(harness.settle());
    let working = published
        .iter()
        .find(|transition| transition.activity == AgentActivity::Working)
        .unwrap_or_else(|| panic!("the record publishes working: {published:?}"));
    assert_eq!(working.source, StateSource::OscProgress);
}

/// A viewer winner is no idle evidence, whatever state it displays.
#[test]
fn a_viewer_never_releases_manifest_idle_input() {
    let mut harness = Harness::new(IDLE_VIEWER_MANIFEST, 1, InputReadiness::ScreenIdle);
    harness.draw(&["ask anything"]);
    assert!(
        harness.detector.input_ready(),
        "the prompt is idle evidence"
    );

    harness.draw(&["transcript viewer", "ask anything"]);
    assert!(
        !harness.detector.input_ready(),
        "the viewer outranks the prompt and is no evidence"
    );

    harness.draw(&["ask anything"]);
    assert!(harness.detector.input_ready());
}

/// A manifest whose only idle rule is a viewer has no idle evidence to offer.
#[test]
fn a_viewer_is_not_an_idle_rule() {
    let manifest = Manifest::parse_str(
        r#"
        [[rules]]
        id = "viewer"
        state = "idle"
        priority = 1
        region = "whole_recent"
        skip_state_update = true
        contains = "transcript viewer"
        "#,
    )
    .expect("the manifest parses");
    assert!(!manifest.has_screen_idle_rule());
    assert!(!manifest.has_manifest_idle_rule());
}

fn rule(index: usize, flags: &str) -> String {
    format!(
        "[[rules]]\nid = \"rule-{index}\"\nstate = \"idle\"\npriority = {index}\nregion = \"whole_recent\"\ncontains = \"x\"\n{flags}\n"
    )
}

/// The key parses as a bool, conflicts with the flags that assert state, and
/// leaves the rule budget as it was.
#[test]
fn parser_accepts_rejects_and_budgets() {
    let accepted = |flags: &str| Manifest::parse_str(&rule(0, flags));
    accepted("skip_state_update = true").expect("the key parses");
    accepted("skip_state_update = false").expect("an explicit false is the same as absent");
    accepted("skip_state_update = false\nvisible_blocker = true")
        .expect("a false flag conflicts with nothing");

    let conflict = accepted("skip_state_update = true\nvisible_blocker = true")
        .expect_err("a rule cannot withhold and assert");
    assert!(
        conflict.to_string().contains("cannot both withhold"),
        "{conflict}"
    );
    let with_status = format!(
        "[program_status]\napp = \"{APP}\"\n{}",
        rule(
            0,
            "skip_state_update = true\noverrides_program_status = true"
        )
    );
    let conflict = Manifest::parse_str(&with_status).expect_err("overrides conflicts too");
    assert!(
        conflict.to_string().contains("cannot both withhold"),
        "{conflict}"
    );
    accepted("skip_state_update = \"yes\"").expect_err("the key is a bool");

    let flagged = |count: usize| {
        (0..count)
            .map(|index| rule(index, "skip_state_update = true"))
            .collect::<String>()
    };
    Manifest::parse_str(&flagged(128)).expect("128 flagged rules fit the rule budget");
    let over = Manifest::parse_str(&flagged(129)).expect_err("129 rules exceed the budget");
    assert!(over.to_string().contains("129 rules"), "{over}");
}

const SKIP_DESCRIPTOR: &str = r#"schema = 1
id = "acme.runtime.pi"
version = "1.0.0"
runtime_api = 1
@REQUIRES@
[runtime]
id = "pi"
name = "Pi"
program = "/bin/sh"
args = ["--model", "fast"]
detect_manifest = "detect.toml"
prompt_arg = true

[input]
bracketed_paste = false
submit_delay_ms = 0
text_policy = "unrestricted"

[resume]
supported = true
reference_kind = "id"
args = ["--session", "{reference}"]

[fork]
supported = true
args = ["--fork", "{reference}"]

[native_reference]
strategy = "assigned"
launch_args = ["--session-id", "{reference}"]

[native_reference.existence]
check = "none"
"#;

fn package_entries(requires: &str) -> Vec<ArchiveEntry> {
    vec![
        ArchiveEntry {
            path: "runtime.toml".to_owned(),
            contents: SKIP_DESCRIPTOR.replace("@REQUIRES@", requires).into_bytes(),
            executable: false,
        },
        ArchiveEntry {
            path: "detect.toml".to_owned(),
            contents: VIEWER_MANIFEST.as_bytes().to_vec(),
            executable: false,
        },
    ]
}

/// A package whose manifest sets the key installs only when it requires the
/// feature, the way a core that does not know the key refuses it.
#[test]
fn a_package_without_the_feature_is_refused() {
    let verdict = |requires: &str| {
        let entries = package_entries(requires);
        let bytes = build_archive(&entries, &Limits::DEFAULT).expect("the archive builds");
        let digest = read_archive(&bytes, &Limits::DEFAULT)
            .expect("the archive reads")
            .digest()
            .clone();
        descriptor_from_archive(&entries, &digest)
    };

    let refused = verdict("").expect_err("the key needs its feature");
    assert!(
        refused.to_string().contains("detect-skip-state-v1"),
        "{refused}"
    );
    verdict("requires = [\"detect-skip-state-v1\"]")
        .expect("the descriptor that requires the feature installs");
}
