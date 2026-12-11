//! The crash-recovery note of a session that `session.resume` relaunched after
//! a loss (`#424` rows N1 to N14).
//!
//! A whole Claude session is lost the way an out-of-memory kill loses it — the
//! daemon stops, the worker is killed and the restarted daemon classifies the
//! runtime lost in its startup pass — and the resumed agent is a fake Claude
//! that paints the recorded prompt box (or the recorded trust dialog, or
//! nothing), records every byte it reads and runs the real state hook, so the
//! sessions carry native references that resume accepts.

// Rust guideline compliant 2026-12-11

use super::*;

use pohunek_service_config::{RecoveryNoteMode, RecoveryNoteSettings};
use protocol::RecoveryNoteState;

/// The conversation the first fixture session reports.
const REFERENCE: &str = "fixture-note";
/// Profile of the fake agent these scenarios resume.
const NOTE_PROFILE: &str = "claude-note";
/// How long a note waits for the resumed agent's editable prompt; the fake
/// agent paints it at once, so only the not-ready scenario spends it.
const NOTE_READY_GRACE: Duration = Duration::from_millis(500);
/// How long a scenario tolerates a note that should have settled already.
const NOTE_SETTLE_SLACK: Duration = Duration::from_millis(750);
/// The `ready_grace` of the held scenario: long enough that the test opens the
/// gate well inside it.
const HELD_READY_GRACE: Duration = Duration::from_secs(10);
/// The `[recovery_note]` state of a relaunch whose own delivery outlives the
/// runtime it was bound to.
const STALE_READY_GRACE: Duration = Duration::from_secs(4);

/// A note that names every value the renderer supplies.
const FULL_TEMPLATE: &str = "note ${session_name} lost=${lost_at} detected=${loss_detected_at} \
                             cause=${cause} code=${cause_code} activity=${last_activity_at} \
                             id=${session_id} recovered=${recovered_at}";

/// What the fake agent paints once it starts, as the test writes it into the
/// fixture's `variant` file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Variant {
    /// Claude's prompt box: an editable prompt.
    Box,
    /// The recorded folder-trust dialog, which reads as `blocked`.
    Dialog,
    /// Nothing at all: the agent never shows readiness.
    Silent,
    /// The prompt box, but only once the test creates the gate file.
    Held,
}

impl Variant {
    /// The word the fake agent reads.
    const fn word(self) -> &'static str {
        match self {
            Self::Box => "box",
            Self::Dialog => "dialog",
            Self::Silent => "silent",
            Self::Held => "hold",
        }
    }
}

/// Host `[recovery_note]` of a scenario.
fn settings(mode: RecoveryNoteMode, template: Option<&str>) -> RecoveryNoteSettings {
    RecoveryNoteSettings {
        mode,
        template: template.map(str::to_owned),
        ready_grace: NOTE_READY_GRACE,
    }
}

/// [`settings`] with a `ready_grace` a scenario holds open on purpose.
fn settings_with_grace(
    mode: RecoveryNoteMode,
    template: Option<&str>,
    ready_grace: Duration,
) -> RecoveryNoteSettings {
    RecoveryNoteSettings {
        ready_grace,
        ..settings(mode, template)
    }
}

/// What one scenario's rig is made of.
struct Fixture {
    /// What the agent paints after the loss.
    variant: Variant,
    /// TOML appended to the served profile; the `[recovery_note]` of a
    /// scenario that overrides the host, and the `[input_rules]` of the
    /// runtime that cannot take a paste.
    profile: String,
    /// Host `[recovery_note]`.
    settings: RecoveryNoteSettings,
}

impl Fixture {
    fn new(settings: RecoveryNoteSettings) -> Self {
        Self {
            variant: Variant::Box,
            profile: String::new(),
            settings,
        }
    }

    fn variant(mut self, variant: Variant) -> Self {
        self.variant = variant;
        self
    }

    fn profile(mut self, profile: &str) -> Self {
        profile.clone_into(&mut self.profile);
        self
    }
}

/// A lost Claude session, its fake agent and the daemon that resumes it.
struct NoteRig {
    rig: ClaudeRig,
    /// Every byte the current launch of the fake agent read from its terminal.
    capture: PathBuf,
    /// One line per launch of the fake agent.
    launches: PathBuf,
    /// File the held launch waits for before it paints its prompt.
    gate: PathBuf,
    /// Profile file of the fake agent, which a scenario edits after the loss.
    profile: PathBuf,
    /// The lost sessions the fixture started, in creation order.
    sessions: Vec<SessionId>,
}

impl NoteRig {
    /// The fake agent: it records what it reads, answers the state hook and
    /// paints the screen `variant` names. It is a shell script like the
    /// `native_recovery` fixture agent: every byte goes through `dd` and
    /// `tee` into the capture, because a shell variable cannot carry the
    /// carriage return that submits a note — the record would lose the
    /// very byte a submitted note ends with. The `report` handshake reads
    /// the same bytes back: a lone carriage return (or newline) ends the
    /// line, since a cooked `read` would wait past it, and the bracketed
    /// paste framing is stripped before the hook sees the command. A failed
    /// `stty` ends the launch with a named error on its terminal instead of
    /// leaving the cooked mode to swallow the submit byte until the guard.
    const STUB: &'static str = r#"#!/bin/bash
FIXTURE=$CRASH_NOTE_FIXTURE
CAPTURE=$FIXTURE/stdin.bin
LAUNCHES=$FIXTURE/launches.log
GATE=$FIXTURE/gate
ACK=$CRASH_NOTE_ACK
HOOK=$CLAUDE_CONFIG_DIR/hooks/pohunek-agent-state.sh
if ! stty raw -echo; then
  printf 'fake note agent: stty raw -echo failed\n' >&2
  printf 'fake note agent: stty raw -echo failed\n' > "$FIXTURE/stty-error.log"
  exit 1
fi
FIRST=1
[ -s "$LAUNCHES" ] && FIRST=0
printf 'launch\n' >> "$LAUNCHES"
: > "$CAPTURE"
if [ "$FIRST" = 1 ]; then VARIANT=box; else VARIANT=$(cat "$FIXTURE/variant" 2>/dev/null | tr -d ' \n\r'); [ -z "$VARIANT" ] && VARIANT=box; fi
printf '\033[?2004h'
if [ "$VARIANT" = hold ]; then while [ ! -e "$GATE" ]; do sleep 0.02 2>/dev/null || sleep 1; done; fi
if [ "$VARIANT" = dialog ]; then cat "$FIXTURE/dialog"; elif [ "$VARIANT" != silent ]; then cat "$FIXTURE/box"; fi
LINEBUF=
while dd bs=1 count=1 2>/dev/null | tee -a "$CAPTURE" > "$FIXTURE/byte.tmp" && [ -s "$FIXTURE/byte.tmp" ]; do
  chunk=$(cat "$FIXTURE/byte.tmp")
  if [ "$chunk" = "$(printf '\r')" ] || [ -z "$chunk" ]; then
    text=$LINEBUF; LINEBUF=
    text=${text//$'\033[200~'/}; text=${text//$'\033[201~'/}
    case $text in
      'report '*)
        rest=${text#report }; source=${rest%% *}; reference=${rest#* }
        reference=$(printf '%s' "$reference" | tr -d '\r\n')
        printf '{"session_id":"%s","source":"%s"}' "$reference" "$source" | /bin/sh "$HOOK" session 2>/dev/null
        printf '%s\n' "$reference" >> "$ACK" ;;
      *'drained '*)
        drained=${text##*drained }
        drained=${drained# }
        printf '%s\n' "$drained" >> "$ACK" ;;
    esac
  else LINEBUF=$LINEBUF$chunk; fi
done
"#;

    /// Starts a Claude session of the fake agent, loses the whole host the way
    /// an out-of-memory kill does, and leaves the session `lost`.
    ///
    /// Boxed: the rig holds the session registry, whose future exceeds the
    /// `large_futures` limit with the note state of the resumed entry.
    async fn start(tag: &str, fixture: Fixture) -> Self {
        Box::pin(Self::start_inner(tag, fixture)).await
    }

    async fn start_inner(tag: &str, fixture: Fixture) -> Self {
        let mut rig = ClaudeRig::new(tag).await;
        let setup = rig.socket.dir.join("note");
        std::fs::create_dir(&setup).expect("create the note fixture directory");
        let capture = setup.join("stdin.bin");
        let launch_log = setup.join("launches.log");
        let variant = setup.join("variant");
        std::fs::write(&variant, format!("{}\n", fixture.variant.word()))
            .expect("write the screen variant");
        std::fs::write(setup.join("box"), prompt_box_screen())
            .expect("write the prompt box screen");
        std::fs::write(setup.join("dialog"), trust_dialog_screen())
            .expect("write the trust dialog screen");
        let script = setup.join("agent.sh");
        std::fs::write(&script, Self::STUB).expect("write the fake note agent");
        // The worker verifies a launch identity claim against the provider name
        // of the executable, so the image of the fake agent is a copy
        // named `claude` reached by `exec`, exactly as the Bash image of the
        // long-lived fixture agent is. The copy goes through `copy_shell_image`
        // like that image: a raw copy of a platform binary such as
        // `/usr/bin/python3` is killed on launch by macOS, while the probe in
        // `copy_shell_image` re-signs the copy ad hoc once, when the kernel
        // kills the copy, and never on a copy that runs as copied.
        let image_dir = setup.join("image");
        std::fs::create_dir(&image_dir).expect("create the fake agent image directory");
        let image = image_dir.join("claude");
        pohunek_test_support::fs::copy_shell_image("/bin/bash", &image)
            .expect("copy the fixture interpreter");
        let program = setup.join("claude");
        write_executable(
            &program,
            &official_runtimes::shell_agent_launcher("claude", &image),
        );
        let profile = rig.agents.join(format!("{NOTE_PROFILE}.toml"));
        std::fs::write(
            &profile,
            format!(
                "base = \"claude\"\n{}program = {}\nargs = [{}]\n[env]\nCLAUDE_CONFIG_DIR = {}\nCRASH_NOTE_FIXTURE = {}\nCRASH_NOTE_ACK = {}\n{}",
                official_runtimes::profile_pin("claude"),
                toml::Value::String(program.display().to_string()),
                toml::Value::String(script.display().to_string()),
                toml::Value::String(rig.config_home.display().to_string()),
                toml::Value::String(setup.display().to_string()),
                toml::Value::String(rig.ack_log.display().to_string()),
                fixture.profile,
            ),
        )
        .expect("write the fake note agent profile");

        rig.transcript(REFERENCE);
        let mut params = session_params_in(rig.cwd.to_path_buf());
        NOTE_PROFILE.clone_into(&mut params.agent);
        let session: SessionInfo = serde_json::from_value(ok_payload(
            create_session_with_params(&mut rig.control, params).await,
        ))
        .expect("create the note session");
        let id = session.id;
        rig.additional_sessions.push(id.clone());
        rig.report_for(&id, "startup", REFERENCE).await;

        rig.registry_config.recovery_note = fixture.settings;
        // The detector holds its screen verdict for the configured startup grace;
        // without the override a dialog is only classified after several seconds,
        // which no note budget covers. `Duration::ZERO` is what every other
        // screen scenario of the suite runs with.
        rig.registry_config.detection_startup_grace = Some(Duration::ZERO);
        let mut rig = rig.lose_and_restart().await;
        wait_until_lost(&mut rig.control, &id).await;
        Self {
            rig,
            capture,
            launches: launch_log,
            gate: setup.join("gate"),
            profile,
            sessions: vec![id],
        }
    }

    /// The session a scenario resumes.
    fn session(&self) -> SessionId {
        self.sessions
            .first()
            .expect("the fixture started a session")
            .clone()
    }

    async fn inspect(&mut self, id: &SessionId) -> SessionInfo {
        inspect_session(&mut self.rig.control, id).await
    }

    /// Resumes `id` as the owner would, with the caller's `recovery_note`
    /// decision on the crash-recovery note.
    async fn resume(&mut self, id: &SessionId, recovery_note: Option<bool>) -> SessionInfo {
        let params =
            protocol::SessionResumeParams::new_with_recovery_note(id.clone(), false, recovery_note);
        let request = Request::make(
            "note-resume",
            method::SESSION_RESUME,
            serde_json::to_value(params).expect("serialize resume parameters"),
        );
        let result: protocol::SessionResumeResult = serde_json::from_value(
            exchange(&mut self.rig.control, &request)
                .await
                .into_result()
                .expect("the resume of a lost session succeeds"),
        )
        .expect("session.resume result");
        result.session
    }

    /// Waits until the note of `id` leaves `pending`, then asserts it settled at
    /// `expected` and returns the session.
    async fn settled(&mut self, id: &SessionId, expected: RecoveryNoteState) -> SessionInfo {
        let control = tokio::sync::Mutex::new(&mut self.rig.control);
        let session = wait_until("the crash-recovery note to settle", || async {
            let mut control = control.lock().await;
            let session = inspect_session(&mut control, id).await;
            session
                .recovery_note
                .is_some_and(|state| state != RecoveryNoteState::Pending)
                .then_some(session)
        })
        .await;
        assert_eq!(
            session.recovery_note,
            Some(expected),
            "the note settles at one outcome",
        );
        session
    }

    /// How many launches of the fake agent the fixture recorded.
    fn launches(&self) -> usize {
        std::fs::read(&self.launches).map_or(0, |log| {
            log.split(|byte| *byte == b'\n')
                .filter(|line| !line.is_empty())
                .count()
        })
    }

    /// Waits until the fake agent has launched `count` times.
    async fn wait_launches(&self, count: usize) {
        wait_until("the fake note agent to launch", || async {
            (self.launches() >= count).then_some(())
        })
        .await;
    }

    /// Every byte the current launch of the fake agent has read so far.
    fn captured(&self) -> Vec<u8> {
        std::fs::read(&self.capture).unwrap_or_default()
    }

    /// The bytes the current launch read, once they hold `marker`; a guard
    /// timeout names what the launch left behind, so a stub that died
    /// before reading (its `stty` failure is recorded beside the capture)
    /// shows its error instead of an unexplained hang.
    async fn captured_until(&self, marker: &[u8]) -> Vec<u8> {
        let _report = LaunchDiagnostics::new(&self.capture);
        read_file_until(&self.capture, marker).await
    }

    /// Lets the held launch paint its prompt.
    fn open_gate(&self) {
        std::fs::write(&self.gate, b"open\n").expect("open the readiness gate");
    }

    /// Waits one note grace plus slack and returns what the agent read, which
    /// is how a scenario proves that nothing was written.
    async fn captured_after_the_grace(&self) -> Vec<u8> {
        // timing-allowed: #424 a note that never arrives is an absence; only elapsed real time can show it.
        tokio::time::sleep(NOTE_READY_GRACE + NOTE_SETTLE_SLACK).await;
        self.captured()
    }
}

/// Prints what the launch left behind when a capture wait panics: the
/// capture (already reported by `read_file_until`) plus the stub's named
/// `stty` error file, so a launch that died before reading shows why
/// instead of hanging to the guard with no diagnosis.
struct LaunchDiagnostics<'a>(&'a Path);

impl<'a> LaunchDiagnostics<'a> {
    fn new(capture: &'a Path) -> Self {
        Self(capture)
    }
}

impl Drop for LaunchDiagnostics<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let error_log = self.0.with_file_name("stty-error.log");
            match std::fs::read_to_string(&error_log) {
                Ok(message) => eprintln!("{}: {}", error_log.display(), message.trim()),
                Err(error) => eprintln!("{} is unreadable: {error}", error_log.display()),
            }
        }
    }
}

/// Waits until the daemon's startup pass classifies `id` as lost.
async fn wait_until_lost(control: &mut Framed<UnixStream, LinesCodec>, id: &SessionId) {
    let control = tokio::sync::Mutex::new(control);
    wait_until(
        "the daemon to classify the note session as lost",
        || async {
            let mut control = control.lock().await;
            let runtime = inspect_session(&mut control, id).await.runtime?;
            (runtime.state == protocol::RuntimeState::Lost).then_some(())
        },
    )
    .await;
}

/// The recorded prompt box Claude paints above its input line.
fn prompt_box_screen() -> Vec<u8> {
    CLAUDE_PROMPT_BOX_SCREEN.as_bytes().to_vec()
}

/// The recorded folder-trust dialog, as Claude paints it.
fn trust_dialog_screen() -> Vec<u8> {
    let trust = std::fs::read_to_string(
        pohunek_test_support::workspace_root().join("compat/claude/screens/trust.txt"),
    )
    .expect("read the recorded trust dialog");
    format!("\x1b[2J\x1b[H{}", trust.trim_end().replace('\n', "\r\n")).into_bytes()
}

/// The substring of `text` between `start` and `end`, both excluded.
fn between<'a>(text: &'a str, start: &str, end: &str) -> &'a str {
    let rest = text
        .split_once(start)
        .unwrap_or_else(|| panic!("{start:?} appears in {text:?}"))
        .1;
    rest.split_once(end)
        .unwrap_or_else(|| panic!("{end:?} follows {start:?} in {text:?}"))
        .0
}

/// The text the rendered note carries after `marker`, to the end of the note.
fn after<'a>(text: &'a str, marker: &str) -> &'a str {
    text.split_once(marker)
        .unwrap_or_else(|| panic!("{marker:?} appears in {text:?}"))
        .1
        .trim_end_matches('\r')
}

/// The raw capture as text, for the scenarios that read a submitted note.
///
/// The fixture's runtime takes no bracketed paste, so a submitted note
/// reaches it as plain text and one carriage return submits it; the caller
/// asserts that byte explicitly on the raw capture.
fn note_body(captured: &[u8]) -> String {
    let text = std::str::from_utf8(captured).expect("the note is UTF-8");
    assert!(
        !text.contains('\u{1b}'),
        "the note carries no terminal framing: {text:?}"
    );
    text.to_owned()
}

/// The token a scenario writes after the prefilled note to prove the agent
/// drained its input: the fake agent appends it to the ack log line by line,
/// so once the token is acked every byte before it has been read.
const DRAINED_TOKEN: &str = "drained-note";

/// Waits until the fake agent has read every byte ahead of a `drained`
/// sentinel the scenario typed after the note, then returns the raw
/// capture.
///
/// PTY writes from one session are ordered, and the agent reads them in
/// order, so the acked token proves the note ahead of it was drained —
/// the capture is complete, and a stray carriage return on the prefill
/// would still be in it. The order itself comes from the scenario
/// awaiting the note bytes in the capture (`captured_until`) and from the
/// per-session input gate inside the daemon, which serializes the
/// sentinel's `session.input` write behind the note delivery; the
/// sentinel goes out with `wait: None`, so no readiness waiting is
/// involved. The sentinel arrives on the prefill's own line — the prefill
/// submits nothing — so the stub acks it off the accumulated line, and
/// the raw capture shows the two texts back to back with no byte between
/// them.
async fn drained_capture(rig: &mut NoteRig, id: &SessionId) -> String {
    let sentinel = format!("drained {DRAINED_TOKEN}");
    let submitted = input_session(&mut rig.rig.control, id, &sentinel).await;
    assert!(submitted.accepted, "the drain sentinel is accepted");
    read_file_until(&rig.rig.ack_log, DRAINED_TOKEN.as_bytes()).await;
    let captured = rig.captured();
    let text = std::str::from_utf8(&captured).expect("the capture is UTF-8");
    assert!(
        !text.contains('\u{1b}'),
        "the note carries no terminal framing: {text:?}"
    );
    text.to_owned()
}

/// The default note is submitted, and it names the values of the record it
/// recovers — row N3 with the rendering of row N4.
#[tokio::test]
async fn the_default_note_is_submitted_with_the_values_of_the_lost_runtime() {
    let mut rig = NoteRig::start(
        "note-submit",
        Fixture::new(settings(RecoveryNoteMode::Submit, Some(FULL_TEMPLATE))),
    )
    .await;
    let id = rig.session();
    let lost = rig.inspect(&id).await;
    let runtime = lost.runtime.clone().expect("a lost session has a runtime");

    let resumed = rig.resume(&id, None).await;
    assert_eq!(
        resumed.recovery_note,
        Some(RecoveryNoteState::Pending),
        "the resume answers before the note is written",
    );
    let settled = rig.settled(&id, RecoveryNoteState::Submitted).await;
    assert_eq!(
        settled.runtime.as_ref().map(|runtime| &runtime.state),
        Some(&protocol::RuntimeState::Live)
    );

    let captured = rig.captured_until(b"\r").await;
    let raw_body = note_body(&captured);
    assert!(
        raw_body.ends_with('\r') && !raw_body[..raw_body.len() - 1].contains('\r'),
        "the submitted note ends with exactly one submit byte: {raw_body:?}"
    );
    let body = raw_body.trim_end_matches('\r');
    let detected = runtime
        .loss_detected_at
        .clone()
        .expect("a lost runtime records when it was detected");
    let activity = lost
        .native_last_activity_at
        .clone()
        .expect("the reported conversation carries its activity instant");
    let name = lost.name.clone().unwrap_or_else(|| lost.id.0.clone());
    let expected = [
        format!("note {name}"),
        format!("lost={detected}"),
        format!("detected={detected}"),
        format!("activity={activity}"),
        format!("id={}", lost.id.0),
    ];
    assert!(
        !body.contains("${"),
        "every variable is substituted: {body:?}"
    );
    for needle in &expected {
        assert!(body.contains(needle.as_str()), "{needle:?} in {body:?}");
    }
    assert_eq!(
        between(body, "cause=", " code="),
        runtime.loss_message(),
        "the cause is the readable verdict of the loss",
    );
    assert!(
        !between(body, "code=", " activity=").is_empty(),
        "the loss carries a machine code: {body:?}",
    );
    OffsetDateTime::parse(after(body, "recovered="), &Rfc3339)
        .expect("the recovered at instant is RFC 3339");
    rig.rig.abandon().await;
}

/// A prepared note waits at the agent's prompt — row N2 with the pending
/// answer of row N11.
#[tokio::test]
async fn a_prefilled_note_is_typed_without_a_submit() {
    let mut rig = NoteRig::start(
        "note-prefill",
        Fixture::new(settings(
            RecoveryNoteMode::Prefill,
            Some("note ${session_id}"),
        )),
    )
    .await;
    let id = rig.session();

    let resumed = rig.resume(&id, None).await;
    assert_eq!(resumed.recovery_note, Some(RecoveryNoteState::Pending));
    rig.settled(&id, RecoveryNoteState::Prefilled).await;

    rig.captured_until(format!("note {}", id.0).as_bytes())
        .await;
    // The sentinel drains the input, so the raw capture is complete: a
    // stray carriage return on the prefill would still be in it.
    let raw = drained_capture(&mut rig, &id).await;
    assert_eq!(
        raw,
        format!("note {}drained {DRAINED_TOKEN}\r", id.0),
        "the prefill carries no submit byte",
    );
    rig.rig.abandon().await;
}

/// A hold on the agent's readiness keeps the note pending and the terminal
/// empty until the prompt shows — the holding half of row N11.
#[tokio::test]
async fn a_note_reaches_the_agent_only_after_it_shows_readiness() {
    let mut rig = NoteRig::start(
        "note-held",
        Fixture::new(settings_with_grace(
            RecoveryNoteMode::Prefill,
            Some("held ${session_id}"),
            HELD_READY_GRACE,
        ))
        .variant(Variant::Held),
    )
    .await;
    let id = rig.session();

    let resumed = rig.resume(&id, None).await;
    assert_eq!(resumed.recovery_note, Some(RecoveryNoteState::Pending));
    rig.wait_launches(2).await;
    // timing-allowed: #424 the agent shows no prompt, so the note not arriving inside the grace is an absence.
    tokio::time::sleep(NOTE_READY_GRACE).await;
    assert!(
        rig.captured().is_empty(),
        "an agent without a prompt reads nothing: {:?}",
        String::from_utf8_lossy(&rig.captured()),
    );
    assert_eq!(
        rig.inspect(&id).await.recovery_note,
        Some(RecoveryNoteState::Pending),
    );

    rig.open_gate();
    rig.settled(&id, RecoveryNoteState::Prefilled).await;
    rig.captured_until(format!("held {}", id.0).as_bytes())
        .await;
    // The sentinel drains the input, so the raw capture is complete: a
    // stray carriage return on the prefill would still be in it.
    let raw = drained_capture(&mut rig, &id).await;
    assert_eq!(
        raw,
        format!("held {}drained {DRAINED_TOKEN}\r", id.0),
        "the note follows the prompt without a submit byte",
    );
    rig.rig.abandon().await;
}

/// The host switch that turns the note off — row N1.
#[tokio::test]
async fn an_off_note_is_disabled_and_writes_nothing() {
    let mut rig = NoteRig::start(
        "note-off",
        Fixture::new(settings(RecoveryNoteMode::Off, None)),
    )
    .await;
    let id = rig.session();

    let resumed = rig.resume(&id, None).await;
    assert_eq!(resumed.recovery_note, Some(RecoveryNoteState::Disabled));
    rig.wait_launches(2).await;
    assert!(
        rig.captured_after_the_grace().await.is_empty(),
        "the disabled note wrote nothing",
    );
    assert_eq!(
        rig.inspect(&id).await.recovery_note,
        Some(RecoveryNoteState::Disabled),
    );
    rig.rig.abandon().await;
}

/// The caller's per-call opt-out — row N10.
#[tokio::test]
async fn the_caller_opt_out_disables_the_note_of_a_prefilling_host() {
    let mut rig = NoteRig::start(
        "note-opt-out",
        Fixture::new(settings(
            RecoveryNoteMode::Prefill,
            Some("note ${session_id}"),
        )),
    )
    .await;
    let id = rig.session();

    let resumed = rig.resume(&id, Some(false)).await;
    assert_eq!(
        resumed.recovery_note,
        Some(RecoveryNoteState::Disabled),
        "the caller's decision wins over the host",
    );
    rig.wait_launches(2).await;
    assert!(rig.captured_after_the_grace().await.is_empty());
    rig.rig.abandon().await;
}

/// A template that names a variable the daemon does not know never blocks the
/// resume — row N5.
#[tokio::test]
async fn an_unknown_template_variable_is_reported_and_writes_nothing() {
    let mut rig = NoteRig::start(
        "note-invalid-template",
        Fixture::new(settings(
            RecoveryNoteMode::Submit,
            Some("lost ${not_a_variable}"),
        )),
    )
    .await;
    let id = rig.session();

    let resumed = rig.resume(&id, None).await;
    assert_eq!(
        resumed.recovery_note,
        Some(RecoveryNoteState::TemplateInvalid),
        "a template that can never render settles with the resume answer",
    );
    assert_eq!(
        resumed.runtime.as_ref().map(|runtime| &runtime.state),
        Some(&protocol::RuntimeState::Live)
    );
    rig.wait_launches(2).await;
    assert!(rig.captured_after_the_grace().await.is_empty());
    assert_eq!(
        rig.inspect(&id).await.recovery_note,
        Some(RecoveryNoteState::TemplateInvalid),
    );
    rig.rig.abandon().await;
}

/// An unusable template of the session's profile settles at once and opens no
/// readiness wait — row N5 for the layer that overrides the host.
#[tokio::test]
async fn an_unknown_profile_template_settles_without_waiting_for_readiness() {
    let mut rig = NoteRig::start(
        "note-invalid-profile",
        Fixture::new(settings(RecoveryNoteMode::Submit, None))
            // An agent that never shows a prompt: a note that waited for one
            // could only answer `pending` and then `not_ready`.
            .variant(Variant::Silent)
            .profile("[recovery_note]\ntemplate = \"lost ${not_a_variable}\"\n"),
    )
    .await;
    let id = rig.session();

    let resumed = rig.resume(&id, None).await;
    assert_eq!(
        resumed.recovery_note,
        Some(RecoveryNoteState::TemplateInvalid),
        "the profile template overrides the host and settles with the answer",
    );
    rig.wait_launches(2).await;
    assert!(rig.captured_after_the_grace().await.is_empty());
    assert_eq!(
        rig.inspect(&id).await.recovery_note,
        Some(RecoveryNoteState::TemplateInvalid),
        "the state never moves to a readiness verdict",
    );
    rig.rig.abandon().await;
}

/// A delivery is bound to the runtime it started for: when the resumed runtime
/// is lost again and a later relaunch replaces it, the stale delivery neither
/// writes into the replacement nor overwrites its settled note.
#[tokio::test]
async fn a_stale_delivery_never_settles_the_runtime_that_replaced_it() {
    let mut rig = NoteRig::start(
        "note-stale-delivery",
        Fixture::new(settings_with_grace(
            RecoveryNoteMode::Prefill,
            Some("note ${session_id}"),
            STALE_READY_GRACE,
        ))
        .variant(Variant::Held),
    )
    .await;
    let id = rig.session();

    // The first relaunch shows no prompt, so its note waits out the grace.
    let first = rig.resume(&id, None).await;
    assert_eq!(first.recovery_note, Some(RecoveryNoteState::Pending));
    rig.wait_launches(2).await;
    // Its runtime is lost again while the note still waits, and the next
    // relaunch registers a new one under the same session id.
    rig.rig.kill_live_and_wait_lost(&id).await;
    let second = rig.resume(&id, None).await;
    assert_eq!(second.recovery_note, Some(RecoveryNoteState::Pending));
    rig.wait_launches(3).await;

    // Only the relaunch that is live now reaches its prompt.
    rig.open_gate();
    rig.settled(&id, RecoveryNoteState::Prefilled).await;

    // The first delivery's deadline passes here; the runtime it was bound to is
    // long gone, so the state of the live one must not move.
    // timing-allowed: #424 the deadline of the stale delivery is real elapsed time.
    tokio::time::sleep(STALE_READY_GRACE).await;
    assert_eq!(
        rig.inspect(&id).await.recovery_note,
        Some(RecoveryNoteState::Prefilled),
        "a replaced runtime keeps the note its own delivery settled",
    );
    let bytes = rig.captured();
    let captured = std::str::from_utf8(&bytes).expect("the note is UTF-8");
    assert_eq!(
        captured.matches("note ").count(),
        1,
        "exactly one delivery reached the agent: {captured:?}",
    );
    rig.rig.abandon().await;
}

/// A template cannot end its own paste framing — the first half of row N9.
#[tokio::test]
async fn a_note_that_could_close_its_own_paste_is_refused() {
    let mut rig = NoteRig::start(
        "note-escaped",
        Fixture::new(settings(
            RecoveryNoteMode::Submit,
            Some("note \u{1b}[201~\r injected"),
        )),
    )
    .await;
    let id = rig.session();

    let resumed = rig.resume(&id, None).await;
    assert_eq!(resumed.recovery_note, Some(RecoveryNoteState::Pending));
    rig.settled(&id, RecoveryNoteState::Refused).await;
    rig.wait_launches(2).await;
    assert!(rig.captured_after_the_grace().await.is_empty());
    rig.rig.abandon().await;
}

/// A multi-line prefill on a runtime without bracketed paste would submit
/// itself — the second half of row N9.
#[tokio::test]
async fn a_multiline_prefill_without_bracketed_paste_is_refused() {
    let mut rig = NoteRig::start(
        "note-unframed",
        Fixture::new(settings(RecoveryNoteMode::Prefill, None)).profile(
            "[recovery_note]\nmode = \"prefill\"\ntemplate = \"first line\\nsecond line\"\n\
             [input_rules]\nbracketed_paste = false\nsubmit_delay_ms = 0\n",
        ),
    )
    .await;
    let id = rig.session();

    let resumed = rig.resume(&id, None).await;
    assert_eq!(resumed.recovery_note, Some(RecoveryNoteState::Pending));
    rig.settled(&id, RecoveryNoteState::Refused).await;
    rig.wait_launches(2).await;
    assert!(rig.captured_after_the_grace().await.is_empty());
    rig.rig.abandon().await;
}

/// A visible approval dialog outranks the note — row N7.
#[tokio::test]
async fn an_agent_waiting_at_a_dialog_gets_no_note() {
    let mut rig = NoteRig::start(
        "note-blocked",
        Fixture::new(settings(
            RecoveryNoteMode::Submit,
            Some("note ${session_id}"),
        ))
        .variant(Variant::Dialog),
    )
    .await;
    let id = rig.session();

    let resumed = rig.resume(&id, None).await;
    assert_eq!(resumed.recovery_note, Some(RecoveryNoteState::Pending));
    rig.settled(&id, RecoveryNoteState::Blocked).await;
    assert!(rig.captured().is_empty(), "the dialog reads nothing");
    rig.rig.abandon().await;
}

/// An agent that never shows a prompt gets no note — row N8.
#[tokio::test]
async fn a_silent_agent_runs_out_of_the_grace_without_a_note() {
    let mut rig = NoteRig::start(
        "note-not-ready",
        Fixture::new(settings(
            RecoveryNoteMode::Submit,
            Some("note ${session_id}"),
        ))
        .variant(Variant::Silent),
    )
    .await;
    let id = rig.session();

    let resumed = rig.resume(&id, None).await;
    assert_eq!(resumed.recovery_note, Some(RecoveryNoteState::Pending));
    rig.settled(&id, RecoveryNoteState::NotReady).await;
    assert!(rig.captured().is_empty());
    rig.rig.abandon().await;
}

/// Editing `[recovery_note]` after the launch neither changes the pinned
/// profile nor blocks the resume — row N6.
#[tokio::test]
async fn an_edited_profile_note_neither_changes_the_profile_nor_blocks_resume() {
    let mut rig = NoteRig::start(
        "note-profile-edit",
        Fixture::new(settings(
            RecoveryNoteMode::Off,
            Some("the host note ${session_id}"),
        ))
        .profile("[recovery_note]\nmode = \"prefill\"\ntemplate = \"first note\"\n"),
    )
    .await;
    let id = rig.session();
    let profile = std::fs::read_to_string(&rig.profile).expect("read the served profile");
    std::fs::write(
        &rig.profile,
        profile.replace(
            "[recovery_note]\nmode = \"prefill\"\ntemplate = \"first note\"",
            "[recovery_note]\nmode = \"submit\"\ntemplate = \"edited note ${session_id}\"",
        ),
    )
    .expect("edit the served profile's recovery note");

    let resumed = rig.resume(&id, None).await;
    assert_eq!(
        resumed.recovery_note,
        Some(RecoveryNoteState::Pending),
        "the edited note applies without an agent_profile_changed refusal",
    );
    rig.settled(&id, RecoveryNoteState::Submitted).await;
    let note = format!("edited note {}", id.0);
    let captured = rig.captured_until(note.as_bytes()).await;
    assert_eq!(
        note_body(&captured).trim_end_matches('\r'),
        note,
        "the resume renders the note the profile names now",
    );
    rig.rig.abandon().await;
}
