//! Screen, terminal-title, startup-dialog, manifest-idle, and process-matcher
//! tests for the official Codex runtime package (moved out of `codex_package.rs`
//! for the file-size ratchet, #2702).

use super::*;

/// Rule the package adds to the golden built-in manifest: a background
/// terminal without a running turn reads idle over a working program-status
/// record.
pub(super) const BACKGROUND_RULE: &str = "background_terminals_idle";

/// The golden built-in manifest without the strings Codex never draws: the
/// `workspace_trust_prompt` rule, `allow command?` and `yes (y)`.
pub(super) fn drop_dead_strings(golden: &mut toml::Table) {
    let rules = golden
        .get_mut("rules")
        .and_then(toml::Value::as_array_mut)
        .expect("rules");
    rules.retain(|rule| rule["id"].as_str() != Some("workspace_trust_prompt"));
    for rule in rules.iter_mut() {
        let Some(any) = rule.get_mut("any").and_then(toml::Value::as_array_mut) else {
            continue;
        };
        any.retain(|matcher| {
            !matches!(
                matcher["contains"][0].as_str(),
                Some("allow command?" | "yes (y)")
            )
        });
    }
}

/// A screen the way the terminal tracker receives it: an optional OSC title,
/// then the cleared screen and its rows.
pub(super) fn frame_bytes(title: Option<&str>, rows: &[String]) -> Vec<u8> {
    let mut bytes = Vec::new();
    if let Some(title) = title {
        bytes.extend_from_slice(format!("\x1b]2;{title}\x07").as_bytes());
    }
    bytes.extend_from_slice(b"\x1b[2J\x1b[H");
    bytes.extend_from_slice(rows.join("\r\n").as_bytes());
    bytes
}

pub(super) fn detector_for(manifest: &Arc<Manifest>, now: Instant, columns: u16) -> Detector {
    Detector::new(
        24,
        columns,
        now,
        DetectorConfig {
            launch_name: None,
            runtime_version: None,
            gate_waived: true,
            input_readiness: pohunek_daemon::agent::host::InputReadiness::default(),
            detection: DetectionConfig {
                recheck_after: Duration::from_millis(100),
                confirmations: 1,
                cap: Duration::from_millis(700),
                stable_visible_refresh: Duration::from_millis(800),
                startup_grace: Duration::ZERO,
            },
            manifest: Some(Arc::clone(manifest)),
        },
    )
}

/// Every transition a fresh detector with `definition`'s manifest emits for one
/// frame.
pub(super) fn transitions(
    definition: &RuntimeDefinition,
    title: Option<&str>,
    rows: &[String],
    columns: u16,
) -> Vec<ActivityTransition> {
    let started = Instant::now();
    let mut detector = detector_for(definition.manifest(), started, columns);
    detector.feed(started, &frame_bytes(title, rows))
}

/// The activity the manifest reads from the screen text alone, when the screen
/// speaks at all.
pub(super) fn screen_activity(
    definition: &RuntimeDefinition,
    rows: &[String],
    columns: u16,
) -> Option<AgentActivity> {
    transitions(definition, None, rows, columns)
        .iter()
        .rfind(|transition| transition.source == StateSource::Screen)
        .map(|transition| transition.activity)
}

/// The activity the manifest reads from the terminal title alone.
fn title_activity(definition: &RuntimeDefinition, title: &str) -> Option<AgentActivity> {
    let started = Instant::now();
    let mut detector = detector_for(definition.manifest(), started, 80);
    detector
        .feed(started, format!("\x1b]2;{title}\x07").as_bytes())
        .iter()
        .rfind(|transition| transition.source == StateSource::OscTitle)
        .map(|transition| transition.activity)
}

fn rows_of(text: &str) -> Vec<String> {
    text.trim_end_matches('\n')
        .split('\n')
        .map(str::to_owned)
        .collect()
}

/// What a captured screen means.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Meaning {
    Idle,
    Working,
    Blocked,
    /// A dialog without a title that the screen reads as blocked once the
    /// terminal is at least [`FOLDER_TRUST_MIN_COLUMNS`] wide.
    ScreenBlocked,
    /// A screen no rule speaks for: only the byte-activity fallback applies.
    Silent,
}

/// Narrowest captured width covered by the wrapping-aware folder dialog rule.
const FOLDER_TRUST_MIN_COLUMNS: u16 = 20;

impl Meaning {
    fn of(state: &str) -> Self {
        match state {
            "idle" | "idle_after_turn" => Self::Idle,
            "working_early" | "working_stream" => Self::Working,
            "approval" | "askuser" => Self::Blocked,
            "trust" => Self::ScreenBlocked,
            "login" => Self::Silent,
            other => panic!("unknown fixture state {other}"),
        }
    }

    fn activity(self) -> Option<AgentActivity> {
        match self {
            Self::Idle => Some(AgentActivity::Idle),
            Self::Working => Some(AgentActivity::Working),
            Self::Blocked | Self::ScreenBlocked => Some(AgentActivity::Blocked),
            Self::Silent => None,
        }
    }
}

/// One screen captured from a real Codex: `<state>.txt` at 100 columns, or
/// `widths/<state>_w<columns>.txt`, with the OSC title Codex had set in
/// `<same name>.title` when the capture had one.
pub(super) struct Frame {
    /// Whether the screen belongs to the previous verified release.
    previous: bool,
    pub(super) name: String,
    state: String,
    pub(super) columns: u16,
    pub(super) rows: Vec<String>,
    pub(super) title: Option<String>,
}

impl Frame {
    pub(super) fn meaning(&self) -> Meaning {
        Meaning::of(&self.state)
    }

    fn transitions(&self, definition: &RuntimeDefinition) -> Vec<ActivityTransition> {
        transitions(definition, self.title.as_deref(), &self.rows, self.columns)
    }

    /// The activity of the last transition whose source is the title or the
    /// screen, i.e. everything but the byte-activity fallback.
    fn evidence(&self, definition: &RuntimeDefinition) -> Option<(AgentActivity, StateSource)> {
        self.transitions(definition)
            .iter()
            .rfind(|transition| transition.source != StateSource::Process)
            .map(|transition| (transition.activity, transition.source))
    }
}

/// Columns of the top-level fixtures.
pub(super) const DEFAULT_COLUMNS: u16 = 100;

pub(super) fn load_frame(
    directory: &Path,
    previous: bool,
    name: &str,
    state: &str,
    columns: u16,
) -> Frame {
    let rows = rows_of(
        &fs::read_to_string(directory.join(format!("{name}.txt"))).expect("read the screen"),
    );
    let title = fs::read_to_string(directory.join(format!("{name}.title")))
        .ok()
        .map(|title| title.trim_end_matches('\n').to_owned());
    Frame {
        previous,
        name: name.to_owned(),
        state: state.to_owned(),
        columns,
        rows,
        title,
    }
}

/// Names (without extension) of the `.txt` fixtures in `directory`, sorted.
fn fixture_names(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(directory)
        .expect("read the fixture directory")
        .map(|entry| {
            entry
                .expect("directory entry")
                .file_name()
                .into_string()
                .expect("UTF-8 file name")
        })
        .filter_map(|name| name.strip_suffix(".txt").map(str::to_owned))
        .collect();
    names.sort();
    names
}

/// The screens captured at 100 columns, one per state.
pub(super) fn top_level_frames() -> Vec<Frame> {
    [(SCREENS_DIR, false), (PREVIOUS_SCREENS_DIR, true)]
        .into_iter()
        .flat_map(|(set, previous)| {
            let directory = workspace_root().join(set);
            fixture_names(&directory)
                .into_iter()
                .map(|name| load_frame(&directory, previous, &name, &name, DEFAULT_COLUMNS))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Every screen captured at a given terminal width. The file name is
/// `<state>_w<columns>.txt`.
pub(super) fn width_frames() -> Vec<Frame> {
    [(SCREENS_DIR, false), (PREVIOUS_SCREENS_DIR, true)]
        .into_iter()
        .flat_map(|(set, previous)| {
            let directory = workspace_root().join(set).join("widths");
            fixture_names(&directory)
                .into_iter()
                .map(|name| {
                    let (state, columns) = name.rsplit_once("_w").expect("a `_w<columns>` suffix");
                    let columns = columns.parse().expect("a column count");
                    let state = state.to_owned();
                    load_frame(&directory, previous, &name, &state, columns)
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

#[test]
fn the_top_level_screens_cover_every_state() {
    let states: BTreeSet<String> = top_level_frames()
        .into_iter()
        .map(|frame| frame.state)
        .collect();
    assert_eq!(
        states.iter().map(String::as_str).collect::<Vec<_>>(),
        [
            "approval",
            "askuser",
            "idle",
            "idle_after_turn",
            "login",
            "trust",
            "working_early",
            "working_stream",
        ]
    );
}

#[test]
fn every_captured_screen_is_classified_by_its_title() {
    let definition = installed_definition();
    for frame in top_level_frames().into_iter().chain(width_frames()) {
        if frame.state == "login" {
            // At 60 columns and wider the captured welcome heading and all
            // choices remain intact; narrower legacy captures wrap them.
            let expected =
                (frame.columns >= 60).then_some((AgentActivity::Blocked, StateSource::Screen));
            assert_eq!(frame.evidence(&definition), expected, "{}", frame.name);
            continue;
        }
        let expected = frame.meaning();
        if expected == Meaning::ScreenBlocked {
            continue;
        }
        match expected.activity() {
            Some(activity) => assert_eq!(
                frame.evidence(&definition),
                Some((activity, StateSource::OscTitle)),
                "{}: Codex reports idle, working and blocked through its title",
                frame.name
            ),
            None => assert_eq!(
                frame.evidence(&definition),
                None,
                "{}: nothing speaks for this screen",
                frame.name
            ),
        }
    }
}

#[test]
fn the_captured_screens_span_the_supported_terminal_widths() {
    let frames = width_frames();
    let widths: BTreeSet<u16> = frames.iter().map(|frame| frame.columns).collect();
    assert_eq!(
        widths.into_iter().collect::<Vec<_>>(),
        [20, 30, 40, 60, 80, 100, 120, 160, 200]
    );
    for state in [
        "idle",
        "idle_after_turn",
        "working_early",
        "working_stream",
        "approval",
        "trust",
    ] {
        let count = frames.iter().filter(|frame| frame.state == state).count();
        assert!(
            count >= 9 && count % 9 == 0,
            "{state} is captured at every width of each release set: {count}"
        );
    }
    let titled = frames.iter().filter(|frame| frame.title.is_some()).count();
    assert!(titled >= 40, "titles captured with the screens: {titled}");
    assert!(
        frames
            .iter()
            .filter(|frame| matches!(frame.meaning(), Meaning::ScreenBlocked | Meaning::Silent))
            .all(|frame| frame.title.is_none()),
        "no title was emitted for the trust and login dialogs"
    );
}

/// The folder trust dialog sets no title, so its screen alone reads it as
/// blocked, including the captured wrapping at 20 columns.
#[test]
fn the_folder_trust_dialog_is_blocked_from_the_screen_alone() {
    let definition = installed_definition();
    let mut checked = 0_usize;
    for frame in top_level_frames().into_iter().chain(width_frames()) {
        if frame.meaning() != Meaning::ScreenBlocked {
            continue;
        }
        let expected = (frame.columns >= FOLDER_TRUST_MIN_COLUMNS)
            .then_some((AgentActivity::Blocked, StateSource::Screen));
        assert_eq!(frame.evidence(&definition), expected, "{}", frame.name);
        checked += 1;
    }
    assert_eq!(checked, 10, "the top-level and the nine width captures");
}

/// The title alone decides idle, working and blocked: the rows carry no
/// working or idle evidence, so the same screens read with another title mean
/// what the title says.
#[test]
fn the_terminal_title_and_not_the_rows_decides_idle_working_and_blocked() {
    let definition = installed_definition();
    let idle = load_frame(
        &workspace_root().join(SCREENS_DIR),
        false,
        "idle",
        "idle",
        DEFAULT_COLUMNS,
    );
    for (title, expected) in [
        ("\u{2807} \u{2807} | project", AgentActivity::Working),
        ("[ ! ] Action Required | project", AgentActivity::Blocked),
        ("project", AgentActivity::Idle),
    ] {
        let seen = transitions(&definition, Some(title), &idle.rows, idle.columns);
        assert_eq!(
            seen.iter()
                .rfind(|transition| transition.source == StateSource::OscTitle)
                .map(|transition| transition.activity),
            Some(expected),
            "{title}"
        );
    }
}

/// A blocking prompt is also recognised from the screen text when the title has
/// not caught up. At 20 columns the confirmation line wraps and only the title
/// speaks.
#[test]
fn a_tool_approval_or_question_is_blocked_from_the_screen_alone_when_its_line_is_intact() {
    let definition = installed_definition();
    let mut checked = 0_usize;
    for frame in top_level_frames().into_iter().chain(width_frames()) {
        if frame.meaning() != Meaning::Blocked {
            continue;
        }
        let intact = if frame.previous {
            frame.columns >= SCREEN_BLOCKER_MIN_COLUMNS
        } else {
            !SCREEN_BLOCKER_GAP_COLUMNS.contains(&frame.columns)
        };
        let expected = intact.then_some(AgentActivity::Blocked);
        assert_eq!(
            screen_activity(&definition, &frame.rows, frame.columns),
            expected,
            "{}",
            frame.name
        );
        checked += 1;
    }
    assert!(checked >= 12, "approval and question screens: {checked}");
}

/// Narrowest captured width at which the confirmation line of the approval and
/// question prompts is still on one row; below it the line wraps and the screen
/// rule cannot match.
const SCREEN_BLOCKER_MIN_COLUMNS: u16 = 30;

/// Width of the newest release's approval capture whose question and
/// confirmation line are wrapped over several rows (`approval_w30.txt`), so no
/// single-line screen phrase matches and only the title speaks.
const SCREEN_BLOCKER_GAP_COLUMNS: [u16; 1] = [30];

#[test]
fn working_is_read_from_the_title_because_the_screen_has_no_working_rule() {
    let definition = installed_definition();
    for frame in top_level_frames().into_iter().chain(width_frames()) {
        if matches!(frame.meaning(), Meaning::Working | Meaning::Idle) {
            assert_eq!(
                screen_activity(&definition, &frame.rows, frame.columns),
                None,
                "{}: the screen text alone is neither working nor idle",
                frame.name
            );
        }
    }
}

pub(super) fn dialog(lines: &[&str]) -> Vec<String> {
    lines.iter().map(|line| (*line).to_owned()).collect()
}

/// The `Do you trust the contents of this directory?` wording is not in the
/// source of any supported Codex release; the folder dialog has its own rule.
#[test]
fn the_retired_workspace_trust_wording_is_not_a_blocker() {
    let definition = installed_definition();
    for dialog_lines in [
        &[
            "Do you trust the contents of this directory?",
            "\u{203a} 1. Yes, continue",
            "  2. No, quit",
        ][..],
        &["  Do you trust this repository?", "  1. Yes", "  2. No"],
    ] {
        assert_eq!(
            screen_activity(&definition, &dialog(dialog_lines), 80),
            None,
            "{dialog_lines:?}"
        );
    }
}

#[test]
fn the_folder_trust_rule_needs_the_dialog_heading_at_the_top_of_the_screen() {
    let definition = installed_definition();
    let folder_trust = [
        "  Folder access",
        "  /work/project",
        "  Trust this folder? Codex can read, edit, and run files here.",
        "\u{203a} 1. Trust and continue",
        "  2. Back to Agent Command Center",
        "  enter continue \u{b7} esc back",
    ];
    assert_eq!(
        screen_activity(&definition, &dialog(&folder_trust), 80),
        Some(AgentActivity::Blocked)
    );
    // Moving the selection to the second choice keeps the dialog blocked.
    let second_selected = folder_trust.map(|line| match line {
        "\u{203a} 1. Trust and continue" => "  1. Trust and continue",
        "  2. Back to Agent Command Center" => "\u{203a} 2. Back to Agent Command Center",
        other => other,
    });
    assert_eq!(
        screen_activity(&definition, &dialog(&second_selected), 80),
        Some(AgentActivity::Blocked)
    );

    // A reply that quotes the question and both choices is not the dialog
    // without its heading line, nor is the dialog below the first sixteen lines.
    let quoted = [
        "\u{2022} The dialog reads:",
        "  Trust this folder? Codex can read, edit, and run files here.",
        "  1. Trust and continue",
        "  2. Back to Agent Command Center",
        "\u{203a} ",
    ];
    assert_eq!(screen_activity(&definition, &dialog(&quoted), 80), None);
    let mut buried = vec![String::from("line"); 17];
    buried.extend(dialog(&folder_trust));
    assert_eq!(screen_activity(&definition, &buried, 80), None);
}

/// Captures of the startup update popup: `popup_w<columns>.txt` at 80, 100 and
/// 160 columns. The locked release's captures were written by
/// `capture_the_real_codex_update_popup`; the previous release's are the
/// recordings the package kept before, beside the rest of its screen set. The
/// real popup set no terminal title, so the stale title this rule must survive
/// is only ever synthetic.
const POPUP_CAPTURES_DIR: &str = "compat/codex/screens/update-popup";

/// Captures of [`PREVIOUS_RELEASE`]'s popup, beside its other screens.
const PREVIOUS_POPUP_CAPTURES_DIR: &str = "compat/codex/screens/n-1/update-popup";

/// Columns the popup was captured at, widest to narrowest.
pub(super) const POPUP_CAPTURE_COLUMNS: [u16; 3] = [160, 100, 80];

/// The popup rule reads the measured update popup as blocked from the screen
/// at every captured width of both captured releases, and a synthetic stale idle
/// title under the popup changes nothing: the screen blocker outranks the
/// title's idle rule. The grid is as tall as the capturing terminal's visible
/// rows, so feeding the measured rows cannot scroll the top of the screen away.
#[test]
fn the_startup_update_prompt_rule_blocks_the_measured_popup_and_outranks_a_stale_title() {
    let definition = installed_definition();
    let config = DetectorConfig {
        launch_name: None,
        runtime_version: None,
        gate_waived: true,
        input_readiness: InputReadiness::default(),
        detection: DetectionConfig {
            recheck_after: Duration::from_millis(100),
            confirmations: 1,
            cap: Duration::from_millis(700),
            stable_visible_refresh: Duration::from_millis(800),
            startup_grace: Duration::ZERO,
        },
        manifest: Some(Arc::clone(definition.manifest())),
    };
    let locked = locked_release();
    for (directory, version) in [
        (POPUP_CAPTURES_DIR, locked.as_str()),
        (PREVIOUS_POPUP_CAPTURES_DIR, PREVIOUS_RELEASE),
    ] {
        for columns in POPUP_CAPTURE_COLUMNS {
            let capture = fs::read_to_string(
                workspace_root()
                    .join(directory)
                    .join(format!("popup_w{columns}.txt")),
            )
            .unwrap_or_else(|error| panic!("read the {columns}-column popup capture: {error}"));
            let rows: Vec<String> = capture.lines().map(str::to_owned).collect();
            assert!(
                rows.iter()
                    .any(|row| row.contains(&format!("· {version} →"))),
                "{directory}/popup_w{columns}.txt was captured on {version}: {rows:?}"
            );
            let feed = |title: Option<&str>| {
                let mut detector = Detector::new(
                    u16::try_from(rows.len()).expect("capture rows"),
                    columns,
                    Instant::now(),
                    config.clone(),
                );
                detector.feed(Instant::now(), &frame_bytes(title, &rows))
            };
            assert_eq!(
                feed(None)
                    .iter()
                    .rfind(|transition| transition.source == StateSource::Screen)
                    .map(|transition| (transition.activity, transition.source)),
                Some((AgentActivity::Blocked, StateSource::Screen)),
                "{directory} at {columns} columns: the popup is blocked from the screen"
            );
            assert_eq!(
                feed(Some("work"))
                    .iter()
                    .rfind(|transition| transition.source != StateSource::Process)
                    .map(|transition| (transition.activity, transition.source)),
                Some((AgentActivity::Blocked, StateSource::Screen)),
                "{directory} at {columns} columns: the popup outranks a stale idle title"
            );
        }
    }

    let quoted = ["1. Update now", "2. Skip", "3. Skip until next version"];
    assert_eq!(
        screen_activity(&definition, &dialog(&quoted), 80),
        None,
        "the choices without the heading are not the popup"
    );
    let mut buried = vec![String::from("line"); 17];
    buried.extend(dialog(&[
        "Update available · 0.160.0 → 0.162.1",
        "› 1. Update now",
        "2. Skip",
        "3. Skip until next version",
    ]));
    assert_eq!(
        screen_activity(&definition, &buried, 80),
        None,
        "the dialog below the first sixteen non-empty lines is not the popup"
    );
}

/// Release the captures in [`PREVIOUS_SCREENS_DIR`] come from: the last release
/// verified before the package minimum, kept as screen regressions.
const PREVIOUS_RELEASE: &str = "0.160.0";

/// One captured startup dialog: its surface, the columns it was captured at, the
/// fragments the manifest must require to read it as blocked, and the fragments
/// the capture must show without the rule depending on them.
type CapturedDialog = (
    &'static str,
    &'static [u16],
    &'static [&'static str],
    &'static [&'static str],
);

/// Startup dialogs of the locked release, captured by
/// `capture_the_real_codex_first_run_dialogs`, `..._folder_trust_dialogs` and
/// `..._run_without_daemon_dialog`.
fn locked_startup_dialogs() -> [CapturedDialog; 4] {
    [
        (
            "login",
            &[80, 160],
            &[
                "Welcome to Codex",
                "1. Sign in with ChatGPT",
                "2. Sign in with Device Code",
                "3. Use an OpenAI API key",
                "Press enter to continue",
            ],
            &["Choose how you want to use Codex.", "4. Use Amazon Bedrock"],
        ),
        (
            "api-entry",
            &[80, 160],
            &[
                "Welcome to Codex",
                "Use your own OpenAI API key",
                "Paste or type your API key below.",
                "╭API key",
                "Press enter to save",
                "Press esc to go back",
            ],
            &[],
        ),
        (
            "settings",
            &[80, 160],
            &[
                "Background server has incompatible feature settings",
                "Restart will use these shared feature settings:",
                "1. Run without daemon this time",
                "2. Restart with these settings (recommended)",
                "3. Cancel",
            ],
            &["This session requires api_key_model_discovery to be disabled"],
        ),
        (
            "trust",
            &[20, 30, 80, 160],
            &["Folder access", "Trust this", "1. Trust and", "2. Quit"],
            &[],
        ),
    ]
}

/// Startup dialogs of [`PREVIOUS_RELEASE`], the captures of the release before
/// the package minimum, whose wording differs from the locked release.
fn previous_startup_dialogs() -> [CapturedDialog; 4] {
    [
        (
            "login",
            &[80, 160],
            &[
                "Welcome to Codex",
                "1. Sign in with ChatGPT",
                "2. Sign in with Device Code",
                "3. Provide your own API key",
                "Press enter to continue",
            ],
            &["or connect an API key for usage-based billing"],
        ),
        (
            "api-entry",
            &[80, 160],
            &[
                "Welcome to Codex",
                "Use your own OpenAI API key",
                "Paste or type your API key below.",
                "╭API key",
                "Press enter to save",
                "Press esc to go back",
            ],
            &[],
        ),
        (
            "settings",
            &[80, 160],
            &[
                "Background server has incompatible feature settings",
                "Restart will use these shared feature settings:",
                "1. Run without daemon this time",
                "2. Restart with these settings",
                "3. Cancel",
            ],
            &[],
        ),
        (
            "trust",
            &[20, 30, 80, 160],
            &[
                "Folder access",
                "Trust this",
                "1. Trust and",
                "2. Back to Agent",
            ],
            &[],
        ),
    ]
}

/// Real startup frames of both captured releases must beat cached titles,
/// partial or quoted text must not, and every fixture must name the release it
/// was captured from: the locked set the lock's release, the previous set
/// [`PREVIOUS_RELEASE`].
#[test]
fn captured_startup_dialogs_require_the_complete_visible_surface() {
    let definition = installed_definition();
    let locked = locked_release();
    for (set, version, surfaces) in [
        (SCREENS_DIR, locked.as_str(), locked_startup_dialogs()),
        (
            PREVIOUS_SCREENS_DIR,
            PREVIOUS_RELEASE,
            previous_startup_dialogs(),
        ),
    ] {
        for (surface, widths, required, present) in surfaces {
            for &columns in widths {
                check_captured_startup_dialog(
                    &definition,
                    set,
                    version,
                    surface,
                    columns,
                    required,
                    present,
                );
            }
        }
    }
}

fn check_captured_startup_dialog(
    definition: &RuntimeDefinition,
    set: &str,
    version: &str,
    surface: &str,
    columns: u16,
    required: &[&str],
    present: &[&str],
) {
    let activity = |rows: &[String], columns| {
        let now = Instant::now();
        let mut detector = Detector::new(
            u16::try_from(rows.len().max(40)).expect("capture height"),
            columns,
            now,
            manifest_idle_probe_config(definition),
        );
        detector
            .feed(now, &frame_bytes(None, rows))
            .into_iter()
            .rfind(|transition| transition.source == StateSource::Screen)
            .map(|transition| transition.activity)
    };
    let path = workspace_root()
        .join(set)
        .join("startup-dialogs")
        .join(format!("{surface}-{columns}.json"));
    let capture: Value = serde_json::from_str(&fs::read_to_string(path).expect("read capture"))
        .expect("parse capture");
    assert_eq!(
        capture["codex_version"].as_str(),
        Some(version),
        "{set}/{surface}-{columns}.json names the release it was captured from"
    );
    assert_eq!(
        capture["columns"].as_u64(),
        Some(u64::from(columns)),
        "{set}/{surface}-{columns}.json names the width of its recording"
    );
    let rows: Vec<String> = capture["rows"]
        .as_array()
        .expect("rows")
        .iter()
        .map(|row| row.as_str().expect("row").to_owned())
        .collect();
    let raw = capture["raw_hex"].as_str().expect("raw PTY bytes");
    let bytes: Vec<u8> = (0..raw.len())
        .step_by(2)
        .map(|offset| u8::from_str_radix(&raw[offset..offset + 2], 16).expect("hex byte"))
        .collect();
    let mut probe = LatchProbe::start(manifest_idle_probe_config(definition), 40, columns);
    probe.feed(&bytes);
    probe.feed(b"\x1b]0;synthetic-stale-idle\x07");
    probe.tick(3);
    probe.assert_ready(
        false,
        &format!("{surface}: captured dialog outranks stale title"),
    );
    assert_eq!(
        activity(&rows, columns),
        Some(AgentActivity::Blocked),
        "{surface}-{columns}"
    );
    for fragment in required {
        assert!(
            rows.iter().any(|row| row.contains(fragment)),
            "capture lacks {fragment}"
        );
        let partial: Vec<String> = rows
            .iter()
            .filter(|row| !row.contains(fragment))
            .cloned()
            .collect();
        assert_eq!(
            activity(&partial, columns),
            None,
            "{surface}-{columns}: missing {fragment}"
        );
    }
    let quoted: Vec<String> = rows.iter().map(|row| format!("| {row}")).collect();
    for fragment in present {
        assert!(
            rows.iter().any(|row| row.contains(fragment)),
            "{set}/{surface}-{columns} lacks {fragment}"
        );
    }
    assert_eq!(
        activity(&quoted, columns),
        None,
        "quoted {surface}-{columns}"
    );
    let mut buried = vec![String::from("The transcript discusses this dialog:")];
    buried.extend(rows);
    assert_eq!(
        activity(&buried, columns),
        None,
        "buried {surface}-{columns}"
    );
}

/// Directory holding the Codex 0.180.0 screen regressions for prompts not yet
/// part of the locked 0.164.0 capture set (#2922).
const REGRESSIONS_DIR: &str = "compat/codex/screens/regressions";

/// Release the #2922 regression fixtures were captured from.
const REGRESSION_RELEASE: &str = "0.180.0";

fn assert_rows_match_tracker(surface: &str, columns: u16, bytes: &[u8], rows: &[String]) {
    let mut tracker = pohunek_terminal::TerminalTracker::new(40, columns);
    tracker.feed(bytes);
    let mut rendered: Vec<String> = tracker
        .snapshot(0)
        .visible_text
        .lines()
        .map(|line| line.trim_end().to_owned())
        .collect();
    let mut expected = rows.to_vec();
    while expected.last().is_some_and(String::is_empty) {
        expected.pop();
    }
    while rendered.last().is_some_and(String::is_empty) {
        rendered.pop();
    }
    assert_eq!(
        rendered, expected,
        "{surface}-{columns} rows match TerminalTracker"
    );
}

fn check_regression_capture(
    definition: &RuntimeDefinition,
    surface: &str,
    columns: u16,
    required: &[&str],
) {
    let activity = |rows: &[String], cols| {
        let now = Instant::now();
        let mut detector = Detector::new(
            u16::try_from(rows.len().max(40)).expect("capture height"),
            cols,
            now,
            manifest_idle_probe_config(definition),
        );
        detector
            .feed(now, &frame_bytes(None, rows))
            .into_iter()
            .rfind(|transition| transition.source == StateSource::Screen)
            .map(|transition| transition.activity)
    };
    let path = workspace_root()
        .join(REGRESSIONS_DIR)
        .join(format!("{surface}-{columns}.json"));
    let capture: Value =
        serde_json::from_str(&fs::read_to_string(path).expect("read regression capture"))
            .expect("parse regression capture");
    assert_eq!(
        capture["codex_version"].as_str(),
        Some(REGRESSION_RELEASE),
        "{surface}-{columns}"
    );
    assert_eq!(
        capture["columns"].as_u64(),
        Some(u64::from(columns)),
        "{surface}-{columns}"
    );
    let rows: Vec<String> = capture["rows"]
        .as_array()
        .expect("rows")
        .iter()
        .map(|row| row.as_str().expect("row").to_owned())
        .collect();
    let raw = capture["raw_hex"].as_str().expect("raw PTY bytes");
    let bytes: Vec<u8> = (0..raw.len())
        .step_by(2)
        .map(|offset| u8::from_str_radix(&raw[offset..offset + 2], 16).expect("hex byte"))
        .collect();

    assert_rows_match_tracker(surface, columns, &bytes, &rows);

    // Replay raw bytes with a synthetic stale idle title: the visible blocker holds.
    let mut probe = LatchProbe::start(manifest_idle_probe_config(definition), 40, columns);
    probe.feed(&bytes);
    probe.feed(b"\x1b]0;synthetic-stale-idle\x07");
    probe.tick(3);
    probe.assert_ready(
        false,
        &format!("{surface}-{columns}: captured dialog outranks stale title"),
    );
    assert_eq!(
        activity(&rows, columns),
        Some(AgentActivity::Blocked),
        "{surface}-{columns}"
    );

    // Removing any single required line prevents matching at widths where
    // each phrase sits on its own row.
    if columns >= 80 {
        for fragment in required {
            assert!(
                rows.iter().any(|row| row.contains(fragment)),
                "{surface}-{columns} lacks {fragment}"
            );
            let partial: Vec<String> = rows
                .iter()
                .filter(|row| !row.contains(fragment))
                .cloned()
                .collect();
            assert_eq!(
                activity(&partial, columns),
                None,
                "{surface}-{columns}: missing {fragment}"
            );
        }
    }
    let quoted: Vec<String> = rows.iter().map(|row| format!("| {row}")).collect();
    assert_eq!(
        activity(&quoted, columns),
        None,
        "quoted {surface}-{columns}"
    );
    let mut buried = vec![String::from("The transcript discusses this dialog:")];
    buried.extend(rows);
    assert_eq!(
        activity(&buried, columns),
        None,
        "buried {surface}-{columns}"
    );
}

/// Hook-review and resume-directory screens captured from Codex 0.180.0 (#2922):
/// both classify as `blocked` from the screen alone and outrank a synthetic
/// stale idle title, while partial, quoted, or buried text matches nothing.
#[test]
fn the_hooks_review_and_resume_directory_dialogs_are_blocked_from_the_screen() {
    let definition = installed_definition();
    let cases: [(&str, &[u16], &[&str]); 2] = [
        (
            "hooks-review",
            &[30, 80, 160],
            &[
                "Hooks need review",
                "new or changed.",
                "1. Review hooks",
                "2. Trust all and continue",
                "3. Continue without trusting",
            ],
        ),
        (
            "resume-directory",
            &[20, 30, 80, 160],
            &[
                "Working directory · resume",
                "1. Use session directory",
                "2. Use current directory",
                "3. Always use session directory",
                "4. Always use current directory",
            ],
        ),
    ];
    for (surface, widths, required) in cases {
        for &columns in widths {
            check_regression_capture(&definition, surface, columns, required);
        }
    }

    // Plural hook count and a moved selection cursor stay blocked.
    let plural_hooks = dialog(&[
        "  Hooks need review",
        "  2 hooks are new or changed.",
        "  Hooks can run outside the sandbox after you trust them.",
        "  1. Review hooks",
        "› 2. Trust all and continue",
        "  3. Continue without trusting (hooks won't run)",
        "  enter confirm · esc skip",
    ]);
    assert_eq!(
        screen_activity(&definition, &plural_hooks, 80),
        Some(AgentActivity::Blocked)
    );

    // At 30 columns Codex 0.180.0 wraps the plural hook count across two lines.
    let plural_hooks_30 = dialog(&[
        "  Hooks need review",
        "  2 hooks are new or",
        "  changed.",
        "  Hooks can run outside the",
        "  sandbox after you trust",
        "  them.",
        "› 1. Review hooks",
        "  2. Trust all and continue",
        "  3. Continue without trusting",
        "     (hooks won't run)",
        "  enter confirm · esc skip",
    ]);
    assert_eq!(
        screen_activity(&definition, &plural_hooks_30, 30),
        Some(AgentActivity::Blocked)
    );

    // Moved cursor on the resume directory prompt stays blocked.
    let resume_moved = dialog(&[
        "  Working directory · resume",
        "  Session = latest cwd recorded in the resumed session",
        "  Current = your current working directory",
        "  1. Use session directory (/work/old)",
        "  2. Use current directory (/work/new)",
        "› 3. Always use session directory",
        "  4. Always use current directory",
        "  enter continue · esc use session · ^c quit",
    ]);
    assert_eq!(
        screen_activity(&definition, &resume_moved, 80),
        Some(AgentActivity::Blocked)
    );

    // The OSC 7501 sequence Codex 0.180.0 emits on hook review carries `id=startup/hooks`,
    // which the parser classifies as a child record rather than a root blocked status.
    assert_eq!(
        pohunek_terminal::parse_program_status(
            b"state=blocked:app=codex:kind=permission:id=startup/hooks"
        ),
        Some(pohunek_terminal::ProgramStatusReport::Child)
    );
}

/// Rows of the measured update popup capture at `columns`.
fn popup_rows(columns: u16) -> Vec<String> {
    fs::read_to_string(
        workspace_root()
            .join(POPUP_CAPTURES_DIR)
            .join(format!("popup_w{columns}.txt")),
    )
    .unwrap_or_else(|error| panic!("read the {columns}-column popup capture: {error}"))
    .lines()
    .map(str::to_owned)
    .collect()
}

/// Rows of the captured prompt composer Codex renders while (or after) it
/// loads, with no popup content and no title of its own.
fn composer_rows() -> Vec<String> {
    fs::read_to_string(workspace_root().join(SCREENS_DIR).join("idle.txt"))
        .unwrap_or_else(|error| panic!("read the idle capture: {error}"))
        .lines()
        .map(str::to_owned)
        .collect()
}

/// One OSC title chunk.
fn title_chunk(title: &str) -> Vec<u8> {
    format!("\x1b]2;{title}\x07").into_bytes()
}

/// The clear-only chunk.
fn clear_chunk() -> Vec<u8> {
    b"\x1b[2J\x1b[H".to_vec()
}

/// A chunk that clears the screen and redraws `rows` with no title.
fn clear_composer_chunk(rows: &[String]) -> Vec<u8> {
    frame_bytes(None, rows)
}

/// An idle-looking terminal title that the popup never sets: it describes the
/// project instead of an activity, and the Codex manifest reads any
/// non-spinner, non-`Action Required` title as idle.
const FAKE_TITLE: &str = "pohunek-issue-1114";

/// The detection tuning the popup regressions share: one confirmation and no
/// startup grace, so every readiness boundary is observable within a tick.
fn latch_detection_config() -> DetectionConfig {
    DetectionConfig {
        recheck_after: Duration::from_millis(100),
        confirmations: 1,
        cap: Duration::from_millis(700),
        stable_visible_refresh: Duration::from_millis(800),
        startup_grace: Duration::ZERO,
    }
}

/// Probe of a strict `manifest_idle` detector over a chunked startup
/// sequence: `feed` steps PTY chunks, `tick` runs detector ticks, and `ready`
/// is the readiness after the last step.
struct LatchProbe {
    detector: Detector,
    columns: u16,
    now: Instant,
}

impl LatchProbe {
    /// A detector with `config`'s manifest, as tall as the tallest capture the
    /// sequence feeds.
    fn start(config: DetectorConfig, rows: u16, columns: u16) -> Self {
        Self {
            detector: Detector::new(rows, columns, Instant::now(), config),
            columns,
            now: Instant::now(),
        }
    }

    /// Feeds one PTY chunk.
    fn feed(&mut self, chunk: &[u8]) {
        self.now += Duration::from_millis(100);
        self.detector.feed(self.now, chunk);
    }

    fn tick(&mut self, count: usize) {
        for _ in 0..count {
            self.now += Duration::from_millis(100);
            self.detector.tick(self.now);
        }
    }

    /// Asserts the readiness after the last step.
    fn assert_ready(&self, expected: bool, context: &str) {
        assert_eq!(
            self.detector.input_ready(),
            expected,
            "{:>4} columns: {context}",
            self.columns
        );
    }
}

/// An adversarial startup sequence: a synthetic cached idle title, then the
/// update popup it never set, drawn over the screen at `columns`. The prompt
/// must not be released while any of this holds.
fn latched_popup_probe(config: DetectorConfig, columns: u16) -> (LatchProbe, Vec<String>) {
    let rows = popup_rows(columns);
    let height = u16::try_from(rows.len()).expect("capture rows").max(24);
    let mut probe = LatchProbe::start(config, height, columns);
    probe.feed(&frame_bytes(Some(FAKE_TITLE), &rows));
    probe.assert_ready(false, "the popup holds the prompt");
    (probe, rows)
}

/// The strict latch of the production Codex detector: the popup and each
/// split release path outlive every old piece of evidence, and only newly
/// received idle evidence (a title, even one repeating its value) releases.
#[test]
fn manifest_idle_ready_only_on_idle_evidence_newer_than_the_blocker() {
    let definition = installed_definition();
    let columns = DEFAULT_COLUMNS;
    let (mut probe, rows) = latched_popup_probe(manifest_idle_probe_config(&definition), columns);
    // The same title received again while the blocker holds must not arm
    // future readiness.
    probe.feed(&frame_bytes(Some(FAKE_TITLE), &rows));
    probe.assert_ready(
        false,
        "a fresh title received while the blocker holds must not arm readiness",
    );

    // A clear chunk alone removes the blocker; the cached title is older than
    // the blocker and must not release the latch, whatever repaints follow.
    probe.feed(&clear_chunk());
    probe.assert_ready(
        false,
        "a screen clear with only the cached title stays latched",
    );
    probe.feed(rows[8..].join("\r\n").as_bytes());
    probe.assert_ready(
        false,
        "a partial popup repaint without the heading stays latched",
    );
    probe.feed(&frame_bytes(None, &rows));
    probe.assert_ready(false, "a full popup redraw re-arms the latch");

    // The composer redraws without any fresh title; progress, process-only
    // bytes and ticks are not idle evidence either.
    probe.feed(&clear_chunk());
    probe.assert_ready(false, "the clear alone must not release the re-armed latch");
    probe.feed(&clear_composer_chunk(&composer_rows()));
    probe.assert_ready(
        false,
        "a composer redraw with the stale cached title stays latched",
    );
    probe.feed(b"\x1b]9;60%\x07");
    probe.tick(8);
    probe.assert_ready(false, "progress and ticks never clear the latch");
    probe.feed(b"\x1b[?25l");
    probe.assert_ready(false, "process-only bytes never clear the latch");

    // The release: a newly received idle title, same value as the cached one.
    // The repeated value itself no longer re-emits a transition — the
    // debounced classification keeps its title-change semantics — but the
    // reception is fresh idle evidence arriving after the blocker's last
    // sighting, so it releases the latch.
    probe.feed(&title_chunk(FAKE_TITLE));
    probe.assert_ready(
        true,
        "an idle title received after the blocker's last sighting releases the latch",
    );
}

/// A PTY chunk that coalesces the stale idle title, the full captured popup,
/// and the clear onto the provisional composer, the way one burst of startup
/// output can arrive.
fn coalesced_popup_chunk(rows: &[String], composer: &[String]) -> Vec<u8> {
    let mut chunk = frame_bytes(Some(FAKE_TITLE), rows);
    chunk.extend(clear_composer_chunk(composer));
    chunk
}

/// The initial popup must be sighted before a VT clear inside the same PTY
/// chunk erases it: an initial chunk with the title, the full popup, and the
/// provisional composer in one feed latches exactly like the same bytes split
/// after the popup, at every capture width. Partial popup repaints without
/// the heading keep the latch, and quiet blank output with the title-only
/// manifest is never readiness; only fresh idle evidence after the popup is
/// gone (a repeated idle title) releases it.
#[test]
fn manifest_idle_latches_the_coalesced_initial_popup_like_the_split_one() {
    let definition = installed_definition();
    let config = manifest_idle_probe_config(&definition);
    let composer = composer_rows();
    for columns in POPUP_CAPTURE_COLUMNS {
        let rows = popup_rows(columns);
        let height = u16::try_from(rows.len()).expect("capture rows").max(24);

        // Rule out the chunking itself: split after the popup, the sequence
        // stays latched the whole way.
        let mut split = LatchProbe::start(config.clone(), height, columns);
        split.feed(&frame_bytes(Some(FAKE_TITLE), &rows));
        split.assert_ready(false, "split: the popup holds the prompt");
        split.feed(&clear_composer_chunk(&composer));
        split.assert_ready(false, "split: the cached title stays stale after the clear");

        // Coalesced: the same bytes in one feed. The popup exists on screen
        // before the completed clear erases it, so the latch must still see it.
        let mut coalesced = LatchProbe::start(config.clone(), height, columns);
        coalesced.feed(&coalesced_popup_chunk(&rows, &composer));
        coalesced.assert_ready(
            false,
            "coalesced: the popup sighted before its clear holds the prompt",
        );
        coalesced.tick(4);
        coalesced.assert_ready(false, "coalesced: ticks do not lift a latched popup");

        // A clear with only a partial popup repaint without the heading must
        // not release...
        coalesced.feed(&clear_chunk());
        coalesced.assert_ready(false, "coalesced: the clear alone never releases the latch");
        coalesced.feed(rows[8..].join("\r\n").as_bytes());
        coalesced.assert_ready(
            false,
            "coalesced: a partial popup repaint without the heading stays latched",
        );
        // ...and a full popup redraw re-arms the latch.
        coalesced.feed(&frame_bytes(None, &rows));
        coalesced.feed(&clear_chunk());
        coalesced.assert_ready(
            false,
            "coalesced: the clear after a redrawn popup keeps the latch",
        );

        // Blank quiet output is not readiness under the title-only manifest.
        coalesced.tick(4);
        coalesced.assert_ready(false, "coalesced: a quiet blank screen is not readiness");

        // The release needs fresh idle evidence after the popup is gone.
        coalesced.feed(&title_chunk(FAKE_TITLE));
        coalesced.assert_ready(
            true,
            "coalesced: a fresh idle title after the popup lifts the latch",
        );
    }
}

#[test]
fn manifest_idle_keeps_the_popup_hold_across_implicit_scroll() {
    let definition = installed_definition();
    let popup = [
        "Update available! 0.160.0 -> 0.162.1",
        "› 1. Update now",
        "2. Skip",
        "3. Skip until next version",
    ]
    .map(str::to_owned);
    for columns in POPUP_CAPTURE_COLUMNS {
        let height = u16::try_from(popup_rows(columns).len()).expect("capture height");
        for (coalesced, styled) in [(false, false), (true, false), (false, true), (true, true)] {
            let mut probe =
                LatchProbe::start(manifest_idle_probe_config(&definition), height, columns);
            let mut bytes = frame_bytes(Some(FAKE_TITLE), &popup);
            if !coalesced {
                probe.feed(&bytes);
                probe.assert_ready(false, "the minimal complete popup blocks");
                bytes.clear();
            }
            // Spaces preserve the last choice's text until automatic wrapping
            // scrolls the popup away, including SGR at the right margin.
            let padding: &[u8] = if styled { b" \x1b[0m" } else { b" " };
            bytes.extend(padding.repeat(usize::from(columns) * usize::from(height) * 2));
            bytes.extend(clear_composer_chunk(&composer_rows()));
            probe.feed(&bytes);
            probe.assert_ready(false, "implicit scrolling cannot hide a blocker sighting");
            probe.feed(&title_chunk(FAKE_TITLE));
            probe.assert_ready(true, "fresh idle evidence releases after the scroll");
        }
    }
}

fn manifest_idle_probe_config(definition: &RuntimeDefinition) -> DetectorConfig {
    DetectorConfig {
        launch_name: None,
        runtime_version: None,
        gate_waived: true,
        input_readiness: InputReadiness::ManifestIdle,
        detection: latch_detection_config(),
        manifest: Some(Arc::clone(definition.manifest())),
    }
}

#[test]
fn manifest_idle_keeps_the_popup_hold_across_reconfigure_and_lag() {
    let definition = installed_definition();
    let config = manifest_idle_probe_config(&definition);
    let (mut probe, _) = latched_popup_probe(config.clone(), DEFAULT_COLUMNS);
    probe.detector.reconfigure(probe.now, config);
    probe.feed(&clear_composer_chunk(&composer_rows()));
    probe.assert_ready(false, "reconfigure does not revive the cached idle title");
    probe.detector.resync_after_lag();
    probe.assert_ready(false, "lost output requires new evidence");
    probe.feed(&clear_composer_chunk(&composer_rows()));
    probe.assert_ready(false, "a composer without its title is still not ready");
    probe.feed(&title_chunk(FAKE_TITLE));
    probe.assert_ready(true, "a new idle title releases after resync");
}

/// A repeated title in the same chunk retains the first changed title's
/// activity evidence under the packaged Codex manifest.
#[test]
fn coalesced_titles_keep_the_package_activity_signal() {
    let definition = installed_definition();
    let now = Instant::now();
    let mut detector = Detector::new(
        24,
        DEFAULT_COLUMNS,
        now,
        manifest_idle_probe_config(&definition),
    );
    let mut bytes = title_chunk("⠋ work");
    bytes.extend(title_chunk("⠋ work"));
    let transitions = detector.feed(now, &bytes);
    assert!(
        transitions.iter().any(|transition| {
            transition.activity == AgentActivity::Working
                && transition.source == StateSource::OscTitle
        }),
        "repeating a changed title must retain its activity evidence"
    );
}

/// Fresh idle evidence that arrives after the blocker's disappearance is
/// never title-only: with an idle rule on a screen region added to the
/// shipped manifest, the composer redraw itself releases the latched prompt.
fn manifest_with_screen_idle_rule() -> String {
    let mut source = fs::read_to_string(package_dir().join("detect.toml"))
        .expect("read the shipped Codex manifest");
    source.push_str(
        "\n[[rules]]\nid = \"fresh_composer_idle\"\nstate = \"idle\"\npriority = 1500\n\
         region = \"whole_recent\"\ncontains = [\"Ask Codex to do anything\"]\n",
    );
    source
}

#[test]
fn manifest_idle_releases_on_fresh_screen_idle_evidence() {
    let columns = DEFAULT_COLUMNS;
    let config = DetectorConfig {
        launch_name: None,
        runtime_version: None,
        gate_waived: true,
        input_readiness: InputReadiness::ManifestIdle,
        detection: latch_detection_config(),
        manifest: Some(Arc::new(
            Manifest::parse_str(&manifest_with_screen_idle_rule())
                .expect("the manifest with the screen idle rule parses"),
        )),
    };
    let (mut probe, _rows) = latched_popup_probe(config, columns);

    // A title that arrives before the popup's clear stays latched; the fresh
    // composer redraw afterwards is itself the idle evidence the screen rule
    // reads, so it releases without waiting for any title.
    let mut held = title_chunk(FAKE_TITLE);
    held.extend(clear_chunk());
    probe.feed(&held);
    probe.tick(4);
    probe.assert_ready(
        false,
        "a title before the clear keeps the latch even under a screen idle rule",
    );
    probe.feed(&clear_composer_chunk(&composer_rows()));
    probe.tick(4);
    probe.assert_ready(
        true,
        "the freshly arrived composer redraw releases through the screen idle rule",
    );
}

/// The shipped Codex manifest extended with a fresh-screen idle rule and a
/// title blocker: the pairing the strict-latch screen regressions drive.
fn screen_idle_manifest_with_title_blocker() -> String {
    let mut source = manifest_with_screen_idle_rule();
    source.push_str(
        "\n[[rules]]\nid = \"title_blocker\"\nstate = \"blocked\"\npriority = 2000\n\
         region = \"osc_title\"\nvisible_blocker = true\ncontains = [\"Action Required\"]\n",
    );
    source
}

/// A probe whose title blocker is armed while the composer is drawn under it
/// and whose blocker title was then cleared: the composer sits on screen,
/// unchanged by any later output, and no redraw arrived after the clearing.
fn title_blocker_probe(config: DetectorConfig, columns: u16) -> LatchProbe {
    let (mut probe, _) = latched_popup_probe(config, columns);
    probe.feed(&title_chunk("Action Required"));
    let mut held = clear_composer_chunk(&composer_rows());
    held.extend(title_chunk(""));
    probe.feed(&held);
    probe
}

#[test]
fn manifest_idle_rejects_screen_evidence_received_while_a_title_blocker_holds() {
    let definition = installed_definition();
    let mut config = manifest_idle_probe_config(&definition);
    config.manifest = Some(Arc::new(
        Manifest::parse_str(&screen_idle_manifest_with_title_blocker())
            .expect("title blocker manifest"),
    ));
    let probe = title_blocker_probe(config, DEFAULT_COLUMNS);
    probe.assert_ready(
        false,
        "screen evidence before the title blocker clears is stale",
    );
}

#[test]
fn manifest_idle_counts_a_final_erase_as_fresh_screen_evidence() {
    let definition = installed_definition();
    let mut config = manifest_idle_probe_config(&definition);
    config.manifest = Some(Arc::new(
        Manifest::parse_str(&screen_idle_manifest_with_title_blocker())
            .expect("title blocker manifest"),
    ));
    for columns in POPUP_CAPTURE_COLUMNS {
        let mut probe = title_blocker_probe(config.clone(), columns);
        probe.assert_ready(false, "the composer is still stale");
        // Erase the header row, leaving the screen-idle composer's placeholder.
        // The erasing CSI is the final byte sequence in this feed.
        probe.feed(b"\x1b[2;1H\x1b[2K");
        probe.assert_ready(true, "the final VT action changed the idle screen");
    }
}

#[test]
fn manifest_idle_control_output_does_not_refresh_a_stale_composer() {
    let definition = installed_definition();
    let mut config = manifest_idle_probe_config(&definition);
    config.manifest = Some(Arc::new(
        Manifest::parse_str(&screen_idle_manifest_with_title_blocker())
            .expect("title blocker manifest"),
    ));
    let controls: &[(&str, &[u8])] = &[
        ("incomplete UTF-8", b"\xe2"),
        ("ignored C1 character", b"\xc2\x80"),
        ("replacement character", "\u{fffd}".as_bytes()),
        ("combining mark at cursor origin", b"\x1b[H\xcc\x81"),
        ("cursor and style", b"\x1b[H\x1b[0m\x1b[?25h"),
        ("OSC progress", b"\x1b]9;4;0;0\x07"),
        (
            "DCS payload including BEL",
            b"\x1bPq\x07not screen text\x1b\\",
        ),
        ("split OSC prefix", b"\x1b]52;c;not screen text"),
    ];
    for columns in POPUP_CAPTURE_COLUMNS {
        for &(name, bytes) in controls {
            for fragmented in [false, true] {
                let mut probe = title_blocker_probe(config.clone(), columns);
                if fragmented {
                    for byte in bytes {
                        probe.feed(std::slice::from_ref(byte));
                        probe.assert_ready(false, name);
                    }
                } else {
                    probe.feed(bytes);
                    probe.assert_ready(false, name);
                }
            }
        }
    }
}

/// A noisy terminal stream crosses the real VT parser and Codex manifest
/// without turning each formatting control into a full-grid observation.
#[test]
fn manifest_idle_formatting_storm_has_bounded_screen_observations() {
    let definition = installed_definition();
    for columns in POPUP_CAPTURE_COLUMNS {
        let (mut probe, rows) =
            latched_popup_probe(manifest_idle_probe_config(&definition), columns);
        let height = u16::try_from(rows.len()).expect("capture height");
        let mut screen = pohunek_daemon::detect::ScreenTracker::new(height, columns);
        screen.feed(&frame_bytes(None, &rows));
        let original = screen.recent_text();
        let resets = b"\x1b[0m".repeat(4096);
        let cursor = b"\x1b[H\x1b[0m".repeat(2048);
        for bytes in [&resets, &cursor] {
            let mut observations = 0;
            screen.feed_observed(bytes, &mut |_, _| observations += 1);
            assert!(
                observations <= 1,
                "formatting-only chunk caused {observations} grid observations"
            );
            assert_eq!(screen.recent_text(), original);
            probe.feed(bytes);
            probe.assert_ready(false, "formatting never releases the popup hold");
        }
        // Style changes between every printable fragment still need only
        // the final observation when no cursor movement or wrapping occurs.
        let colored = b"\x1b[31mx\x1b[0m".repeat(usize::from(columns) / 2);
        screen.feed(b"\x1b[H");
        let mut observations = 0;
        screen.feed_observed(&colored, &mut |_, _| observations += 1);
        assert_eq!(observations, 1, "SGR does not split a printable run");
        screen.finish_observation();
        screen.reset();
        screen.feed_observed(&colored, &mut |_, _| {
            panic!("finished observation re-armed")
        });
        assert!(
            screen.recent_text().contains('x'),
            "grid updates continue after observation ends"
        );
        screen.resume_observation();
        screen.feed(b"\x1b[H");
        let mut observations = 0;
        screen.feed_observed(&colored, &mut |_, _| observations += 1);
        assert_eq!(observations, 1, "a resumed observation reports again");
        screen.resume_observation();
        screen.feed(b"\x1b[H");
        let mut observations = 0;
        screen.feed_observed(&colored, &mut |_, _| observations += 1);
        assert_eq!(
            observations, 1,
            "resuming a live observation changes nothing"
        );
    }
}

#[test]
fn the_confirmation_rules_read_the_text_after_the_last_prompt_marker() {
    let definition = installed_definition();
    for phrase in [
        "Press enter to confirm or esc to cancel",
        "tab to add notes | enter to submit answer | esc to interrupt",
        "enter to submit all",
    ] {
        let live = dialog(&["\u{203a} do it", phrase]);
        assert_eq!(
            screen_activity(&definition, &live, 80),
            Some(AgentActivity::Blocked),
            "{phrase}"
        );
        // Above the newest prompt marker the phrase is history.
        let history = dialog(&[phrase, "\u{203a} next", "reply"]);
        assert_eq!(
            screen_activity(&definition, &history, 80),
            None,
            "{phrase} before the newest prompt"
        );
    }
    // Codex 0.160 and later never draw this prompt.
    let removed = dialog(&["\u{203a} do it", "Allow command? 1. Yes"]);
    assert_eq!(screen_activity(&definition, &removed, 80), None);
}

#[test]
fn the_weak_blocker_phrases_block_anywhere_in_the_recent_screen() {
    let definition = installed_definition();
    for screen in [
        &["Apply the patch? [y/n]"][..],
        &["Do you want to proceed?", "\u{276f} 1. Yes"],
        &["Would you like to continue?", "yes or no"],
    ] {
        assert_eq!(
            screen_activity(&definition, &dialog(screen), 80),
            Some(AgentActivity::Blocked),
            "{screen:?}"
        );
    }
    for screen in [
        &["Do you want to proceed?"][..],
        &["Run it: yes (y)"],
        &["would you like"],
        &["nothing to see"],
    ] {
        assert_eq!(
            screen_activity(&definition, &dialog(screen), 80),
            None,
            "{screen:?}"
        );
    }
}

/// Idle is read from the absence of evidence: any non-blank title that is not
/// a spinner and not "Action Required" means idle, including the project name
/// Codex sets when it starts.
#[test]
fn the_terminal_title_rules_read_idle_from_the_absence_of_a_spinner() {
    let definition = installed_definition();
    let working = Some(AgentActivity::Working);
    let idle = Some(AgentActivity::Idle);
    let blocked = Some(AgentActivity::Blocked);
    for (title, expected) in [
        ("\u{280b} project", working),
        ("\u{2834} \u{2834} | project", working),
        ("\u{280b} my-thread | project", working),
        // The title-generation placeholder of an idle unnamed thread, and a
        // spinner that names nothing, are not a running turn; the idle rule
        // skips every spinner title, so they assert no state at all (#1486).
        ("\u{2834} | project", None),
        ("\u{28ff} ", None),
        ("[ ! ] Action Required | project", blocked),
        ("[ . ] Action Required | project", blocked),
        ("Action Required", blocked),
        // Blocked outranks working.
        ("\u{280b} Action Required", blocked),
        ("project", idle),
        ("Codex", idle),
        ("x \u{280b}", idle),
        ("done \u{2713}", idle),
        ("", None),
        ("   ", None),
    ] {
        assert_eq!(title_activity(&definition, title), expected, "{title:?}");
    }
}

fn process(comm: &str, cmdline: &[&str]) -> ProcessFact {
    ProcessFact {
        pid: 4242,
        pgid: 4242,
        ppid: 1,
        start_identity: StartIdentity::new(1),
        comm: comm.to_owned(),
        cmdline: cmdline
            .iter()
            .map(|argument| (*argument).to_owned())
            .collect(),
    }
}

#[test]
fn the_process_matchers_accept_the_observed_codex_process_forms() {
    let definition = installed_definition();
    let matchers = definition
        .manifest()
        .process_matchers()
        .expect("the manifest declares process matchers");

    // The binary retitles itself `codex`; its helper process keeps the kernel
    // name `codex` with a long path as argv.
    assert!(matchers.matches(&process("codex", &["codex"])));
    assert!(matchers.matches(&process(
        "codex",
        &["/home/user/.codex/packages/app-server-daemon/releases/local-1"]
    )));
    // An npm install starts `node …/@openai/codex/bin/codex.js`, which spawns
    // the native binary below the package and that binary starts the
    // app-server. The launcher matches neither pattern; the processes it
    // starts do.
    let native = "/opt/npm/lib/node_modules/@openai/codex/node_modules/@openai/codex-linux-x64/vendor/x86_64-unknown-linux-musl/bin/codex";
    assert!(!matchers.matches(&process(
        "node",
        &[
            "node",
            "/opt/npm/lib/node_modules/@openai/codex/bin/codex.js"
        ]
    )));
    assert!(matchers.matches(&process("codex", &[native])));
    assert!(matchers.matches(&process(
        "codex",
        &[
            "/home/user/.codex/packages/app-server-daemon/releases/0.160.0-x86_64-unknown-linux-musl/bin/codex",
            "app-server",
            "--listen",
            "unix://",
            "--managed-daemon"
        ]
    )));
    for cmdline in [
        &["/usr/lib/openai-codex/bin/codex"][..],
        &["/usr/lib/openai-codex/bin/codex", "resume", "0197aaaa"],
        &["codex", "--no-alt-screen"],
        &["/home/user/.npm/bin/codex"],
    ] {
        assert!(
            matchers.matches(&process("node", cmdline)),
            "{cmdline:?} by command line"
        );
    }

    for (comm, cmdline) in [
        ("zsh", vec!["zsh", "-c", "codex"]),
        ("node", vec!["node", "/opt/codex-companion.mjs"]),
        ("python3", vec!["python3", "codex.py"]),
        ("codexbar", vec!["/usr/lib/codexbar-cli/codexbar", "usage"]),
        ("bash", vec!["bash"]),
    ] {
        assert!(
            !matchers.matches(&process(comm, &cmdline)),
            "{comm} {cmdline:?}"
        );
    }
}

/// Everything the golden built-in manifest of release v0.34.2 classifies, the
/// package manifest classifies the same way: the captured frames with and
/// without their titles, and the synthetic dialogs of the rule tests. The
/// login dialogs are checked separately above. The folder dialog is checked by
/// `the_folder_trust_dialog_is_blocked_from_the_screen_alone`.
#[test]
fn the_package_manifest_behaves_like_the_builtin_manifest_on_every_frame() {
    let package = installed_definition();
    let golden = golden_definition();
    let mut compared = 0_usize;
    for frame in top_level_frames().into_iter().chain(width_frames()) {
        if frame.meaning() == Meaning::ScreenBlocked || frame.state == "login" {
            continue;
        }
        for title in [frame.title.as_deref(), None] {
            assert_eq!(
                transitions(&package, title, &frame.rows, frame.columns),
                transitions(&golden, title, &frame.rows, frame.columns),
                "{} with title {title:?}",
                frame.name
            );
            compared += 1;
        }
    }
    let synthetic: [&[&str]; 6] = [
        &["\u{203a} go", "Press enter to confirm or esc to cancel"],
        &["\u{203a} go", "enter to submit answer"],
        &["[y/n]"],
        &["Do you want to proceed?", "\u{276f} 1. Yes"],
        &["Would you like to go on?", "yes"],
        &["plain output"],
    ];
    for lines in synthetic {
        assert_eq!(
            transitions(&package, None, &dialog(lines), 80),
            transitions(&golden, None, &dialog(lines), 80),
            "{lines:?}"
        );
        compared += 1;
    }
    for title in [
        "\u{280b} x",
        "[ ! ] Action Required | x",
        "x",
        "",
        "\u{280b} Action Required",
    ] {
        assert_eq!(
            title_activity(&package, title),
            title_activity(&golden, title),
            "{title:?}"
        );
        compared += 1;
    }
    assert!(compared > 100, "frames compared: {compared}");
}
