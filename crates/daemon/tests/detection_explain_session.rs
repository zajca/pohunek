//! `session.detection` explain through a real session: worker, PTY and registry.
//!
//! Each scenario runs a shell profile whose override manifest it writes, or the
//! official Claude package with its shipped manifest. The program is a POSIX
//! shell stand-in that draws the screen named by each command byte, so every
//! assertion reads what the detector itself evaluated. The results are read as
//! `serde_json::Value`, so the file compiles against any daemon.

// Rust guideline compliant 2026-12-10

#![cfg(target_os = "linux")]

#[path = "support/official_runtimes.rs"]
mod official_runtimes;
mod support;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use pohunek_daemon::api::{ConnectionTasks, ControlServer, DaemonState, HealthInfo, OverlaySource};
use pohunek_daemon::governance::HostGovernanceService;
use pohunek_daemon::procwatch::HostInspector;
use pohunek_daemon::runtime::{
    EnvironmentSource, SubprocessWorkerEnvironment, SubprocessWorkerLauncher,
};
use pohunek_daemon::session::{SessionRegistry, SessionRegistryConfig, ShellCommand};
use pohunek_test_support::env::TestEnv;
use pohunek_test_support::process_env::ProcessEnv;
use pohunek_test_support::wait::wait_until;
use pohunek_test_support::worker_binary;
use protocol::{
    method, Request, Response, SessionId, SessionInfo, SessionNewParams, ENV_DAEMON_ID,
    ENV_SESSION_ID,
};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use tokio::net::UnixStream;
use tokio::sync::oneshot;
use tokio_util::codec::{Framed, LinesCodec};
use tokio_util::sync::CancellationToken;

const TEST_COLS: u16 = 100;
const TEST_ROWS: u16 = 24;
/// Interval of the process scan that recognises a program started below a
/// shell.
const PROCWATCH_POLL: Duration = Duration::from_millis(100);
/// The profile every scenario starts; its manifest is `explain.toml`.
const PROFILE: &str = "explain";
/// Longest rule id `session.detection` echoes, in bytes.
const MAX_RULE_ID_BYTES: usize = 256;
/// Rule count of the manifest the bounded-response scenario writes.
const HUGE_RULE_COUNT: usize = 128;
/// Length of the padding that makes each rule id of the bounded scenario long.
const HUGE_ID_PADDING: usize = 1500;

/// The stand-in program's screen for `byte`: a clear and then `lines`.
fn arm(byte: char, lines: &[&str]) -> String {
    format!(
        "    {byte}) printf '\\033[2J\\033[H{}' ;;\n",
        lines.join("\\r\\n")
    )
}

/// The stand-in program, an executable script. It prints `ready` once its
/// command FIFO is open, then draws the screen of each command byte `arms`
/// names. `$1` is the scratch directory holding the FIFO `cmd`; `prelude` runs
/// first and may answer the package's version probe.
fn screen_script(prelude: &str, arms: &str) -> String {
    format!(
        "#!/bin/sh\n{prelude}exec 3<> \"$1/cmd\"\nprintf 'ready\\r\\n'\nwhile :; do\n  c=$(dd bs=1 count=1 2>/dev/null <&3)\n  case \"$c\" in\n{arms}  esac\ndone\n"
    )
}

/// The `sha256:<hex>` digest of `bytes`, as the daemon reports a manifest.
fn sha256_label(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let hex = digest.iter().fold(String::new(), |mut hex, byte| {
        let _ = write!(hex, "{byte:02x}");
        hex
    });
    format!("sha256:{hex}")
}

/// The registry of a scenario: the production registry over the test
/// environment. With `official`, the official packages are installed in it.
async fn registry(env: &TestEnv, daemon_root: &Path, official: bool) -> SessionRegistry {
    let catalog = official_runtimes::OfficialCatalog::new();
    let worker_environment = SubprocessWorkerEnvironment {
        runtime_home: env.runtime_dir().to_path_buf(),
        state_home: env.state_home().to_path_buf(),
        data_home: env.data_home().to_path_buf(),
        config_home: env.config_home().to_path_buf(),
        cache_home: env.cache_home().to_path_buf(),
        home: env.home().to_path_buf(),
        daemon_socket: daemon_root.join("daemon.sock"),
    };
    let mut config = catalog.configure(
        SessionRegistryConfig {
            shell_command: ShellCommand::new("/bin/sh", ["-c", "sleep 600"]),
            procwatch_poll: PROCWATCH_POLL,
            agents_dir: Some(env.root().join("agents")),
            host_state_dir: Some(env.root().join("host-state")),
            #[cfg(feature = "test-util")]
            detection_startup_grace: Some(Duration::ZERO),
            ..SessionRegistryConfig::default()
        },
        env.state_home().join("pohunek/plugins"),
    );
    config.worker_runtime_root = Some(worker_environment.runtime_home.join("pohunek/workers"));
    config.worker_state_root = Some(worker_environment.state_home.join("pohunek/workers"));
    config.supervision = Some(
        worker_environment
            .supervision(worker_binary())
            .with_environment_source(EnvironmentSource::fixed(env.environment().clone())),
    );
    let registry = SessionRegistry::new_production_with_inspector(
        config,
        Arc::new(SubprocessWorkerLauncher::new()),
        Arc::new(HostInspector::new()),
    )
    .expect("the production registry opens the plugin root");
    if official {
        catalog.install(&registry, env.root()).await;
    }
    registry
}

/// One worker-backed session of the stand-in program.
struct Fixture {
    env: TestEnv,
    registry: SessionRegistry,
    scratch: PathBuf,
}

impl Fixture {
    /// A shell profile whose override manifest is `manifest`, or the shipped
    /// manifest of the package when `manifest` is `None` (the profile then
    /// runs over the official Claude package).
    async fn new(manifest: Option<&str>, arms: &str) -> Self {
        let env = TestEnv::new().expect("create the test environment");
        let scratch = env.cwd().join("scratch");
        std::fs::create_dir(&scratch).expect("create the scratch directory");
        let agents = env.root().join("agents");
        std::fs::create_dir_all(agents.join("manifests")).expect("create the agents directory");
        let script = env.root().join("stand-in.sh");
        let official = manifest.is_none();
        let prelude = if official {
            official_runtimes::sh_version_answer("claude")
        } else {
            String::new()
        };
        // The stand-in is the program itself: the package's version probe runs
        // the program with its own arguments only.
        std::fs::write(&script, screen_script(&prelude, arms)).expect("write the stand-in");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("make the stand-in executable");
        let program = script.display();
        let args = format!("\"{}\"", scratch.display());
        let profile = match manifest {
            Some(text) => {
                std::fs::write(agents.join("manifests/explain.toml"), text)
                    .expect("write the override manifest");
                format!(
                    "base = \"shell\"\nprogram = \"{program}\"\nargs = [{args}]\nmanifest = \"explain\"\n\n[env]\nPATH = \"/usr/bin:/bin\"\n"
                )
            }
            None => format!(
                "base = \"claude\"\n{}program = \"{program}\"\nargs = [{args}]\n\n[env]\nPATH = \"/usr/bin:/bin\"\n",
                official_runtimes::profile_pin("claude"),
            ),
        };
        std::fs::write(agents.join(format!("{PROFILE}.toml")), profile).expect("write the profile");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(scratch.join("cmd"))
                .status()
                .expect("run mkfifo")
                .success(),
            "create the command FIFO"
        );
        let registry = registry(&env, env.root(), official).await;
        Self {
            env,
            registry,
            scratch,
        }
    }

    /// Starts the stand-in session and waits until its program is reading the
    /// command FIFO.
    async fn start(&self) -> SessionInfo {
        let created = {
            let mut process_env = ProcessEnv::lock();
            process_env.remove(ENV_DAEMON_ID).remove(ENV_SESSION_ID);
            self.registry
                .create(SessionNewParams {
                    client_request_id: None,
                    name: None,
                    agent: PROFILE.to_owned(),
                    cwd: Some(self.env.cwd().to_path_buf()),
                    cols: TEST_COLS,
                    rows: TEST_ROWS,
                    project: None,
                    repo: None,
                    branch: None,
                    base_branch: None,
                    input: None,
                    extended_input_ready_wait: None,
                    branch_source: None,
                    on_diverged: None,
                    input_ack_timeout_ms: None,
                    metadata: BTreeMap::new(),
                    secret_env: protocol::SessionSecretEnv::default(),
                    context_package_digest: None,
                    fetch_ref: None,
                    agent_options: BTreeMap::new(),
                    skip_repo_hooks: false,
                    sandbox: false,
                })
                .await
                .expect("create the stand-in session")
        };
        let ready = created.id.clone();
        wait_until("the stand-in to open its command FIFO", || async {
            let detection = self.detection(&ready).await;
            detection["previews"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|preview| {
                    preview["text"]
                        .as_str()
                        .is_some_and(|text| text.contains("ready"))
                })
                .then_some(())
        })
        .await;
        created
    }

    /// `session.detection` of `id` as JSON.
    async fn detection(&self, id: &SessionId) -> Value {
        let result = self
            .registry
            .detection(id)
            .await
            .expect("session.detection");
        serde_json::to_value(&result).expect("serialize session.detection")
    }

    /// The `explain` block of `session.detection`, once `ready` accepts it.
    async fn explain_where(
        &self,
        id: &SessionId,
        what: &str,
        ready: impl Fn(&Value) -> bool,
    ) -> Value {
        wait_until(what, || async {
            let explain = self.detection(id).await["explain"].clone();
            ready(&explain).then_some(explain)
        })
        .await
    }

    /// Waits until `id` inspects as `activity` from the state source `source`.
    async fn wait_activity(&self, id: &SessionId, activity: &str, source: &str) {
        wait_until(
            &format!("the session to read {activity}/{source}"),
            || async {
                let info = self.registry.inspect(id).await.expect("inspect session");
                let info = serde_json::to_value(&info).expect("serialize session");
                (info["activity"] == activity && info["state_source"] == source).then_some(())
            },
        )
        .await;
    }

    /// Writes one command byte to the FIFO the stand-in reads.
    fn command(&self, byte: u8) {
        std::fs::write(self.scratch.join("cmd"), [byte]).expect("write the command byte");
    }
}

/// The outcome of `rule_id` in the `rules` of `explain`.
fn outcome_of<'a>(explain: &'a Value, rule_id: &str) -> &'a str {
    explain["rules"]
        .as_array()
        .expect("rules array")
        .iter()
        .find(|rule| rule["rule_id"] == rule_id)
        .unwrap_or_else(|| panic!("rules report {rule_id}: {explain}"))["outcome"]
        .as_str()
        .expect("rule outcome string")
}

/// The manifest that holds an idle prompt rule and an approval dialog that
/// outranks it and sets `visible_blocker`.
const PROMPT_AND_APPROVAL: &str = r#"
[[rules]]
id = "idle_prompt"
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
"#;

/// The arms of [`PROMPT_AND_APPROVAL`]: `i` draws the prompt, `b` the dialog.
fn prompt_and_approval_arms() -> String {
    [
        arm('i', &["ask anything"]),
        arm('b', &["approve this action?"]),
    ]
    .concat()
}

#[tokio::test]
async fn matched_rule_is_named_with_flags() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let fixture = Fixture::new(Some(PROMPT_AND_APPROVAL), &prompt_and_approval_arms()).await;
    let created = fixture.start().await;
    fixture.command(b'b');

    let explain = fixture
        .explain_where(&created.id, "the approval to win", |explain| {
            explain["outcome"] == "rule_matched"
        })
        .await;
    let winner = &explain["winner"];
    assert_eq!(winner["rule_id"], "approval", "{explain}");
    assert_eq!(winner["priority"], 980, "{explain}");
    assert_eq!(winner["region"], "whole_recent", "{explain}");
    assert_eq!(winner["state"], "blocked", "{explain}");
    assert_eq!(winner["flags"]["visible_blocker"], true, "{explain}");

    let manifest = &explain["manifest"];
    assert_eq!(manifest["origin"], "profile_override", "{explain}");
    assert_eq!(
        manifest["digest"],
        sha256_label(PROMPT_AND_APPROVAL.as_bytes()),
        "{explain}"
    );
    assert_eq!(manifest["rule_count"], 2, "{explain}");

    let rules = explain["rules"].as_array().expect("rules array");
    assert_eq!(rules.len(), 2, "{explain}");
    assert_eq!(outcome_of(&explain, "approval"), "won", "{explain}");
    assert_eq!(outcome_of(&explain, "idle_prompt"), "no_match", "{explain}");
    assert_eq!(
        rules.iter().filter(|rule| rule["outcome"] == "won").count(),
        1,
        "{explain}"
    );

    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

#[tokio::test]
async fn unmatched_screen_reports_no_rule_and_process_source() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let manifest = r#"
[[rules]]
id = "approval"
state = "blocked"
priority = 980
region = "whole_recent"
visible_blocker = true
contains = ["approve this action"]
"#;
    let arms = arm('p', &["compiling the crate"]);
    let fixture = Fixture::new(Some(manifest), &arms).await;
    let created = fixture.start().await;
    fixture.command(b'p');
    fixture
        .wait_activity(&created.id, "working", "process")
        .await;

    let detection = fixture.detection(&created.id).await;
    let explain = &detection["explain"];
    assert_eq!(explain["outcome"], "no_rule_matched", "{explain}");
    assert!(explain.get("winner").is_none(), "{explain}");
    assert_eq!(outcome_of(explain, "approval"), "no_match", "{explain}");
    assert_eq!(
        detection["status"]["state_source"], "process",
        "{detection}"
    );

    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

#[tokio::test]
async fn viewer_reports_skip_suppression() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let manifest = r#"
[[rules]]
id = "idle_prompt"
state = "idle"
priority = 300
region = "whole_recent"
contains = ["ask anything"]

[[rules]]
id = "viewer"
state = "working"
priority = 990
region = "whole_recent"
skip_state_update = true
contains = ["transcript viewer"]
"#;
    let arms = [
        arm('i', &["ask anything"]),
        arm('v', &["transcript viewer", "row 1 of the stream"]),
    ]
    .concat();
    let fixture = Fixture::new(Some(manifest), &arms).await;
    let created = fixture.start().await;
    fixture.command(b'i');
    fixture.wait_activity(&created.id, "idle", "screen").await;
    let mut events = fixture.registry.subscribe();

    fixture.command(b'v');
    let explain = fixture
        .explain_where(&created.id, "the viewer to be suppressed", |explain| {
            explain["outcome"] == "rule_suppressed"
        })
        .await;
    assert_eq!(
        explain["suppression"]["reason"], "skip_state_update",
        "{explain}"
    );
    assert_eq!(explain["suppression"]["rule_id"], "viewer", "{explain}");
    assert_eq!(explain["winner"]["rule_id"], "viewer", "{explain}");
    assert_eq!(explain["winner"]["state"], "working", "{explain}");
    assert_eq!(
        explain["winner"]["flags"]["skip_state_update"], true,
        "{explain}"
    );
    assert!(explain["pending"].is_null(), "{explain}");

    // The viewer publishes no working: the activity stays the prompt's idle.
    let info = serde_json::to_value(
        fixture
            .registry
            .inspect(&created.id)
            .await
            .expect("inspect session"),
    )
    .expect("serialize session");
    assert_eq!(info["activity"], "idle", "{info}");
    assert_eq!(info["state_source"], "screen", "{info}");
    let mut working = 0;
    while let Ok(event) = events.try_recv() {
        if event.event() == protocol::event::AGENT_STATE && event.payload()["activity"] == "working"
        {
            working += 1;
        }
    }
    assert_eq!(working, 0, "the viewer publishes no working state");

    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

#[tokio::test]
async fn pending_candidate_is_reported_before_it_publishes() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let manifest = r#"
[[rules]]
id = "approval"
state = "blocked"
priority = 980
region = "whole_recent"
visible_blocker = true
contains = ["approve this action"]
"#;
    let arms = arm('b', &["approve this action?"]);
    let fixture = Fixture::new(Some(manifest), &arms).await;
    let created = fixture.start().await;
    fixture.command(b'b');

    // The debounced candidate is held until its confirmations arrive, and the
    // explain shows it in that window.
    let explain = fixture
        .explain_where(
            &created.id,
            "the blocked candidate to be pending",
            |explain| !explain["pending"].is_null(),
        )
        .await;
    let pending = &explain["pending"];
    assert_eq!(pending["activity"], "blocked", "{explain}");
    assert_eq!(pending["source"], "screen", "{explain}");
    let confirmations = pending["confirmations"].as_u64().expect("confirmations");
    let required = pending["required_confirmations"]
        .as_u64()
        .expect("required confirmations");
    assert!(confirmations < required, "{explain}");

    // The candidate publishes once it is confirmed, and then it is no longer
    // pending.
    fixture
        .wait_activity(&created.id, "blocked", "screen")
        .await;
    let settled = fixture
        .explain_where(
            &created.id,
            "the published dialog to leave pending",
            |explain| explain["pending"].is_null(),
        )
        .await;
    assert_eq!(settled["outcome"], "rule_matched", "{settled}");

    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

#[tokio::test]
async fn rule_outcomes_cover_region_absent_and_needs_held_record() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let manifest = r#"
[program_status]
app = "explain-app"

[[rules]]
id = "approval"
state = "blocked"
priority = 980
region = "whole_recent"
visible_blocker = true
contains = ["approve this action"]

[[rules]]
id = "outranked_prompt"
state = "idle"
priority = 100
region = "whole_recent"
contains = ["approve this action"]

[[rules]]
id = "title_dialog"
state = "blocked"
priority = 500
region = "osc_title"
contains = ["Permission"]

[[rules]]
id = "record_overrider"
state = "working"
priority = 400
region = "whole_recent"
overrides_program_status = true
contains = ["approve this action"]

[[rules]]
id = "absent_text"
state = "idle"
priority = 50
region = "whole_recent"
contains = ["never on this screen"]
"#;
    let arms = arm('a', &["approve this action?"]);
    let fixture = Fixture::new(Some(manifest), &arms).await;
    let created = fixture.start().await;
    fixture.command(b'a');

    let explain = fixture
        .explain_where(&created.id, "the approval to win", |explain| {
            explain["outcome"] == "rule_matched"
        })
        .await;
    assert_eq!(explain["winner"]["rule_id"], "approval", "{explain}");
    assert_eq!(outcome_of(&explain, "approval"), "won", "{explain}");
    assert_eq!(
        outcome_of(&explain, "outranked_prompt"),
        "outranked",
        "{explain}"
    );
    assert_eq!(
        outcome_of(&explain, "title_dialog"),
        "region_absent",
        "{explain}"
    );
    assert_eq!(
        outcome_of(&explain, "record_overrider"),
        "needs_held_record",
        "{explain}"
    );
    assert_eq!(outcome_of(&explain, "absent_text"), "no_match", "{explain}");
    let order: Vec<&str> = explain["rules"]
        .as_array()
        .expect("rules array")
        .iter()
        .map(|rule| rule["rule_id"].as_str().expect("rule id"))
        .collect();
    assert_eq!(
        order,
        [
            "approval",
            "outranked_prompt",
            "title_dialog",
            "record_overrider",
            "absent_text"
        ],
        "the rules keep the manifest order: {explain}"
    );

    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

/// The manifest of the bounded scenario: `HUGE_RULE_COUNT` idle rules whose
/// ids are `HUGE_ID_PADDING` bytes long, and which all match the prompt. The
/// rule with the highest number wins.
fn huge_manifest() -> String {
    (0..HUGE_RULE_COUNT).fold(String::new(), |mut manifest, index| {
        let padding = "r".repeat(HUGE_ID_PADDING);
        let _ = write!(
            manifest,
            "[[rules]]\nid = \"{index:03}-{padding}\"\nstate = \"idle\"\npriority = {index}\nregion = \"whole_recent\"\ncontains = [\"ask anything\"]\n\n"
        );
        manifest
    })
}

#[tokio::test]
async fn huge_rule_ids_are_truncated_and_the_response_stays_bounded() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let manifest = huge_manifest();
    let arms = arm('i', &["ask anything"]);
    let fixture = Fixture::new(Some(&manifest), &arms).await;
    let created = fixture.start().await;
    fixture.command(b'i');
    fixture
        .explain_where(&created.id, "the prompt to match", |explain| {
            explain["outcome"] == "rule_matched"
        })
        .await;

    // Over the control socket, where the response size is bounded.
    let root = pohunek_test_support::tempdir_with_prefix("ph-explain-control-")
        .expect("create the control socket directory");
    let socket = root.path().join("daemon.sock");
    let governance = Arc::new(
        HostGovernanceService::open(root.path().join("state"))
            .await
            .expect("open the host-governance service"),
    );
    let state = DaemonState::new(
        HealthInfo::new("0.0.0"),
        fixture.registry.clone(),
        governance,
        support::overlay_registry(),
        OverlaySource::Default,
    );
    let unix = ControlServer::bind_with_state(&socket, state)
        .await
        .expect("the control server binds");
    let (shutdown, shutdown_rx) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        unix.serve(
            ConnectionTasks::new("control_connections", &CancellationToken::new()),
            async move {
                let _ = shutdown_rx.await;
            },
        )
        .await;
    });
    let stream = wait_until("the control socket to accept", || async {
        UnixStream::connect(&socket).await.ok()
    })
    .await;
    let mut client = Framed::new(stream, LinesCodec::new());
    let request = Request::new(
        "explain-huge",
        method::SESSION_DETECTION,
        json!({ "session_id": created.id }),
    )
    .expect("valid request");
    client
        .send(serde_json::to_string(&request).expect("serialize request"))
        .await
        .expect("send session.detection");
    let line = client
        .next()
        .await
        .expect("a response line")
        .expect("response framing");
    let response: Response = serde_json::from_str(&line).expect("parse response");
    let payload = response
        .into_result()
        .unwrap_or_else(|error| panic!("session.detection is delivered: {error}"));

    let explain = &payload["explain"];
    assert_eq!(explain["outcome"], "rule_matched", "{payload}");
    let winner_id = explain["winner"]["rule_id"]
        .as_str()
        .expect("winner rule id");
    assert!(winner_id.len() <= MAX_RULE_ID_BYTES, "{winner_id}");
    assert!(
        winner_id.starts_with(&format!("{:03}-", HUGE_RULE_COUNT - 1)),
        "{winner_id}"
    );
    let rules = explain["rules"].as_array().expect("rules array");
    assert_eq!(rules.len(), HUGE_RULE_COUNT, "one entry per rule");
    for rule in rules {
        let id = rule["rule_id"].as_str().expect("rule id");
        assert!(id.len() <= MAX_RULE_ID_BYTES, "{id}");
    }

    let _ = shutdown.send(());
    let _ = server.await;
    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

#[tokio::test]
async fn profile_without_override_inherits_base_flags() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    // The shipped Claude manifest's dynamic workflow prompt is a visible
    // blocker; the profile has no override, so the package manifest decides.
    let arms = arm('d', &["run a dynamic workflow?", "esc to cancel"]);
    let fixture = Fixture::new(None, &arms).await;
    let created = fixture.start().await;
    fixture.command(b'd');

    let explain = fixture
        .explain_where(&created.id, "the package prompt to match", |explain| {
            explain["outcome"] == "rule_matched"
        })
        .await;
    assert_eq!(explain["manifest"]["origin"], "package", "{explain}");
    assert_eq!(explain["winner"]["state"], "blocked", "{explain}");
    assert_eq!(
        explain["winner"]["flags"]["visible_blocker"], true,
        "{explain}"
    );

    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}
