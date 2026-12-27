//! Program-status and background-terminal tests for the official Codex runtime
//! package, including the opt-in real-Codex program-status scenarios (moved out
//! of `codex_package.rs` for the file-size ratchet, #2702).

use super::*;

#[test]
fn program_status_records_keep_root_records_in_order_without_repeats() {
    let raw = b"x\x1b]7501;?\x07\x1b]7501;state=working:app=codex\x1b\\\
        \x1b]7501;state=working:app=codex\x07\x1b]7501;state=blocked:app=codex:kind=permission\x1b\\\
        \x1b]7501;state=idle:id=child1:app=codex\x07\x1b]7501;state=bogus\x07\
        \x1b]7501;state=done:app=codex\x07\x1b]7501;state=clear\x07\x1b]7501;state=idle:app=co";
    assert_eq!(
        capture::program_status_records(raw),
        [
            "app=codex:state=working",
            "app=codex:state=blocked:kind=permission",
            "app=codex:state=done",
            "clear",
        ]
    );
}

#[test]
fn a_program_status_golden_is_written_one_record_per_line() {
    let directory = pohunek_test_support::tempdir().expect("tempdir");
    capture::write_program_status(
        directory.path(),
        "sample",
        b"\x1b]7501;state=idle:app=codex\x07",
    );
    let text = fs::read_to_string(directory.path().join("sample.program-status")).expect("golden");
    assert_eq!(text, "app=codex:state=idle\n");
}

/// File of the screens directory that records whether Codex entered the
/// alternate screen during the capture run (`true` or `false`). The extension
/// keeps it out of the screen fixtures, which are the `.txt` files.
pub(super) const ALTERNATE_SCREEN_FACT: &str = "alternate-screen.fact";

#[test]
fn codex_enters_the_alternate_screen() {
    let fact = fs::read_to_string(
        workspace_root()
            .join(SCREENS_DIR)
            .join(ALTERNATE_SCREEN_FACT),
    )
    .expect("read the alternate-screen fact");
    assert_eq!(
        fact, "true\n",
        "the capture run saw Codex enter the alternate screen"
    );
}

/// Variable naming the directory the capture test writes to.
pub(super) const CAPTURE_VARIABLE: &str = "POHUNEK_CODEX_CAPTURE_DIR";

/// Most raw output bytes one `session output` page returns.
pub(super) const OUTPUT_PAGE_BYTES: &str = "65536";

/// How long a resized screen is given to redraw before it is read, in
/// milliseconds.
pub(super) const REDRAW_PAUSE_MS: u64 = 700;

/// Footer text of the working row: the interrupt hint.
pub(super) const WORKING_ROW_MARK: &str = "to interrupt)";

/// Text of the footer Codex shows while a background terminal runs.
pub(super) const BACKGROUND_FOOTER_MARK: &str = "background terminal";

// Program-status (OSC 7501) arbitration over screens captured from a real
// Codex. Time is a virtual `Instant`: nothing here sleeps.

/// Virtual time between two evidence steps.
const STEP: Duration = Duration::from_millis(10);

/// Virtual time the debounce needs to confirm an idle or blocked candidate.
const SETTLE_STEP: Duration = Duration::from_millis(100);

/// Settling ticks after which every debounced candidate has published.
const SETTLE_TICKS: u32 = 12;

/// Directory of the background-terminal captures.
const BACKGROUND_SCREENS_DIR: &str = "compat/codex/screens/background";

/// A detector over the package manifest and a virtual clock.
struct ProgramStatusRun {
    detector: Detector,
    now: Instant,
    published: Vec<(AgentActivity, StateSource)>,
}

impl ProgramStatusRun {
    fn new(columns: u16) -> Self {
        let now = Instant::now();
        let definition = installed_definition();
        let mut detector = detector_for(definition.manifest(), now, columns);
        detector.finish_initial_input();
        Self {
            detector,
            now,
            published: Vec::new(),
        }
    }

    fn note(&mut self, seen: Vec<ActivityTransition>) {
        for transition in seen {
            let change = (transition.activity, transition.source);
            if self.published.last() != Some(&change) {
                self.published.push(change);
            }
        }
    }

    fn settle(&mut self) {
        for _ in 0..SETTLE_TICKS {
            self.now += SETTLE_STEP;
            let seen = self.detector.tick(self.now);
            self.note(seen);
        }
    }

    /// Feeds one chunk and lets the debounce settle.
    fn feed(&mut self, bytes: &[u8]) -> &mut Self {
        self.now += STEP;
        let seen = self.detector.feed(self.now, bytes);
        self.note(seen);
        self.settle();
        self
    }

    /// Feeds a root record of Codex.
    fn record(&mut self, state: &str) -> &mut Self {
        self.feed(format!("\x1b]7501;state={state}:app=codex\x1b\\").as_bytes())
    }

    /// The activity and source of the latest published transition.
    fn activity(&self) -> Option<(AgentActivity, StateSource)> {
        self.published.last().copied()
    }
}

/// A captured screen of `directory`, as the terminal receives it.
fn captured_bytes(directory: &str, name: &str) -> Vec<u8> {
    let frame = load_frame(
        &workspace_root().join(directory),
        false,
        name,
        name,
        DEFAULT_COLUMNS,
    );
    frame_bytes(frame.title.as_deref(), &frame.rows)
}

const WORKING_BY_RECORD: Option<(AgentActivity, StateSource)> =
    Some((AgentActivity::Working, StateSource::OscProgress));
const IDLE_BY_RECORD: Option<(AgentActivity, StateSource)> =
    Some((AgentActivity::Idle, StateSource::OscProgress));
const BLOCKED_BY_RECORD: Option<(AgentActivity, StateSource)> =
    Some((AgentActivity::Blocked, StateSource::OscProgress));

/// The run reads working, from the title or from the record.
fn assert_working(run: &ProgramStatusRun) {
    assert_eq!(
        run.activity().map(|(activity, _source)| activity),
        Some(AgentActivity::Working),
        "{:?}",
        run.published
    );
}

/// A6: a background terminal with no turn running reads idle although the
/// record says working.
#[test]
fn a_background_terminal_after_the_turn_reads_idle_although_the_record_works() {
    let mut run = ProgramStatusRun::new(DEFAULT_COLUMNS);
    run.feed(&captured_bytes(
        BACKGROUND_SCREENS_DIR,
        "background_terminal",
    ))
    .record("working");
    assert_eq!(
        run.activity(),
        Some((AgentActivity::Idle, StateSource::Screen)),
        "{:?}",
        run.published
    );
}

/// A6 at every captured width: the footer is truncated, not wrapped.
#[test]
fn the_background_terminal_footer_overrides_the_record_at_every_captured_width() {
    for columns in capture::CAPTURE_WIDTHS {
        let mut run = ProgramStatusRun::new(columns);
        run.feed(&captured_bytes(
            &format!("{BACKGROUND_SCREENS_DIR}/widths"),
            &format!("background_terminal_w{columns}"),
        ))
        .record("working");
        assert_eq!(
            run.activity(),
            Some((AgentActivity::Idle, StateSource::Screen)),
            "{columns} columns: {:?}",
            run.published
        );
    }
}

/// A7: during a turn the working row and the braille title keep the record's
/// working, although the same footer is on screen.
#[test]
fn a_turn_with_a_background_terminal_footer_stays_working() {
    let mut run = ProgramStatusRun::new(DEFAULT_COLUMNS);
    run.feed(&captured_bytes(
        BACKGROUND_SCREENS_DIR,
        "background_terminal_early",
    ))
    .record("working");
    assert_working(&run);
}

/// A7 without the title animation: the working row alone, with an idle title,
/// is not a background-only state.
#[test]
fn the_working_row_keeps_working_when_the_title_does_not_animate() {
    let frame = load_frame(
        &workspace_root().join(BACKGROUND_SCREENS_DIR),
        false,
        "background_terminal_early",
        "background_terminal_early",
        DEFAULT_COLUMNS,
    );
    let mut run = ProgramStatusRun::new(DEFAULT_COLUMNS);
    run.feed(&frame_bytes(Some("work"), &frame.rows))
        .record("working");
    assert_eq!(run.activity(), WORKING_BY_RECORD, "{:?}", run.published);
}

/// A8 and A10: Enter written and not yet acknowledged, or an active goal
/// between turns, shows an idle title, no row and no footer. The record's
/// working stands.
#[test]
fn a_working_record_over_an_idle_composer_reads_working() {
    let mut run = ProgramStatusRun::new(DEFAULT_COLUMNS);
    run.feed(&captured_bytes(SCREENS_DIR, "idle"))
        .record("working");
    assert_eq!(run.activity(), WORKING_BY_RECORD, "{:?}", run.published);
}

/// A1/A4/A9: done, then idle after a key press, is one idle reading; a stale
/// spinner title does not outrank a held done.
#[test]
fn done_and_idle_records_read_idle_and_beat_a_stale_spinner_title() {
    let mut run = ProgramStatusRun::new(DEFAULT_COLUMNS);
    run.feed(&captured_bytes(SCREENS_DIR, "working_stream"))
        .record("working");
    assert_working(&run);
    run.record("done");
    assert_eq!(run.activity(), IDLE_BY_RECORD, "{:?}", run.published);
    let after_done = run.published.len();
    run.record("idle");
    assert_eq!(
        run.published.len(),
        after_done,
        "done followed by idle is no transition: {:?}",
        run.published
    );
}

/// A2: a visible startup dialog beats a non-blocked record.
#[test]
fn a_visible_dialog_beats_a_working_or_idle_record() {
    for state in ["working", "idle"] {
        let mut run = ProgramStatusRun::new(DEFAULT_COLUMNS);
        run.feed(&captured_bytes(PREVIOUS_SCREENS_DIR, "trust"))
            .record(state);
        assert_eq!(
            run.activity(),
            Some((AgentActivity::Blocked, StateSource::Screen)),
            "{state}: {:?}",
            run.published
        );
    }
}

/// A3: a blocked record blocks over an idle screen.
#[test]
fn a_blocked_record_blocks_over_an_idle_screen() {
    let mut run = ProgramStatusRun::new(DEFAULT_COLUMNS);
    run.feed(&captured_bytes(SCREENS_DIR, "idle"))
        .feed(b"\x1b]7501;state=blocked:app=codex:kind=permission\x1b\\");
    run.settle();
    assert_eq!(run.activity(), BLOCKED_BY_RECORD, "{:?}", run.published);
}

/// A5: a weak blocker in the transcript does not hide a working record.
#[test]
fn a_weak_blocker_in_the_transcript_does_not_hide_a_working_record() {
    let mut rows = load_frame(
        &workspace_root().join(SCREENS_DIR),
        false,
        "working_stream",
        "working_stream",
        DEFAULT_COLUMNS,
    )
    .rows;
    rows[4] = "  Proceed with the migration? [y/n]".to_owned();
    let mut run = ProgramStatusRun::new(DEFAULT_COLUMNS);
    run.feed(&frame_bytes(Some("work"), &rows))
        .record("working");
    assert_eq!(run.activity(), WORKING_BY_RECORD, "{:?}", run.published);
}

/// The row that tells a turn from a background-only footer never appears on
/// the idle or after-turn captures, at any width of either release set.
#[test]
fn the_background_terminal_override_never_fires_on_a_screen_without_the_footer() {
    for frame in top_level_frames().into_iter().chain(width_frames()) {
        if !matches!(frame.meaning(), Meaning::Idle) {
            continue;
        }
        let mut run = ProgramStatusRun::new(frame.columns);
        run.feed(&frame_bytes(frame.title.as_deref(), &frame.rows))
            .record("working");
        assert_eq!(
            run.activity(),
            WORKING_BY_RECORD,
            "{}: {:?}",
            frame.name,
            run.published
        );
    }
}

/// A footer line next to the working row of a running turn is no
/// background-only state: the row's elapsed-time group gates the override off.
#[test]
fn a_footer_line_next_to_the_working_row_does_not_override_the_record() {
    let mut rows = load_frame(
        &workspace_root().join(SCREENS_DIR),
        false,
        "working_early",
        "working_early",
        DEFAULT_COLUMNS,
    )
    .rows;
    assert!(
        rows.iter().any(|row| row.contains(WORKING_ROW_MARK)),
        "the capture shows the working row: {rows:#?}"
    );
    rows.insert(
        rows.len() - 3,
        "  1 background terminal running \u{b7} /ps to view \u{b7} /stop to close".to_owned(),
    );
    let mut run = ProgramStatusRun::new(DEFAULT_COLUMNS);
    run.feed(&frame_bytes(Some("work"), &rows))
        .record("working");
    assert_eq!(run.activity(), WORKING_BY_RECORD, "{:?}", run.published);
}

/// The root records of the session's retained output so far.
async fn program_status_of(fixture: &Fixture, id: &str) -> Vec<String> {
    capture::program_status_records(&fixture.raw_output(id).await)
}

/// A waited input: `session input --until <activity>`.
async fn input_until(fixture: &Fixture, id: &str, text: &str, activity: &str) -> Value {
    let (code, sent) = fixture
        .harness
        .json(&[
            "session",
            "input",
            id,
            text,
            "--until",
            activity,
            "--timeout",
            WAIT_SLICE_MS,
        ])
        .await;
    assert_eq!(code, 0, "{sent}");
    sent["ok"].clone()
}

/// A real Codex 0.164.0 reports a held turn, a settled turn, a tool approval
/// and a background terminal through OSC 7501, and the package reads them: a
/// waited input sees working from the record, a permission prompt is blocked,
/// a background terminal after the turn reads idle, and a stopped session
/// keeps no working reading.
#[tokio::test]
#[ignore = "needs a real `codex` on PATH; run with POHUNEK_CODEX_E2E=1 and --ignored"]
async fn a_real_codex_is_read_through_program_status() {
    require_real_codex();
    let fixture = Fixture::start().await;

    let id = fixture.new_session("program-status").await["id"]
        .as_str()
        .expect("session id")
        .to_owned();
    fixture.wait_activity(&id, "idle").await;

    let working = input_until(
        &fixture,
        &id,
        &format!("{} {PROMPT}", responses_stub::HOLD_MARKER),
        "working",
    )
    .await;
    assert_eq!(working["activity"], "working", "{working}");
    fixture.wait_screen_line(&id, WORKING_ROW_MARK).await;
    assert!(
        program_status_of(&fixture, &id)
            .await
            .last()
            .is_some_and(|record| record == "app=codex:state=working"),
        "the record says working while the turn is held"
    );
    fixture.stub.open_gate();
    fixture.wait_activity(&id, "idle").await;
    let records = program_status_of(&fixture, &id).await;
    assert!(
        records
            .last()
            .is_some_and(|record| record == "app=codex:state=done" || record.ends_with("idle")),
        "the turn ends with done or idle: {records:?}"
    );

    fixture
        .input(&id, &format!("{} run it", responses_stub::APPROVAL_MARKER))
        .await;
    let blocked = fixture.wait_activity(&id, "blocked").await;
    assert!(
        program_status_of(&fixture, &id)
            .await
            .iter()
            .any(|record| record == "app=codex:state=blocked:kind=permission"),
        "the record says blocked for a permission prompt: {blocked}"
    );
    fixture.stop(&id).await;

    fixture.run_commands_unsandboxed();
    let id = fixture.new_session("background").await["id"]
        .as_str()
        .expect("session id")
        .to_owned();
    fixture.wait_activity(&id, "idle").await;
    input_until(
        &fixture,
        &id,
        &format!("{} go", responses_stub::BACKGROUND_MARKER),
        "working",
    )
    .await;
    fixture.wait_screen_line(&id, BACKGROUND_FOOTER_MARK).await;
    let idle = fixture.wait_activity(&id, "idle").await;
    assert_eq!(
        program_status_of(&fixture, &id).await.last(),
        Some(&"app=codex:state=working".to_owned()),
        "the record still says working with the background terminal running: {idle}"
    );
    fixture.stop(&id).await;
    fixture.finish().await;
}

/// R-row: Enter is sent, the turn is on its way, and the server has not
/// acknowledged it yet (the stub holds the response before `response.created`).
/// The session reads working from the first moment and returns to idle once
/// the reply completes.
#[tokio::test]
#[ignore = "needs a real `codex` on PATH; run with POHUNEK_CODEX_E2E=1 and --ignored"]
async fn a_real_codex_reads_working_before_the_server_acknowledges_the_turn() {
    require_real_codex();
    let fixture = Fixture::start().await;
    let id = fixture.new_session("preack").await["id"]
        .as_str()
        .expect("session id")
        .to_owned();
    fixture.wait_activity(&id, "idle").await;

    let before = fixture.stub.started();
    input_until(
        &fixture,
        &id,
        &format!("{} go", responses_stub::PRE_ACK_HOLD_MARKER),
        "working",
    )
    .await;
    wait_until("the held request to reach the stub", || async {
        (fixture.stub.started() > before).then_some(())
    })
    .await;
    assert_eq!(
        fixture.stub.finished(),
        before,
        "the response is held before its first event"
    );
    let held = fixture.wait_activity(&id, "working").await;
    assert_eq!(held["activity"], "working", "{held}");

    fixture.stub.open_gate();
    fixture.wait_activity(&id, "idle").await;
    fixture.stop(&id).await;
    fixture.finish().await;
}

/// N1/A13: a release that writes no records keeps its blockers next to the
/// background-terminal footer.
#[test]
fn a_weak_blocker_still_blocks_next_to_the_background_terminal_footer_without_a_record() {
    let rows = dialog(&[
        "\u{2022} Apply the patch? [y/n]",
        "  1 background terminal running \u{b7} /ps to view \u{b7} /stop to close",
        "\u{203a} Ask Codex to do anything",
    ]);
    let mut run = ProgramStatusRun::new(DEFAULT_COLUMNS);
    run.feed(&frame_bytes(Some("work"), &rows));
    assert_eq!(
        run.activity(),
        Some((AgentActivity::Blocked, StateSource::Screen)),
        "{:?}",
        run.published
    );
}
