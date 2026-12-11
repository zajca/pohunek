//! Startup-dialog captures of a real Codex.
//!
//! The screens of the startup surfaces — sign-in, API-key entry, folder trust,
//! the incompatible-settings dialog and the update popup — plus the screenshots
//! of every other state are recorded here, because they share one fixture: a
//! fresh `CODEX_HOME`, a loopback Responses stub and the recording root. They
//! are `#[ignore]`d and write only into `POHUNEK_CODEX_CAPTURE_DIR`.

// Rust guideline compliant 2026-10-13

use super::*;

/// How [`Fixture::start_with`] seeds the Codex config home before Codex runs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum HomeSeed {
    /// The stub provider config: Codex starts at its composer without a
    /// credential, so startup dialogs that need a configured home
    /// (folder trust) are the only surface it shows.
    Stub,
    /// No `config.toml` at all, the way a host that has never run Codex looks:
    /// Codex opens on its first-run sign-in choices and their API-key entry.
    Fresh,
    /// The stub provider config with the startup update check on and a cached
    /// newer release, so Codex draws its update popup without a network call.
    UpdateAvailable,
}

impl HomeSeed {
    /// The `check_for_update_on_startup` value of the seed's config.
    fn checks_for_updates(self) -> bool {
        self == Self::UpdateAvailable
    }
}

/// The release the update popup announces in a [`HomeSeed::UpdateAvailable`]
/// capture. It only has to sort above the locked release: Codex draws the popup
/// for any cached version newer than its own.
const ANNOUNCED_RELEASE: &str = "0.174.0";

/// Writes the `version.json` Codex reads before it checks the network: a fresh
/// check time (so the capture run stays offline) and a newer release.
fn write_update_cache(codex_home: &Path) {
    let checked_at = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .expect("format the check time");
    let cache = serde_json::json!({
        "latest_version": ANNOUNCED_RELEASE,
        "last_checked_at": checked_at,
        "dismissed_version": serde_json::Value::Null,
    });
    fs::write(codex_home.join("version.json"), format!("{cache}\n"))
        .expect("write the update cache");
}

/// The release the `codex` on `PATH` reports, from the locked banner
/// `codex-cli <release>`.
fn real_codex_version() -> String {
    let banner = real_codex_banner();
    banner.trim().rsplit_once(' ').map_or_else(
        || panic!("the banner {banner:?} names a release"),
        |(_, version)| version.to_owned(),
    )
}

impl Fixture {
    /// [`Self::start`] with a chosen Codex config home and extra profile
    /// arguments, which the startup-dialog captures need: a first-run home has
    /// no configuration at all, and the managed-daemon dialog needs a feature
    /// override.
    pub(super) async fn start_with(seed: HomeSeed, args: &[String]) -> Self {
        let key = test_key();
        let anchor =
            HostTrustAnchor::new(vec![root_of(&key, WINDOW_START, WINDOW_END)], Vec::new())
                .expect("the test trust anchor");
        let harness = Harness::start_with_trust(CatalogTrust::Loaded(anchor)).await;
        let processes = ProcessGuard::new(harness.env.root());
        let digest = install_package(&harness, &key).await;
        let stub = ResponsesStub::start();
        let codex_home = harness.env.root().join("codex-home");
        fs::create_dir_all(&codex_home).expect("create the Codex home");
        // Approval and sandbox policy are top-level keys and must precede the
        // provider table.
        let config = format!(
            "model = \"{model}\"\nmodel_provider = \"stub\"\napproval_policy = \"on-request\"\nsandbox_mode = \"read-only\"\ncheck_for_update_on_startup = {check_updates}\n\n[analytics]\nenabled = false\n\n[features]\n{offline_features}\n\n[model_providers.stub]\nname = \"stub\"\nbase_url = \"{base}\"\nwire_api = \"responses\"\nrequires_openai_auth = false\n",
            model = responses_stub::MODEL_ID,
            check_updates = seed.checks_for_updates(),
            base = stub.base_url(),
            offline_features = OFFLINE_FEATURES,
        );
        match seed {
            // A home Codex has never run in: no credential, no config, so it
            // opens on its first-run sign-in choices.
            HomeSeed::Fresh => {}
            HomeSeed::Stub => {
                fs::write(codex_home.join("config.toml"), config).expect("write config.toml");
            }
            HomeSeed::UpdateAvailable => {
                fs::write(codex_home.join("config.toml"), config).expect("write config.toml");
                write_update_cache(&codex_home);
            }
        }
        let fixture = Self {
            processes,
            harness,
            stub,
            codex_home,
            digest,
        };
        fixture.write_profile_with_args(PROFILE, None, args);
        fixture
    }
}

/// Columns the first-run login and API-key-entry dialogs are captured at: the
/// widths the JSON fixtures of those surfaces already covered.
const STARTUP_DIALOG_COLUMNS: [u16; 2] = [80, 160];

/// Columns the folder trust dialog is captured at, from the narrowest width the
/// rule covers to the widest measured terminal.
const TRUST_DIALOG_COLUMNS: [u16; 4] = [20, 30, 80, 160];

/// Rows of every startup-dialog JSON fixture, tall enough for the complete
/// dialog including its hints.
const DIALOG_ROWS: u16 = 40;

/// Subdirectory of the screens that holds the startup update popup captures.
/// Its tail is the [`POPUP_CAPTURES_DIR`] of the tests that read them.
const UPDATE_POPUP_SUBDIR: &str = "update-popup";

impl Fixture {
    pub(super) async fn input(&self, id: &str, text: &str) {
        let (code, sent) = self.harness.json(&["session", "input", id, text]).await;
        assert_eq!(code, 0, "{sent}");
    }

    /// Starts a session with an explicit terminal size and returns its id.
    ///
    /// The startup-dialog fixtures record the exact rows Codex fitted into the
    /// terminal, so the capture creates the session at the captured size instead
    /// of resizing it afterwards.
    async fn new_session_sized(&self, name: &str, cwd: &Path, columns: u16, rows: u16) -> String {
        let columns = columns.to_string();
        let rows = rows.to_string();
        let (code, launched) = self
            .harness
            .json(&[
                "session",
                "new",
                "--agent",
                PROFILE,
                "--cwd",
                path_str(cwd),
                "--name",
                name,
                "--cols",
                &columns,
                "--rows",
                &rows,
            ])
            .await;
        assert_eq!(code, 0, "{launched}");
        launched["ok"]["id"]
            .as_str()
            .expect("session id")
            .to_owned()
    }

    /// Records the startup dialog on screen as `<name>.json`: the release the
    /// capture ran on, its width, the rows Codex fitted and the raw PTY bytes
    /// behind them, so the daemon's scenario tests can replay the very bytes a
    /// real Codex wrote. The startup dialogs set no terminal title.
    async fn capture_dialog(&self, directory: &Path, id: &str, name: &str, columns: u16) {
        let (title, rows) = self.screen(id).await;
        assert!(
            title.is_none(),
            "{name} is a first-run dialog and sets no terminal title: {title:?}"
        );
        let raw = self.raw_output(id).await;
        capture::write_dialog_capture(
            directory,
            name,
            &real_codex_version(),
            columns,
            path_str(self.harness.env.root()),
            &rows,
            &raw,
        );
    }

    /// Writes `keys` into the session through `pohunek attach`, the way an owner
    /// answers a dialog: the daemon refuses plain `session input` while a visible
    /// dialog holds the session. Reaching end of file detaches again.
    async fn send_attach_keys(&self, id: &str, keys: &[u8]) {
        let mut command = self
            .harness
            .env
            .tokio_command(pohunek_test_support::bin_exe("pohunek"));
        command
            .args(["attach", id])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn().expect("spawn pohunek attach");
        let mut stdin = child.stdin.take().expect("piped attach stdin");
        tokio::io::AsyncWriteExt::write_all(&mut stdin, keys)
            .await
            .expect("write the keys");
        drop(stdin);
        let output = pohunek_test_support::wait::guard(
            "the attach that answers the dialog to exit",
            child.wait_with_output(),
        )
        .await
        .expect("wait for pohunek attach");
        assert!(
            output.status.success(),
            "pohunek attach failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Records the session's screen and title as `<name>` below `directory`.
    async fn capture(&self, directory: &Path, id: &str, name: &str) {
        let (title, rows) = self.screen(id).await;
        capture::write_capture(
            directory,
            name,
            path_str(self.harness.env.root()),
            title.as_deref(),
            &rows,
        );
    }

    async fn resize(&self, id: &str, columns: u16) {
        let (code, resized) = self
            .harness
            .json(&[
                "session",
                "resize",
                id,
                "--cols",
                &columns.to_string(),
                "--rows",
                capture::CAPTURE_ROWS,
            ])
            .await;
        assert_eq!(code, 0, "{resized}");
        // timing-allowed: #146 capture-only redraw pause; the screen tracker exposes no redraw-complete signal
        tokio::time::sleep(Duration::from_millis(REDRAW_PAUSE_MS)).await;
    }

    /// Records the current state at every width as `widths/<state>_w<columns>`,
    /// waiting for the screen to stop changing first when `settle`, then
    /// restores the default width.
    async fn capture_widths(&self, directory: &Path, id: &str, state: &str, settle: bool) {
        let widths = directory.join("widths");
        for columns in capture::CAPTURE_WIDTHS {
            self.resize(id, columns).await;
            if settle {
                let previous = std::cell::RefCell::new(self.screen(id).await);
                wait_until(&format!("{state} to settle at {columns}"), || async {
                    // timing-allowed: #146 capture-only redraw pause; the screen tracker exposes no redraw-complete signal
                    tokio::time::sleep(Duration::from_millis(REDRAW_PAUSE_MS)).await;
                    let current = self.screen(id).await;
                    let stable = current == *previous.borrow();
                    *previous.borrow_mut() = current;
                    stable.then_some(())
                })
                .await;
            }
            self.capture(&widths, id, &format!("{state}_w{columns}"))
                .await;
        }
        self.resize(id, DEFAULT_COLUMNS).await;
    }

    /// Every retained raw output byte of the session's current runtime.
    pub(super) async fn raw_output(&self, id: &str) -> Vec<u8> {
        let (code, inspected) = self.harness.json(&["session", "inspect", id]).await;
        assert_eq!(code, 0, "{inspected}");
        let runtime = &inspected["ok"]["runtime"];
        let worker = runtime["worker_instance_id"].as_str().expect("worker id");
        let generation = json_scalar(&runtime["runtime_generation"]);
        let mut bytes = Vec::new();
        let mut offset = "0".to_owned();
        loop {
            let (code, page) = self
                .harness
                .json(&[
                    "session",
                    "output",
                    id,
                    "--worker-instance-id",
                    worker,
                    "--runtime-generation",
                    &generation,
                    "--after-offset",
                    &offset,
                    "--max-bytes",
                    OUTPUT_PAGE_BYTES,
                ])
                .await;
            assert_eq!(code, 0, "{page}");
            bytes.extend(capture::output_bytes(&page));
            offset = json_scalar(&page["ok"]["next_offset"]);
            if page["ok"]["has_more"] != true {
                return bytes;
            }
        }
    }

    /// Records the ordered root program-status records seen so far as
    /// `<name>.program-status`.
    async fn capture_program_status(&self, directory: &Path, id: &str, name: &str) {
        let raw = self.raw_output(id).await;
        capture::write_program_status(directory, name, &raw);
    }
}

/// A JSON number or string as a command-line argument.
fn json_scalar(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_owned)
}

/// The directory the capture test writes to, from `POHUNEK_CODEX_CAPTURE_DIR`.
fn capture_directory() -> Option<PathBuf> {
    let Some(directory) = std::env::var_os(CAPTURE_VARIABLE).map(PathBuf::from) else {
        eprintln!("{CAPTURE_VARIABLE} is not set; nothing captured");
        return None;
    };
    require_real_codex();
    assert!(directory.is_absolute(), "{CAPTURE_VARIABLE} is absolute");
    fs::create_dir_all(&directory).expect("create the capture directory");
    Some(directory)
}

/// Records the screens of a real Codex into the directory named by
/// `POHUNEK_CODEX_CAPTURE_DIR`: idle, a held turn, the screen after a turn and
/// a tool approval, each at every width, with the program-status sequence of
/// each scenario. The run needs no network beyond the loopback stub. Without
/// the variable the test does nothing.
#[tokio::test]
#[ignore = "refreshes compat/codex/screens from a real `codex`; run with POHUNEK_CODEX_CAPTURE_DIR and --ignored"]
async fn capture_the_real_codex_screens() {
    let Some(directory) = capture_directory() else {
        return;
    };
    let recording = capture::RecordingRoot::new("codex");
    let fixture = Fixture::start().await;

    let id = fixture
        .new_session_in("states", &recording.directory("cwd"))
        .await["id"]
        .as_str()
        .expect("session id")
        .to_owned();
    fixture.wait_activity(&id, "idle").await;
    fixture.wait_screen_line(&id, "Ask Codex").await;
    fixture.capture(&directory, &id, "idle").await;
    fixture.capture_widths(&directory, &id, "idle", true).await;
    fixture
        .capture_program_status(&directory, &id, "idle")
        .await;

    fixture
        .input(&id, &format!("{} {PROMPT}", responses_stub::HOLD_MARKER))
        .await;
    fixture.wait_activity(&id, "working").await;
    fixture.wait_screen_line(&id, WORKING_ROW_MARK).await;
    fixture.capture(&directory, &id, "working_early").await;
    fixture
        .wait_screen_line(&id, responses_stub::FIRST_CHUNK)
        .await;
    fixture.capture(&directory, &id, "working_stream").await;
    fixture
        .capture_widths(&directory, &id, "working_stream", false)
        .await;

    fixture.stub.open_gate();
    fixture.wait_activity(&id, "idle").await;
    fixture
        .wait_screen_line(&id, responses_stub::SECOND_CHUNK.trim())
        .await;
    fixture.capture(&directory, &id, "idle_after_turn").await;
    fixture
        .capture_widths(&directory, &id, "idle_after_turn", true)
        .await;
    fixture
        .capture_program_status(&directory, &id, "turn")
        .await;

    fixture
        .input(&id, &format!("{} run it", responses_stub::APPROVAL_MARKER))
        .await;
    fixture.wait_activity(&id, "blocked").await;
    fixture
        .wait_screen_line(&id, "Would you like to run the following command?")
        .await;
    fixture.capture(&directory, &id, "approval").await;
    fixture
        .capture_widths(&directory, &id, "approval", true)
        .await;
    fixture
        .capture_program_status(&directory, &id, "approval")
        .await;

    let raw = fixture.raw_output(&id).await;
    fs::write(
        directory.join(ALTERNATE_SCREEN_FACT),
        format!(
            "{}\n",
            raw.windows(8).any(|window| window == b"\x1b[?1049h")
        ),
    )
    .expect("write the alternate-screen fact");
    fixture.stop(&id).await;
    fixture.finish().await;
}

/// Records the screens of a real Codex that keeps a background terminal after
/// its turn: the turn that starts the command, then the idle composer with the
/// background-terminal footer, with the program-status sequence of the run.
#[tokio::test]
#[ignore = "refreshes compat/codex/screens from a real `codex`; run with POHUNEK_CODEX_CAPTURE_DIR and --ignored"]
async fn capture_the_real_codex_background_terminal_screens() {
    let Some(directory) = capture_directory() else {
        return;
    };
    // The screens go to `background/`; the program-status sequence stays beside
    // the other sequences, where the scenarios read it.
    let screens = directory.join(BACKGROUND_SUBDIR);
    let recording = capture::RecordingRoot::new("codex");
    let fixture = Fixture::start().await;

    fixture.run_commands_unsandboxed();
    let id = fixture
        .new_session_in("background", &recording.directory("cwd"))
        .await["id"]
        .as_str()
        .expect("session id")
        .to_owned();
    fixture.wait_activity(&id, "idle").await;
    fixture.wait_screen_line(&id, "Ask Codex").await;
    fixture
        .input(&id, &format!("{} go", responses_stub::BACKGROUND_MARKER))
        .await;
    fixture.wait_activity(&id, "working").await;
    fixture.wait_screen_line(&id, BACKGROUND_FOOTER_MARK).await;
    fixture
        .capture(&screens, &id, "background_terminal_early")
        .await;
    fixture.wait_activity(&id, "idle").await;
    fixture.wait_screen_line(&id, BACKGROUND_FOOTER_MARK).await;
    fixture.capture(&screens, &id, "background_terminal").await;
    fixture
        .capture_widths(&screens, &id, "background_terminal", true)
        .await;
    fixture
        .capture_program_status(&directory, &id, "background_terminal")
        .await;
    fixture.stop(&id).await;
    fixture.finish().await;
}

/// Subdirectory of the screens that holds the background-terminal captures.
const BACKGROUND_SUBDIR: &str = "background";

/// Profile arguments that keep a first-run home offline: with no `config.toml`
/// there is nowhere else to switch plugin sync, apps and in-app updates off.
fn offline_feature_args() -> Vec<String> {
    OFFLINE_FEATURES
        .lines()
        .filter_map(|line| line.split_once('='))
        .flat_map(|(key, value)| {
            [
                "-c".to_owned(),
                format!("features.{}={}", key.trim(), value.trim()),
            ]
        })
        .collect()
}

/// Records the first-run login and API-key-entry dialogs of a real Codex into
/// the directory named by `POHUNEK_CODEX_CAPTURE_DIR`, each at 80 and 160
/// columns.
///
/// The fixture's Codex home has never been used: no credential and no
/// `config.toml`, so Codex opens on its sign-in choices, and the arrow keys then
/// Enter on choice 3 open the API-key entry. Every session is launched by the
/// package, so its argv carries `--no-daemon`. Nothing is requested from the
/// stub before the dialog, so the run needs no network at all. Without the
/// variable the test does nothing.
#[tokio::test]
#[ignore = "refreshes compat/codex/screens from a real `codex`; run with POHUNEK_CODEX_CAPTURE_DIR and --ignored"]
async fn capture_the_real_codex_first_run_dialogs() {
    let Some(directory) = capture_directory() else {
        return;
    };
    let recording = capture::RecordingRoot::new("codex");
    for columns in STARTUP_DIALOG_COLUMNS {
        let fixture = Fixture::start_with(HomeSeed::Fresh, &offline_feature_args()).await;
        let cwd = recording.directory("cwd");
        let id = fixture
            .new_session_sized("login", &cwd, columns, DIALOG_ROWS)
            .await;
        fixture.wait_screen_line(&id, "Sign in with ChatGPT").await;
        fixture
            .capture_dialog(&directory, &id, &format!("login-{columns}"), columns)
            .await;
        // The list starts on choice 1; two steps down is the API-key entry.
        fixture.send_attach_keys(&id, b"\x1b[B\x1b[B\r").await;
        fixture.wait_screen_line(&id, "Press enter to save").await;
        fixture
            .capture_dialog(&directory, &id, &format!("api-entry-{columns}"), columns)
            .await;
        fixture.stop(&id).await;
        fixture.finish().await;
    }
}

/// Records the folder trust dialog of a real Codex into the directory named by
/// `POHUNEK_CODEX_CAPTURE_DIR` at 20, 30, 80 and 160 columns.
///
/// Codex asks for trust when the working directory carries a project-local
/// `.codex/config.toml`, so the recording runs in one with that file and an
/// otherwise empty home. The session is launched by the package and therefore
/// carries `--no-daemon`. Without the variable the test does nothing.
#[tokio::test]
#[ignore = "refreshes compat/codex/screens from a real `codex`; run with POHUNEK_CODEX_CAPTURE_DIR and --ignored"]
async fn capture_the_real_codex_folder_trust_dialogs() {
    let Some(directory) = capture_directory() else {
        return;
    };
    let recording = capture::RecordingRoot::new("codex");
    let cwd = recording.directory("cwd");
    fs::create_dir_all(cwd.join(".codex")).expect("create the project config directory");
    fs::write(
        cwd.join(".codex").join("config.toml"),
        "model = \"gpt-5\"\n",
    )
    .expect("write the project config");
    for columns in TRUST_DIALOG_COLUMNS {
        let fixture = Fixture::start().await;
        let id = fixture
            .new_session_sized("trust", &cwd, columns, DIALOG_ROWS)
            .await;
        fixture.wait_screen_line(&id, "Folder access").await;
        fixture
            .capture_dialog(&directory, &id, &format!("trust-{columns}"), columns)
            .await;
        fixture.stop(&id).await;
        fixture.finish().await;
    }
}

/// Records the startup update popup of a real Codex into `update-popup/` below
/// the directory named by `POHUNEK_CODEX_CAPTURE_DIR`, at 80, 100 and 160
/// columns.
///
/// Codex draws the popup for the newer release its `version.json` cache names,
/// and only checks the network when that cache is stale; the fixture writes the
/// cache fresh, so the capture makes no request. The session is launched by the
/// package and therefore carries `--no-daemon`. Without the variable the test
/// does nothing.
#[tokio::test]
#[ignore = "refreshes compat/codex/screens from a real `codex`; run with POHUNEK_CODEX_CAPTURE_DIR and --ignored"]
async fn capture_the_real_codex_update_popup() {
    let Some(directory) = capture_directory() else {
        return;
    };
    let screens = directory.join(UPDATE_POPUP_SUBDIR);
    let recording = capture::RecordingRoot::new("codex");
    let rows: u16 = capture::CAPTURE_ROWS.parse().expect("the capture rows");
    for columns in POPUP_CAPTURE_COLUMNS {
        let fixture = Fixture::start_with(HomeSeed::UpdateAvailable, &[]).await;
        let cwd = recording.directory("cwd");
        let id = fixture
            .new_session_sized("update", &cwd, columns, rows)
            .await;
        fixture.wait_screen_line(&id, "Update available").await;
        fixture
            .capture(&screens, &id, &format!("popup_w{columns}"))
            .await;
        fixture.stop(&id).await;
        fixture.finish().await;
    }
}

/// A real `codex` on a pseudo terminal, for the one startup surface a Pohunek
/// launch cannot reach.
///
/// A reader thread answers the terminal queries the way a session worker does
/// while no client is attached (device attributes, operator status and the cursor
/// position), so Codex draws its dialogs exactly as it does under Pohunek. The
/// rows come from the same screen model the product runs.
struct RealCodexPty {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    master: Box<dyn portable_pty::MasterPty + Send>,
    reader: Option<std::thread::JoinHandle<()>>,
    output: Arc<std::sync::Mutex<Vec<u8>>>,
    rows: u16,
    columns: u16,
}

impl RealCodexPty {
    /// Starts `codex` with `args` in a fresh PTY of `columns` x `rows`.
    fn spawn(
        codex: &Path,
        home: &Path,
        codex_home: &Path,
        cwd: &Path,
        columns: u16,
        rows: u16,
        args: &[&str],
    ) -> Self {
        use std::io::{Read as _, Write as _};

        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize {
                rows,
                cols: columns,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("open a pty");
        let mut command = portable_pty::CommandBuilder::new(codex);
        command.env_clear();
        command.env("HOME", home);
        command.env("CODEX_HOME", codex_home);
        command.env(
            "PATH",
            std::env::var_os("PATH").expect("PATH of the capture run"),
        );
        command.env("TERM", "xterm-256color");
        command.env("LANG", "C.UTF-8");
        command.env("SHELL", "/bin/sh");
        command.cwd(cwd);
        command.args(args);
        let child = pair
            .slave
            .spawn_command(command)
            .expect("start a real codex");
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().expect("pty reader");
        let mut writer = pair.master.take_writer().expect("pty writer");
        let output = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&output);
        let handle = std::thread::spawn(move || {
            let mut tracker = pohunek_terminal::TerminalTracker::new(rows, columns);
            let mut chunk = [0_u8; 8192];
            // The read fails once the child has closed the terminal.
            while let Ok(read) = reader.read(&mut chunk) {
                if read == 0 {
                    break;
                }
                sink.lock()
                    .expect("output lock")
                    .extend_from_slice(&chunk[..read]);
                for query in tracker.feed_queries(&chunk[..read]) {
                    let reply = match query.query {
                        pohunek_terminal::Query::Attributes => {
                            pohunek_terminal::ATTRIBUTES_REPLY.to_vec()
                        }
                        pohunek_terminal::Query::Status => pohunek_terminal::STATUS_REPLY.to_vec(),
                        pohunek_terminal::Query::Cursor => {
                            pohunek_terminal::cursor_reply(query.cursor.unwrap_or((0, 0)))
                        }
                    };
                    let _ = writer.write_all(&reply);
                }
            }
        });
        Self {
            child,
            master: pair.master,
            reader: Some(handle),
            output,
            rows,
            columns,
        }
    }

    /// Every raw byte Codex wrote so far.
    fn raw(&self) -> Vec<u8> {
        self.output.lock().expect("output lock").clone()
    }

    /// The visible rows, rendered by the product's screen model.
    fn screen(&self) -> Vec<String> {
        let mut tracker = pohunek_terminal::TerminalTracker::new(self.rows, self.columns);
        tracker.feed(&self.raw());
        tracker
            .snapshot(0)
            .visible_text
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// Waits until the visible screen holds a line containing `needle`.
    fn wait_for(&self, needle: &str) -> Vec<String> {
        poll_until(&format!("a screen line containing {needle:?}"), || {
            let rows = self.screen();
            rows.iter().any(|row| row.contains(needle)).then_some(rows)
        })
    }
}

impl Drop for RealCodexPty {
    fn drop(&mut self) {
        let _ = self.child.kill();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        let _ = &self.master;
    }
}

/// Text of the dialog Codex draws when it attaches to a managed daemon whose
/// feature settings differ from its own.
const DAEMON_SETTINGS_HEADING: &str = "incompatible feature settings";

/// Records the `Run without daemon this time` dialog of a real Codex into the
/// directory named by `POHUNEK_CODEX_CAPTURE_DIR` at 80 and 160 columns, and
/// records what the flag does beside it.
///
/// This is the one startup surface a Pohunek launch cannot reach: Codex checks a
/// shared managed daemon's feature settings only when it attaches to one, and
/// every package launch carries `--no-daemon`. The test therefore drives the
/// real binary directly and records both sides of the answer: the same launch
/// with `--no-daemon` and a mismatched `features` override goes straight to the
/// composer and never draws the dialog, and without the flag it attaches to the
/// managed daemon and draws it. Without the variable the test does nothing.
#[test]
#[ignore = "refreshes compat/codex/screens from a real `codex`; run with POHUNEK_CODEX_CAPTURE_DIR and --ignored"]
fn capture_the_real_codex_run_without_daemon_dialog() {
    let Some(directory) = capture_directory() else {
        return;
    };
    let recording = capture::RecordingRoot::new("codex");
    let root = recording.path().to_owned();
    // Reaps the managed daemon the unflagged launch starts, which outlives the
    // TUI and would otherwise keep the recording root busy.
    let processes = ProcessGuard::new(&root);
    let cwd = recording.directory("cwd");
    let home = recording.directory("home");
    let codex_home = home.join(".codex");
    fs::create_dir_all(&codex_home).expect("create the Codex home");
    fs::write(
        codex_home.join("config.toml"),
        format!(
            "model = \"{model}\"\nmodel_provider = \"stub\"\napproval_policy = \"on-request\"\nsandbox_mode = \"read-only\"\ncheck_for_update_on_startup = false\n\n[analytics]\nenabled = false\n\n[features]\n{offline_features}\n\n[model_providers.stub]\nname = \"stub\"\nbase_url = \"http://127.0.0.1:9/v1\"\nwire_api = \"responses\"\nrequires_openai_auth = false\n",
            model = responses_stub::MODEL_ID,
            offline_features = OFFLINE_FEATURES,
        ),
    )
    .expect("write config.toml");
    let codex = find_on_path("codex").expect("the real codex");
    let version = real_codex_version();
    let root_text = path_str(&root);

    // The product launch: `--no-daemon` attaches to no shared daemon, so the
    // mismatched feature never draws the dialog.
    let direct = RealCodexPty::spawn(
        &codex,
        &home,
        &codex_home,
        &cwd,
        STARTUP_DIALOG_COLUMNS[0],
        DIALOG_ROWS,
        &[
            "--no-daemon",
            "-c",
            "features.api_key_model_discovery=false",
        ],
    );
    let rows = direct.wait_for("Ask Codex to do anything");
    assert!(
        !rows.iter().any(|row| row.contains(DAEMON_SETTINGS_HEADING)),
        "the launch with --no-daemon drew the settings dialog: {rows:?}"
    );
    drop(direct);

    for columns in STARTUP_DIALOG_COLUMNS {
        let pty = RealCodexPty::spawn(
            &codex,
            &home,
            &codex_home,
            &cwd,
            columns,
            DIALOG_ROWS,
            &["-c", "features.api_key_model_discovery=false"],
        );
        let mut rows = pty.wait_for(DAEMON_SETTINGS_HEADING);
        // The screen model reports the lines the dialog occupies; the fixture
        // holds the terminal's rows, like every other dialog capture.
        rows.resize(usize::from(DIALOG_ROWS), String::new());
        capture::write_dialog_capture(
            &directory,
            &format!("settings-{columns}"),
            &version,
            columns,
            root_text,
            &rows,
            &pty.raw(),
        );
        drop(pty);
    }
    drop(processes);
}
