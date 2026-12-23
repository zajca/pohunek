//! OSC 7501 program status through a real session: worker, PTY and registry.
//!
//! The sessions here run a host profile over the official Claude package whose
//! override manifest is the shipped Claude manifest with its `[program_status]`
//! table set per scenario. The program is a
//! POSIX shell stand-in for a probe-waiting agent: it prints the 7501 probe,
//! waits for the worker's reply, draws a Claude prompt box and reports its
//! state by raw records when it reads a command byte.

// Rust guideline compliant 2026-06-26

#![cfg(target_os = "linux")]

#[path = "support/official_runtimes.rs"]
mod official_runtimes;
mod support;

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::{SinkExt as _, StreamExt as _};
use pohunek_daemon::api::{ConnectionTasks, ControlServer, DaemonState, HealthInfo, OverlaySource};
use pohunek_daemon::governance::HostGovernanceService;
use pohunek_daemon::notifications::{spawn_projector, AttentionCoordinator, NotificationService};
use pohunek_daemon::procwatch::HostInspector;
use pohunek_daemon::runtime::{
    EnvironmentSource, SubprocessWorkerEnvironment, SubprocessWorkerLauncher,
};
use pohunek_daemon::session::{SessionRegistry, SessionRegistryConfig, ShellCommand};
use pohunek_daemon::shutdown::{DaemonShutdown, DriverHandle};
use pohunek_test_support::env::TestEnv;
use pohunek_test_support::process_env::ProcessEnv;
use pohunek_test_support::wait::wait_until;
use pohunek_test_support::{worker_binary, workspace_root};
use protocol::{
    method, AgentActivity, BlockedKind, NotificationKind, NotificationListParams,
    NotificationRecord, NotificationStatus, ReportSequence, SessionId, SessionInfo,
    SessionInputParams, SessionInputWait, SessionNewParams, SessionReportAgentParams, StateSource,
    ENV_DAEMON_ID, ENV_SESSION_ID,
};

/// `session.detection` as a client that predates the program-status region
/// kind decodes it: a strict closed set of kinds.
#[derive(serde::Deserialize)]
struct LegacyDetection {
    #[serde(rename = "session_id")]
    _session_id: String,
    supported_regions: Vec<LegacyKind>,
    previews: Vec<LegacyPreview>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyPreview {
    #[serde(rename = "kind")]
    _kind: LegacyKind,
    #[serde(rename = "region")]
    _region: String,
    #[serde(rename = "text")]
    _text: String,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum LegacyKind {
    OscTitle,
    OscProgress,
    WholeRecent,
    BottomLines,
    BottomNonEmptyLines,
    TopNonEmptyLines,
    LastNonEmptyAbovePromptBox,
    AfterLastPromptMarker,
    PromptBoxBody,
    AfterLastHorizontalRule,
}

const TEST_COLS: u16 = 100;
const TEST_ROWS: u16 = 24;
/// The `app` the stand-in agent's records carry and its manifest opts in with.
const APP: &str = "fake";
/// The terminal title the stand-in manifest's title blocker matches.
const BLOCKING_TITLE: &str = "FAKE-BLOCK-TITLE";
/// The reply the worker writes for an answered probe, as hex.
const REPLY_HEX: &str = "1b5d373530313b3f1b5c";
/// Byte length of the reply.
const REPLY_BYTES: usize = 10;
/// Interval of the process scan that recognises a program started below a
/// shell.
const PROCWATCH_POLL: std::time::Duration = std::time::Duration::from_millis(100);
/// Bound of a wait that must be satisfied by the stand-in agent.
const WAIT_MS: u32 = protocol::MAX_SESSION_WAIT_MS;

/// The stand-in agent. The `late` mode shows nothing until it reads Enter, then
/// prints a plain line (process output without any record). `$1` is the mode,
/// `$2` the scratch directory and `$3`
/// where commands come from.
///
/// It answers the version probe, switches the terminal to raw mode, prints the
/// probe and, in the `reply` mode, records the first ten bytes it reads (the
/// worker's reply) before it draws a Claude prompt box. A command read from the
/// terminal (`stdin` source) runs on Enter, as a submitted prompt does; one
/// read from the `cmd` FIFO (`fifo` source) runs at once. The commands: `g`
/// reports working, `d` done, `i` idle, `b`, `u` and `a` blocked for a
/// permission, a question and an authentication, `n` blocked without a kind,
/// `K` the same blocked record under a screen dialog, `Y` an idle record and
/// then the end of that dialog, `C` a root record `clear`, and `q` exits;
/// `t` is a turn that
/// reports working until the FIFO yields a byte, then done. `c` and `x` report
/// the child records a Claude background agent emits (a `working` record with
/// an `id` and a `title`, then a bare `clear`); `L` reports a record with a
/// `kind` the grammar does not know and then one with an unknown `state`;
/// `W` clears the screen and prints the weak blocker text a transcript would
/// leave behind (`Waiting for permission`, no prompt box); `y` clears and
/// redraws the prompt box in several writes, `e` only clears, and `Z` clears
/// and redraws the prompt box in one write; `S` clears and
/// prints the status spinner above the prompt box; `M` reports a
/// `blocked:kind=permission` record carrying a marker text as `msg=`;
/// `m` draws a marker line. `k` draws the folder trust dialog and `j` the
/// same dialog under a status line; each remembers its frame. `h` starts a
/// background loop that every 40 ms writes output that leaves the dialog
/// unchanged, alternating a cursor hide, home and show with a redraw of the
/// remembered frame (a changing spinner glyph above the dialog after `j`), and counts its
/// iterations in `hold.count`; `H` stops it. `T` sets the terminal title the
/// manifest's title blocker (priority above every dialog) matches. In the `screen` mode the
/// program answers no probe and draws one screen per FIFO byte: `s` and `w`
/// draw a status line whose timer the terminal width cut, `b`, `n` and `k` a
/// transcript bullet that only looks like one, above the prompt box. `Q` draws
/// a usage-limit screen.
#[expect(
    clippy::too_many_lines,
    reason = "the stand-in agent's command table is one script by design"
)]
fn agent_script() -> String {
    format!(
        r#"#!/bin/sh
{version}
mode=$1; dir=$2; source=$3
stty raw -echo
printf '\033]7501;?\033\\'
if [ "$mode" = reply ]; then
  dd bs=1 count=10 2>/dev/null | od -An -v -tx1 | tr -d ' \n' > "$dir/reply.hex"
fi
emit() {{ printf '\033]7501;state=%s:app={APP}\033\\' "$1"; }}
box() {{
  printf '────────────────────────────────────────\r\n'
  printf '❯ \r\n'
  printf '────────────────────────────────────────\r\n'
  printf '  ? for shortcuts'
}}
if [ "$mode" = late ]; then
  dd bs=1 count=10 2>/dev/null | od -An -v -tx1 | tr -d ' \n' > "$dir/reply.hex"
  late_cr=$(printf '\r')
  while :; do
    c=$(dd bs=1 count=1 2>/dev/null)
    if [ "$c" = "$late_cr" ]; then break; fi
  done
  printf 'SYNC\r\n'
else
  printf '\033[2J\033[H'
  box
fi
if [ "$mode" = screen ]; then
  exec 3<> "$dir/cmd"
  while :; do
    c=$(dd bs=1 count=1 2>/dev/null <&3)
    printf '\033[2J\033[H'
    case "$c" in
      s) printf '✻ Billowing… (1…\r\n' ;;
      w) printf '✻ Contemplating deeply… (1m…\r\n' ;;
      b) printf '* Then it waits… (see below)\r\n' ;;
      n) printf '* Then it waits… (3 items)\r\n' ;;
      k) printf '* Then it waits… (see…\r\n' ;;
    esac
    box
  done
fi
if [ "$mode" = reply ]; then emit idle; fi
if [ "$mode" = silent ] || [ "$mode" = recording ]; then
  dd bs=1 count=2 2>/dev/null | od -An -v -tx1 | tr -d ' \n' > "$dir/typed.hex"
  if [ "$mode" = recording ]; then
    emit working
    printf 'SYNC\r\n'
  fi
  exec sleep 600
fi
exec 3<> "$dir/cmd"
cr=$(printf '\r')
pending=
{hold}
run() {{
  case "$1" in
    g) emit working ;;
    d) emit done ;;
    b) emit 'blocked:kind=permission' ;;
    u) emit 'blocked:kind=question' ;;
    a) emit 'blocked:kind=auth' ;;
    n) emit blocked ;;
    i) emit idle ;;
    k) show '' "$dialog" ;;
    j) show 1 "$dialog" ;;
    h) hold & echo $! > "$dir/hold.pid" ;;
    H|T) control "$1" ;;
    P) printf '\033[2J\033[H────────────────\r\n  Yes, I trust this folder\r\n  No, exit\r\n  Enter to confirm\r\n'; emit 'blocked:kind=permission' ;;
    K) printf '\033[2J\033[H────────────────\r\n  Yes, I trust this folder\r\n  No, exit\r\n  Enter to confirm\r\n'; emit blocked ;;
    y) printf '\033[2J\033[H'; box ;;
    e) show '' '' ;;
    Z) printf '\033[2J\033[H────────────────────────────────────────\r\n❯ \r\n────────────────────────────────────────\r\n  ? for shortcuts' ;;
    Y) emit idle; printf '\033[2J\033[H'; box ;;
    t) emit working; dd bs=1 count=1 2>/dev/null <&3 > /dev/null; emit done ;;
    c) printf '\033]7501;state=working:app={APP}:id=a460128b96cbca53d:title=U3R1YiBiYWNrZ3JvdW5kIGFnZW50\033\\' ;;
    x) printf '\033]7501;state=clear:id=a460128b96cbca53d\033\\' ;;
    C) printf '\033]7501;state=clear:app={APP}\033\\' ;;
    W) show '' 'Waiting for permission\r\n' ;;
    S) printf '\033[2J\033[H✻ Billowing… (1…\r\n'; box ;;
    M) printf '\033]7501;state=blocked:kind=permission:app={APP}:msg=U0VDUkVULVBST01QVC1URVhU\033\\' ;;
    L) printf '\033]7501;state=limit:app={APP}:msg=c2VjcmV0LXN0YXRlLXRleHQ=\033\\'
       printf '\033]7501;state=blocked:app={APP}:kind=limit:msg=c2VjcmV0LWxpbWl0LXRleHQ=\033\\'
       printf '\033]7501;state=limit:app={APP}:msg=c2VjcmV0LXN0YXRlLXRleHQ=\033\\' ;;
    m) printf 'SYNC\r\n' ;;
    Q) printf '\033[2J\033[H────────────────────────────────────────\r\n  Claude usage limit reached\r\n\r\n  Your limit will reset at 5:00 PM.\r\n\r\n  ❯ 1. Upgrade\r\n    2. Exit\r\n' ;;
    q) exit 0 ;;
  esac
}}
while :; do
  if [ "$source" = fifo ]; then
    run "$(dd bs=1 count=1 2>/dev/null <&3)"
  else
    c=$(dd bs=1 count=1 2>/dev/null)
    if [ "$c" = "$cr" ]; then run "$pending"; pending=; else pending=$c; fi
  fi
done
"#,
        version = official_runtimes::sh_version_answer("claude"),
        hold = HOLD_LOOP
    )
}

/// The shell fragment behind the `h` command: the remembered frame and the
/// output loop, which writes only bytes that leave the screen text unchanged,
/// and the `H` and `T` controls (`T` sets `BLOCKING_TITLE`).
const HOLD_LOOP: &str = r#"frame=
spin=
dialog='────────────────\r\n  Yes, I trust this folder\r\n  No, exit\r\n  Enter to confirm\r\n'
show() {
  spin=$1; frame=$2; top=
  if [ "$spin" = 1 ]; then top='✻ Billowing… (1…\r\n'; fi
  printf "\033[2J\033[H$top$frame"
}
control() {
  case "$1" in
    H) kill "$(cat "$dir/hold.pid")" ;;
    T) printf '\033]2;FAKE-BLOCK-TITLE\033\\' ;;
  esac
}
hold() {
  i=0
  while :; do
    i=$((i + 1))
    if [ $((i % 2)) = 0 ]; then
      printf '\033[?25l\033[H\033[?25h'
    elif [ "$spin" = 1 ]; then
      case $((i % 3)) in 0) glyph='✻' ;; 1) glyph='✽' ;; *) glyph='✶' ;; esac
      printf "\033[H%s Billowing… (1…\r\n$frame" "$glyph"
    else
      printf "\033[H$frame"
    fi
    printf '%s' "$i" > "$dir/hold.count.tmp" && mv "$dir/hold.count.tmp" "$dir/hold.count"
    sleep 0.04
  done
}"#;

/// The staleness window the staleness scenarios give their manifest, in
/// milliseconds; it only bounds how long the session waits for the fallback.
const STALE_AFTER_MS: u64 = 500;

/// The shipped Claude manifest with its `[program_status]` table replaced by
/// one that sets `answer_probe`, the given `authority_from` and the given
/// `stale_after_ms`; without an `authority_from` the manifest has no gate
/// and its `below_authority` rules are dropped.
fn opted_in_manifest_with_staleness(
    answer_probe: bool,
    authority_from: Option<&str>,
    stale_after_ms: Option<u64>,
) -> String {
    let mut in_table = false;
    let shipped =
        std::fs::read_to_string(workspace_root().join("runtime-packages/claude/detect.toml"))
            .expect("read the shipped Claude manifest")
            .lines()
            .filter(|line| {
                // A manifest without `authority_from` has no gate to retire
                // rules under.
                if authority_from.is_none() && line.trim() == "below_authority = true" {
                    return false;
                }
                if line.trim() == "[program_status]" {
                    in_table = true;
                } else if in_table && line.trim().is_empty() {
                    in_table = false;
                }
                !in_table
            })
            .fold(String::new(), |mut source, line| {
                source.push_str(line);
                source.push('\n');
                source
            });
    let gate = authority_from
        .map(|version| format!("authority_from = \"{version}\"\n"))
        .unwrap_or_default();
    let stale = stale_after_ms
        .map(|ms| format!("stale_after_ms = {ms}\n"))
        .unwrap_or_default();
    format!(
        "{shipped}\n[[rules]]\nid = \"fake_title_blocked\"\nstate = \"blocked\"\npriority = 1100\n\
         region = \"osc_title\"\nvisible_blocker = true\ncontains = [\"{BLOCKING_TITLE}\"]\n\n\
         [program_status]\napp = \"{APP}\"\nanswer_probe = {answer_probe}\n{gate}{stale}"
    )
}

/// Writes the override manifest, the stand-in agent and its profiles below
/// `env` and returns the scratch directory the agent reports into.
fn prepare_agents(env: &TestEnv, answer_probe: bool, authority_from: Option<&str>) -> PathBuf {
    prepare_agents_with_staleness(env, answer_probe, authority_from, None)
}

/// [`prepare_agents`], plus an optional `[program_status] stale_after_ms` in
/// the manifest.
fn prepare_agents_with_staleness(
    env: &TestEnv,
    answer_probe: bool,
    authority_from: Option<&str>,
    stale_after_ms: Option<u64>,
) -> PathBuf {
    let scratch = env.cwd().join("scratch");
    std::fs::create_dir(&scratch).expect("create the scratch directory");
    let agents = env.root().join("agents");
    std::fs::create_dir_all(agents.join("manifests")).expect("create the agents directory");
    std::fs::write(
        agents.join("manifests/fake.toml"),
        opted_in_manifest_with_staleness(answer_probe, authority_from, stale_after_ms),
    )
    .expect("write the override manifest");
    let program = env.root().join("fake-agent");
    std::fs::write(&program, agent_script()).expect("write the stand-in agent");
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
        .expect("make the stand-in agent executable");
    for (name, mode, source) in [
        ("fake-reply-stdin", "reply", "stdin"),
        ("fake-reply-fifo", "reply", "fifo"),
        ("fake-silent", "silent", "stdin"),
        ("fake-recording", "recording", "stdin"),
        ("fake-screen", "screen", "fifo"),
        ("fake-late", "late", "stdin"),
        ("fake-plain-fifo", "plain", "fifo"),
    ] {
        std::fs::write(
            agents.join(format!("{name}.toml")),
            format!(
                "base = \"claude\"\n{}program = \"{}\"\nargs = [\"{mode}\", \"{}\", \"{source}\"]\nmanifest = \"fake\"\n\n[env]\nPATH = \"/usr/bin:/bin\"\n",
                official_runtimes::profile_pin("claude"),
                program.display(),
                scratch.display()
            ),
        )
        .expect("write the profile");
    }
    let fifo = scratch.join("cmd");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("run mkfifo")
            .success(),
        "create the command FIFO"
    );
    scratch
}

/// A production registry over `env`. Its workers belong to `launcher`; a
/// `store_path` makes the sessions survive a registry that is built again over
/// the same environment, which finds the official packages the first one
/// installed (`install` is false for it).
async fn registry_over(
    env: &TestEnv,
    shell_command: ShellCommand,
    store_path: Option<PathBuf>,
    launcher: Arc<SubprocessWorkerLauncher>,
    install: bool,
) -> SessionRegistry {
    let catalog = official_runtimes::OfficialCatalog::new();
    let worker_environment = SubprocessWorkerEnvironment {
        runtime_home: env.runtime_dir().to_path_buf(),
        state_home: env.state_home().to_path_buf(),
        data_home: env.data_home().to_path_buf(),
        config_home: env.config_home().to_path_buf(),
        cache_home: env.cache_home().to_path_buf(),
        home: env.home().to_path_buf(),
        daemon_socket: env.root().join("daemon.sock"),
    };
    let mut config = catalog.configure(
        SessionRegistryConfig {
            shell_command,
            procwatch_poll: PROCWATCH_POLL,
            agents_dir: Some(env.root().join("agents")),
            host_state_dir: Some(env.root().join("host-state")),
            store_path,
            #[cfg(feature = "test-util")]
            detection_startup_grace: Some(std::time::Duration::ZERO),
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
        launcher,
        Arc::new(HostInspector::new()),
    )
    .expect("the production registry opens the plugin root");
    if install {
        catalog.install(&registry, env.root()).await;
    }
    registry
}

/// One worker-backed registry with the stand-in agent installed as a profile.
struct Fixture {
    env: Arc<TestEnv>,
    registry: SessionRegistry,
    scratch: PathBuf,
}

impl Fixture {
    async fn new(answer_probe: bool) -> Self {
        Self::gated(answer_probe, None).await
    }

    /// A fixture whose manifest declares `authority_from`.
    async fn gated(answer_probe: bool, authority_from: Option<&str>) -> Self {
        Self::hosting(answer_probe, authority_from, None, |_env, _scratch| {
            ShellCommand::new("/bin/sh", ["-c", "sleep 600"])
        })
        .await
    }

    /// A fixture whose manifest declares a staleness window.
    async fn staleness(answer_probe: bool) -> Self {
        Self::hosting(
            answer_probe,
            None,
            Some(STALE_AFTER_MS),
            |_env: &TestEnv, _scratch: &Path| ShellCommand::new("/bin/sh", ["-c", "sleep 600"]),
        )
        .await
    }

    /// A fixture whose `shell` sessions run the command `shell` builds from the
    /// test environment and the scratch directory.
    async fn hosting(
        answer_probe: bool,
        authority_from: Option<&str>,
        stale_after_ms: Option<u64>,
        shell: impl FnOnce(&TestEnv, &Path) -> ShellCommand + Send,
    ) -> Self {
        let env = TestEnv::new().expect("create the test environment");
        let scratch =
            prepare_agents_with_staleness(&env, answer_probe, authority_from, stale_after_ms);
        let shell_command = shell(&env, &scratch);
        let registry = registry_over(
            &env,
            shell_command,
            None,
            Arc::new(SubprocessWorkerLauncher::new()),
            true,
        )
        .await;
        Self {
            env: Arc::new(env),
            registry,
            scratch,
        }
    }

    /// Starts the stand-in agent of the host profile `profile`.
    async fn start(&self, profile: &str) -> SessionInfo {
        let mut process_env = ProcessEnv::lock();
        process_env.remove(ENV_DAEMON_ID).remove(ENV_SESSION_ID);
        self.registry
            .create(SessionNewParams {
                client_request_id: None,
                name: None,
                agent: profile.to_owned(),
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
                agent_options: std::collections::BTreeMap::new(),
                skip_repo_hooks: false,
                sandbox: false,
            })
            .await
            .expect("create the stand-in agent session")
    }

    /// Starts the host profile `profile` and waits until the stand-in agent has
    /// switched to raw mode and read the worker's probe reply.
    async fn start_after_reply(&self, profile: &str) -> SessionInfo {
        let created = self.start(profile).await;
        wait_until("the agent to record the worker's reply", || async {
            read_trimmed(&self.scratch_file("reply.hex"))
        })
        .await;
        created
    }

    async fn activity(&self, id: &SessionId) -> Option<(AgentActivity, StateSource)> {
        let info = self.registry.inspect(id).await.expect("inspect session");
        info.activity.map(|activity| (activity, info.state_source))
    }

    /// The blocked kind of `id` in `session.inspect`, which must equal the one
    /// in `session.list`.
    async fn blocked_kind(&self, id: &SessionId) -> Option<BlockedKind> {
        let inspected = self
            .registry
            .inspect(id)
            .await
            .expect("inspect session")
            .blocked_kind;
        let listed = self
            .registry
            .list()
            .await
            .into_iter()
            .find(|info| &info.id == id)
            .expect("the session is listed")
            .blocked_kind;
        assert_eq!(inspected, listed, "inspect and list agree");
        inspected
    }

    async fn wait_blocked_kind(&self, id: &SessionId, expected: Option<BlockedKind>) {
        wait_until(&format!("the session to show {expected:?}"), || async {
            (self.blocked_kind(id).await == expected).then_some(())
        })
        .await;
    }

    async fn wait_activity(&self, id: &SessionId, expected: (AgentActivity, StateSource)) {
        wait_until(&format!("the session to read {expected:?}"), || async {
            (self.activity(id).await == Some(expected)).then_some(())
        })
        .await;
    }

    async fn input(
        &self,
        id: &SessionId,
        text: &str,
        until: AgentActivity,
    ) -> Result<protocol::SessionInputResult, protocol::ProtocolError> {
        self.registry
            .input(SessionInputParams {
                session_id: id.clone(),
                text: text.to_owned(),
                wait: Some(SessionInputWait {
                    until: Some(vec![until]),
                    timeout_ms: Some(WAIT_MS),
                    allow_prompt_accepted: None,
                }),
            })
            .await
    }

    fn scratch_file(&self, name: &str) -> PathBuf {
        self.scratch.join(name)
    }
}

fn read_trimmed(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// Writes one command byte to the FIFO the stand-in agent reads.
fn command(fixture: &Fixture, byte: u8) {
    std::fs::write(fixture.scratch_file("cmd"), [byte]).expect("write the command byte");
}

/// A hook report that reconfigures the detector through the session boundary
/// during an active fallback must not panic the detector task: the report
/// path (`report_agent` with an admitted hook identity) is the only
/// session-boundary trigger that reaches `Detector::reconfigure` with a
/// live stale record (a real standby exit tears the detector down instead
/// of reconfiguring it), and a reconfigure there ends the staleness before
/// it replaces the state.
#[tokio::test]
async fn a_report_during_an_active_fallback_reconfigures_without_panicking() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let fixture = Fixture::staleness(true).await;
    // The nested profile the hook report claims: admitted through the
    // identity hook (`pohunek:codex` is a hooked provider), so `report_agent`
    // accepts it and reconfigures the detector mid-fallback.
    std::fs::write(
        fixture.env.root().join("agents/nested-codex.toml"),
        format!(
            "base = \"codex\"\n{}program = \"/bin/sh\"\nargs = [\"-c\", \"sleep 30\"]\n",
            official_runtimes::profile_pin("codex"),
        ),
    )
    .expect("write the nested profile");
    let created = fixture.start("fake-reply-fifo").await;
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;

    command(&fixture, b'b');
    fixture
        .wait_activity(
            &created.id,
            (AgentActivity::Blocked, StateSource::OscProgress),
        )
        .await;
    command(&fixture, b'y');
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::Screen))
        .await;
    assert_fallback_visible(&fixture, &created.id).await;

    let reported = fixture
        .registry
        .report_agent(SessionReportAgentParams {
            session_id: created.id.clone(),
            source: "pohunek:codex".to_owned(),
            agent: "nested-codex".to_owned(),
            activity: Some(AgentActivity::Working),
            seq: Some(ReportSequence::new(1)),
            pid: None,
            agent_session_id: None,
            agent_session_path: None,
            pid_start_identity: None,
            monotonic_sequence: None,
            retryable_admission: false,
        })
        .await;
    assert!(
        reported.recorded,
        "the hook report reconfigures the detector"
    );
    // `detection` answers through the detector task only after it applied
    // the report's config generation, so the reconfigure below already ran:
    // the task cannot be stopped before it reaches `end_staleness`.
    fixture
        .registry
        .detection(&created.id)
        .await
        .expect("the reconfigured detector answers");

    // The detector task survived the reconfigure: the hook's own working
    // claim lands (the detector stays quiet behind a reported activity),
    // and a later screen state still publishes once the claim releases.
    fixture
        .wait_activity(&created.id, (AgentActivity::Working, StateSource::Report))
        .await;

    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

#[tokio::test]
async fn a_probe_waiting_agent_reports_activity_through_program_status() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let fixture = Fixture::new(true).await;
    let created = fixture.start("fake-reply-stdin").await;

    // The worker answers the probe exactly once, and the agent then reports idle.
    let reply = wait_until("the agent to record the worker's reply", || async {
        read_trimmed(&fixture.scratch_file("reply.hex"))
    })
    .await;
    assert_eq!(reply, REPLY_HEX);
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;

    let detection = fixture
        .registry
        .detection(&created.id)
        .await
        .expect("session.detection");
    // A client that predates the program-status kind decodes the result: the
    // record is not on the wire.
    let wire = serde_json::to_value(&detection).expect("serialize session.detection");
    let legacy: LegacyDetection =
        serde_json::from_value(wire).expect("an older client decodes session.detection");
    assert_eq!(legacy.supported_regions.len(), 10);
    assert!(!legacy.previews.is_empty());

    let flow = async {
        // A waited input that the agent answers with working evidence.
        let working = fixture
            .input(&created.id, "t", AgentActivity::Working)
            .await
            .expect("input until working");
        assert_eq!(working.activity, Some(AgentActivity::Working));
        assert_eq!(working.activity_source, Some(StateSource::OscProgress));
        command(&fixture, b'd');
        fixture
            .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
            .await;

        // A waited input that must see working evidence and then idle evidence.
        let release = async {
            fixture
                .wait_activity(
                    &created.id,
                    (AgentActivity::Working, StateSource::OscProgress),
                )
                .await;
            command(&fixture, b'd');
        };
        let idle = fixture.input(&created.id, "t", AgentActivity::Idle);
        let (idle, ()) = tokio::join!(idle, release);
        let idle = idle.expect("input until idle");
        assert_eq!(idle.activity, Some(AgentActivity::Idle));
        assert_eq!(idle.activity_source, Some(StateSource::OscProgress));
    };
    flow.await;
    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

/// A tracing writer that keeps what the daemon logs.
#[derive(Clone, Default)]
struct CapturedLog(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for CapturedLog {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log buffer").extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLog {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[tokio::test]
async fn a_profile_with_fork_args_starts_and_logs_that_they_are_ignored() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let captured = CapturedLog::default();
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_writer(captured.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .finish(),
    )
    .expect("no other subscriber is installed in this test process");
    let fixture = Fixture::new(true).await;
    let program = fixture.env.root().join("fake-agent");
    std::fs::write(
        fixture.env.root().join("agents/fake-fork-args.toml"),
        format!(
            "base = \"claude\"\n{}program = \"{}\"\nargs = [\"silent\", \"{}\", \"stdin\"]\nmanifest = \"fake\"\n\n[resume]\nreference_kind = \"id\"\nargs = [\"--resume\", \"{{reference}}\"]\nfork_args = [\"--resume\", \"{{reference}}\", \"--fork-session\"]\n\n[env]\nPATH = \"/usr/bin:/bin\"\n",
            official_runtimes::profile_pin("claude"),
            program.display(),
            fixture.scratch.display()
        ),
    )
    .expect("write the profile");

    let created = fixture.start("fake-fork-args").await;
    let logged = String::from_utf8_lossy(&captured.0.lock().expect("log buffer")).into_owned();
    assert!(
        logged.contains("ignoring resume.fork_args in the host profile"),
        "{logged}"
    );
    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

#[tokio::test]
async fn a_record_without_input_changes_the_activity() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let fixture = Fixture::new(true).await;
    let created = fixture.start("fake-reply-fifo").await;
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;

    command(&fixture, b'g');
    fixture
        .wait_activity(
            &created.id,
            (AgentActivity::Working, StateSource::OscProgress),
        )
        .await;
    command(&fixture, b'd');
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;

    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

/// Waits until the detector has published a process-sourced `working`.
async fn wait_process_working(
    events: &std::sync::Mutex<tokio::sync::broadcast::Receiver<Arc<protocol::Event>>>,
) {
    wait_until("the detector to publish Working/Process", || async {
        saw_process_working(&mut events.lock().expect("event receiver lock")).then_some(())
    })
    .await;
}

/// A program status `working` record after the write is a turn, also when the
/// detector already published `Working/Process` from the first input's output.
#[tokio::test]
async fn a_program_status_working_record_after_the_write_acknowledges_a_working_wait() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let fixture = Fixture::new(true).await;
    let created = fixture.start_after_reply("fake-late").await;
    let events = std::sync::Mutex::new(fixture.registry.subscribe());
    fixture
        .registry
        .input(SessionInputParams {
            session_id: created.id.clone(),
            text: "m".to_owned(),
            wait: None,
        })
        .await
        .expect("type the first input");
    wait_process_working(&events).await;

    // The record follows the write although Working/Process is already current.
    let working = fixture
        .input(&created.id, "g", AgentActivity::Working)
        .await
        .expect("the program status record is a turn");
    assert_eq!(working.activity, Some(AgentActivity::Working));
    assert_eq!(working.activity_source, Some(StateSource::OscProgress));
    assert_eq!(working.submitted, Some(true));
    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

#[tokio::test]
async fn a_blocked_record_is_blocked_activity_and_refuses_a_waited_input() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let fixture = Fixture::new(true).await;
    let created = fixture.start("fake-reply-stdin").await;
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;

    let blocked = fixture
        .input(&created.id, "b", AgentActivity::Blocked)
        .await
        .expect("input until blocked");
    assert_eq!(blocked.activity, Some(AgentActivity::Blocked));
    assert_eq!(blocked.activity_source, Some(StateSource::OscProgress));

    let refused = fixture
        .input(&created.id, "g", AgentActivity::Working)
        .await
        .expect_err("a blocked agent refuses a waited input");
    assert_eq!(refused.code, "session_agent_blocked");
    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

#[tokio::test]
async fn an_agent_that_gets_no_probe_answer_is_classified_from_the_screen() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    // The manifest opts in to records but not to the worker's answer, so the
    // program never sees a reply, as under tmux or at an older release.
    let fixture = Fixture::new(false).await;
    let created = fixture.start("fake-silent").await;
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::Screen))
        .await;

    fixture
        .registry
        .input(SessionInputParams {
            session_id: created.id.clone(),
            text: "k".to_owned(),
            wait: None,
        })
        .await
        .expect("type a key");
    let typed = wait_until("the agent to record its first input bytes", || async {
        read_trimmed(&fixture.scratch_file("typed.hex"))
    })
    .await;

    assert!(
        !typed.starts_with(&REPLY_HEX[..4]),
        "the worker writes no reply, so the first bytes are the typed key's framing: {typed}"
    );
    assert_eq!(
        fixture.activity(&created.id).await,
        Some((AgentActivity::Idle, StateSource::Screen))
    );
    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

#[tokio::test]
async fn a_restated_record_emits_no_agent_state() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let fixture = Fixture::new(true).await;
    let created = fixture.start("fake-reply-fifo").await;
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;
    command(&fixture, b'g');
    fixture
        .wait_activity(
            &created.id,
            (AgentActivity::Working, StateSource::OscProgress),
        )
        .await;
    let mut events = fixture.registry.subscribe();

    for _ in 0..5 {
        command(&fixture, b'g');
    }
    // A command the agent answers visibly after the restatements orders them
    // before the awaited edge.
    command(&fixture, b'd');
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;

    let mut states = Vec::new();
    while let Ok(event) = events.try_recv() {
        if event.event() == protocol::event::AGENT_STATE {
            states.push(event);
        }
    }
    assert_eq!(
        states.len(),
        1,
        "the restated working emits nothing; only the edge to idle does: {states:?}"
    );
    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

/// A `session.list` seed carries the activity epoch and revision of the
/// newest `agent_state` whose activity it shows, so a subscriber that
/// buffered that event while it seeded knows it is not newer than the seed.
#[tokio::test]
async fn a_listed_session_carries_the_revision_of_its_newest_agent_state() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let fixture = Fixture::new(true).await;
    let created = fixture.start("fake-reply-fifo").await;
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;
    let mut events = fixture.registry.subscribe();
    command(&fixture, b'g');
    fixture
        .wait_activity(
            &created.id,
            (AgentActivity::Working, StateSource::OscProgress),
        )
        .await;
    let seed = fixture
        .registry
        .list()
        .await
        .into_iter()
        .find(|info| info.id == created.id)
        .expect("the session is listed");
    assert_eq!(seed.activity, Some(AgentActivity::Working));
    assert_eq!(
        seed.activity_epoch.as_deref(),
        Some(fixture.registry.daemon_instance_id()),
        "the seed is scoped by this daemon epoch"
    );
    let seed_revision = seed.activity_revision.expect("activity was recorded");
    let matched: protocol::AgentStateEvent =
        wait_until("the agent_state of the seeded activity", || {
            let mut collected = Vec::new();
            while let Ok(event) = events.try_recv() {
                if event.event() == protocol::event::AGENT_STATE {
                    collected.push(event.payload().clone());
                }
            }
            async move {
                collected.into_iter().find_map(|payload| {
                    let decoded: protocol::AgentStateEvent =
                        serde_json::from_value(payload).expect("decode the agent_state event");
                    (decoded.revision == Some(seed_revision)).then_some(decoded)
                })
            }
        })
        .await;
    assert_eq!(matched.activity, AgentActivity::Working);
    assert_eq!(matched.activity_epoch, seed.activity_epoch);
    let seed_runtime = seed.runtime.as_ref().expect("the seed names a runtime");
    let event_runtime = matched
        .runtime
        .as_ref()
        .expect("agent_state names a runtime");
    assert_eq!(
        event_runtime.worker_instance_id(),
        seed_runtime
            .worker_instance_id
            .as_deref()
            .expect("seed instance"),
        "the matched event is the seed runtime's own"
    );
    assert_eq!(
        event_runtime.runtime_generation(),
        seed_runtime.runtime_generation,
        "the matched event is the seed runtime's own generation"
    );
    command(&fixture, b'd');
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;
    let reseeded = fixture
        .registry
        .inspect(&created.id)
        .await
        .expect("inspect the session");
    assert_eq!(
        reseeded.activity_epoch, seed.activity_epoch,
        "the epoch still scopes the cursor"
    );
    assert!(
        reseeded
            .activity_revision
            .is_some_and(|revision| revision > seed_revision),
        "a later inspect moves past the seeded event: {reseeded:?}"
    );
    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

/// The child records of a Claude background agent never change what the
/// session reads: they do not turn a held root `done` working. A child record
/// that dropped the held root record is not observed here, because the idle
/// reading the screen would then give is debounced and the held record is not
/// on the wire; `a_child_record_never_changes_the_root_record` in
/// `program_status_detector.rs` guards that direction at the detector.
#[tokio::test]
async fn a_background_agents_child_records_never_change_the_session_activity() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let fixture = Fixture::new(true).await;
    let created = fixture.start("fake-reply-fifo").await;
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;
    command(&fixture, b'g');
    fixture
        .wait_activity(
            &created.id,
            (AgentActivity::Working, StateSource::OscProgress),
        )
        .await;

    // The child records add no edge between the root `working` and `done`.
    let mut events = fixture.registry.subscribe();
    command(&fixture, b'c');
    command(&fixture, b'x');
    command(&fixture, b'd');
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;
    assert_eq!(
        agent_states(&mut events).len(),
        1,
        "only the root `done` changes the activity"
    );

    // The detector task answers `session.detection` from its own screen, so
    // once the marker shows there, it has consumed the chunk with the child
    // records. The root `blocked` record is written only then, so it cannot
    // share a chunk with them, and a child record read as a root `working`
    // would have published an edge before the awaited `blocked`.
    command(&fixture, b'c');
    command(&fixture, b'x');
    command(&fixture, b'm');
    wait_until("the detector to see the marker line", || async {
        let detection = fixture.registry.detection(&created.id).await.ok()?;
        detection
            .previews
            .iter()
            .any(|preview| preview.text.contains("SYNC"))
            .then_some(())
    })
    .await;
    command(&fixture, b'b');
    fixture
        .wait_activity(
            &created.id,
            (AgentActivity::Blocked, StateSource::OscProgress),
        )
        .await;
    assert_eq!(
        agent_states(&mut events).len(),
        1,
        "the child records over a held root `done` add no edge before the root `blocked`"
    );
    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

/// The `agent.state` events received so far.
fn agent_states(
    events: &mut tokio::sync::broadcast::Receiver<Arc<protocol::Event>>,
) -> Vec<Arc<protocol::Event>> {
    let mut states = Vec::new();
    while let Ok(event) = events.try_recv() {
        if event.event() == protocol::event::AGENT_STATE {
            states.push(event);
        }
    }
    states
}

/// Whether the events include a process-sourced `working` activity.
fn saw_process_working(
    events: &mut tokio::sync::broadcast::Receiver<Arc<protocol::Event>>,
) -> bool {
    agent_states(events).iter().any(|event| {
        event.payload()["activity"] == "working" && event.payload()["source"] == "process"
    })
}

#[tokio::test]
async fn a_release_below_authority_from_is_screen_only_and_gets_no_probe_answer() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    // The stand-in reports the locked Claude release, far below the gate.
    let fixture = Fixture::gated(true, Some("99.0.0")).await;
    let created = fixture.start("fake-recording").await;
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::Screen))
        .await;
    fixture
        .registry
        .input(SessionInputParams {
            session_id: created.id.clone(),
            text: "g".to_owned(),
            wait: None,
        })
        .await
        .expect("type a key");
    let typed = wait_until("the agent to record its first input bytes", || async {
        read_trimmed(&fixture.scratch_file("typed.hex"))
    })
    .await;
    assert!(
        !typed.starts_with(&REPLY_HEX[..4]),
        "the closed gate writes no probe reply: {typed}"
    );
    // The detector answers `session.detection` from its own screen, so once the
    // marker shows there it has consumed the chunk with the working record.
    wait_until("the detector to see the marker line", || async {
        let detection = fixture.registry.detection(&created.id).await.ok()?;
        detection
            .previews
            .iter()
            .any(|preview| preview.text.contains("SYNC"))
            .then_some(())
    })
    .await;
    assert_eq!(
        fixture.activity(&created.id).await,
        Some((AgentActivity::Idle, StateSource::Screen)),
        "a working record below the gate is ignored"
    );
    let status = fixture
        .registry
        .detection(&created.id)
        .await
        .expect("session.detection")
        .status
        .expect("the daemon reports the detection status");
    assert_eq!(status.state_source, Some(StateSource::Screen));
    assert!(!status.probe_answered);
    assert!(!status.record_present);
    assert!(status.gate.declared && !status.gate.open);
    assert_eq!(status.gate.reason, protocol::AuthorityGateReason::Below);
    assert_eq!(status.gate.authority_from.as_deref(), Some("99.0.0"));
    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

#[tokio::test]
async fn a_release_at_or_above_authority_from_answers_the_probe_and_reads_records() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let fixture = Fixture::gated(true, Some("0.0.1")).await;
    let created = fixture.start("fake-reply-stdin").await;
    let reply = wait_until("the agent to record the worker's reply", || async {
        read_trimmed(&fixture.scratch_file("reply.hex"))
    })
    .await;
    assert_eq!(reply, REPLY_HEX);
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;
    let status = fixture
        .registry
        .detection(&created.id)
        .await
        .expect("session.detection")
        .status
        .expect("the daemon reports the detection status");
    assert_eq!(status.state_source, Some(StateSource::OscProgress));
    assert!(status.probe_answered);
    assert!(status.record_present);
    assert!(status.gate.declared && status.gate.open);
    assert_eq!(status.gate.reason, protocol::AuthorityGateReason::AtOrAbove);
    assert_eq!(status.gate.authority_from.as_deref(), Some("0.0.1"));
    assert!(status.gate.runtime_version.is_some());
    assert!(status.last_evidence_age_ms.is_some());
    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

/// Name of the stand-in the nested scenarios run: a copy of the shell whose
/// kernel task name is the official Claude package's.
const NESTED_CLAUDE: &str = "claude";
/// Name of a stand-in no installed runtime recognises.
const NESTED_UNLISTED: &str = "unlisted-agent";

/// The probing program of the nested scenarios: it prints the probe, records
/// the first bytes that reach it, and then reports the record the byte `g`,
/// `b` or `d` asks for.
const NESTED_PROBER: &str = r#"
stty raw -echo
printf '\033]7501;?\033\\'
: > "$2/probed"
dd bs=1 count="$1" 2>/dev/null | od -An -v -tx1 | tr -d ' \n' > "$2/first.hex"
emit() { printf '\033]7501;state=%s:app=claude-code\033\\' "$1"; }
emit idle
while :; do
  c=$(dd bs=1 count=1 2>/dev/null)
  case "$c" in
    g) emit working ;;
    b) emit 'blocked:kind=permission' ;;
    d) emit done ;;
  esac
done
"#;

/// A shell session that starts `program` below its root process.
async fn nested_fixture(program: &'static str, first_bytes: usize) -> Fixture {
    Fixture::hosting(true, None, None, move |env, scratch| {
        let bin = env.root().join("nested-bin");
        std::fs::create_dir_all(&bin).expect("create the stand-in directory");
        let stand_in = bin.join(program);
        std::fs::copy("/bin/sh", &stand_in).expect("copy the shell as the stand-in");
        let script = bin.join("prober.sh");
        std::fs::write(&script, NESTED_PROBER).expect("write the probing program");
        let command = format!(
            "{} {} {first_bytes} {}; sleep 600",
            stand_in.display(),
            script.display(),
            scratch.display()
        );
        ShellCommand::new("/bin/sh", ["-c", command.as_str()])
    })
    .await
}

/// The kernel name of the stand-in Claude whose profile does not opt in.
const OPTED_OUT_CLAUDE: &str = "claude";

/// A Claude session whose own manifest does not opt in gets no reply to its
/// probe, although its process matches the `[process]` matchers the worker
/// lists for a shell session: the session's own runtime is left out of the list.
#[tokio::test]
async fn a_claude_session_whose_manifest_does_not_opt_in_is_never_answered() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let env = TestEnv::new().expect("create the test environment");
    let scratch = prepare_agents(&env, false, None);
    let program = env.root().join(OPTED_OUT_CLAUDE);
    std::fs::write(
        &program,
        format!(
            "#!/bin/sh\n{}stty raw -echo\nprintf '\\033]7501;?\\033\\\\'\n: > \"$1/probed\"\n\
             dd bs=1 count=1 2>/dev/null | od -An -v -tx1 | tr -d ' \\n' > \"$1/first.hex\"\nsleep 600\n",
            official_runtimes::sh_version_answer("claude")
        ),
    )
    .expect("write the stand-in Claude");
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
        .expect("make the stand-in executable");
    std::fs::write(
        env.root().join("agents/fake-opted-out.toml"),
        format!(
            "base = \"claude\"\n{}program = \"{}\"\nargs = [\"{}\"]\nmanifest = \"fake\"\n\n[env]\nPATH = \"/usr/bin:/bin\"\n",
            official_runtimes::profile_pin("claude"),
            program.display(),
            scratch.display()
        ),
    )
    .expect("write the profile");
    let registry = registry_over(
        &env,
        ShellCommand::new("/bin/sh", ["-c", "sleep 600"]),
        None,
        Arc::new(SubprocessWorkerLauncher::new()),
        true,
    )
    .await;
    let fixture = Fixture {
        env: Arc::new(env),
        registry,
        scratch,
    };
    let created = fixture.start("fake-opted-out").await;

    wait_until("the program to print its probe", || async {
        fixture.scratch_file("probed").exists().then_some(())
    })
    .await;
    fixture
        .registry
        .input(SessionInputParams {
            session_id: created.id.clone(),
            text: "x".to_owned(),
            wait: None,
        })
        .await
        .expect("type a byte");
    let first = wait_until("the program to record its first byte", || async {
        read_trimmed(&fixture.scratch_file("first.hex"))
    })
    .await;
    assert_eq!(first, "78", "the first byte is the typed `x`, not a reply");
    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

/// The Claude floor, which the stand-in agent's manifest names as its
/// `authority_from`.
const CLAUDE_FLOOR: &str = "2.1.309";

/// A session re-attached by a restarted daemon has no stored release, yet its
/// records stay authoritative: the held `working` record is restored from the
/// retained output and the next record moves the activity.
#[tokio::test]
async fn a_session_reattached_after_a_daemon_restart_keeps_reading_its_records() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let env = Arc::new(TestEnv::new().expect("create the test environment"));
    let scratch = prepare_agents(&env, true, Some(CLAUDE_FLOOR));
    let launcher = Arc::new(SubprocessWorkerLauncher::new());
    let store = Some(env.state_home().join("metadata.jsonl"));
    let hosted = |registry| Fixture {
        env: Arc::clone(&env),
        registry,
        scratch: scratch.clone(),
    };
    let shell = || ShellCommand::new("/bin/sh", ["-c", "sleep 600"]);

    // The first daemon runs on a runtime of its own that ends with it, which
    // releases the worker lease as a daemon process exit does.
    let id = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("first daemon runtime");
                runtime.block_on(async {
                    let registry =
                        registry_over(&env, shell(), store.clone(), Arc::clone(&launcher), true)
                            .await;
                    let first = hosted(registry);
                    let created = first.start("fake-reply-fifo").await;
                    first
                        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
                        .await;
                    command(&first, b'g');
                    first
                        .wait_activity(
                            &created.id,
                            (AgentActivity::Working, StateSource::OscProgress),
                        )
                        .await;
                    first.registry.begin_daemon_shutdown();
                    created.id
                })
            })
            .join()
            .expect("first daemon thread")
    });

    let restarted = hosted(registry_over(&env, shell(), store, launcher, false).await);
    restarted
        .registry
        .reconcile_workers()
        .await
        .expect("the restarted daemon adopts the worker");
    restarted
        .wait_activity(&id, (AgentActivity::Working, StateSource::OscProgress))
        .await;
    let status = restarted
        .registry
        .detection(&id)
        .await
        .expect("session.detection")
        .status
        .expect("the daemon reports the detection status");
    assert!(status.gate.declared && status.gate.open, "{status:?}");

    command(&restarted, b'd');
    restarted
        .wait_activity(&id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;
    restarted
        .registry
        .stop(&id)
        .await
        .expect("stop the session");
}

/// A status line whose timer the terminal width cut reads working from the
/// screen alone; a transcript bullet that only looks like one reads idle.
#[tokio::test]
async fn a_width_cut_status_line_reads_working_and_a_lookalike_bullet_reads_idle() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let fixture = Fixture::new(false).await;
    let created = fixture.start("fake-screen").await;
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::Screen))
        .await;

    for (shown, reads) in [
        (b's', AgentActivity::Working),
        (b'b', AgentActivity::Idle),
        (b'w', AgentActivity::Working),
        (b'n', AgentActivity::Idle),
        (b's', AgentActivity::Working),
        (b'k', AgentActivity::Idle),
    ] {
        command(&fixture, shown);
        fixture
            .wait_activity(&created.id, (reads, StateSource::Screen))
            .await;
    }
    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

/// A Claude started below a shell session gets the worker's reply to its probe
/// and its records drive the session's activity, though the shell session's own
/// runtime answers no probe.
#[tokio::test]
async fn a_claude_started_below_a_shell_is_answered_and_its_records_drive_the_activity() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let fixture = nested_fixture(NESTED_CLAUDE, REPLY_BYTES).await;
    let created = fixture.start("shell").await;

    let reply = wait_until("the nested Claude to record the worker's reply", || async {
        read_trimmed(&fixture.scratch_file("first.hex"))
    })
    .await;
    assert_eq!(reply, REPLY_HEX);
    // The records the program sent before the process scan recognised it were
    // dropped with the shell's detector; the ones after the swap are held.
    wait_until(
        "the process scan to recognise the nested Claude",
        || async {
            let info = fixture.registry.inspect(&created.id).await.ok()?;
            (info.active_agent.as_deref() == Some("claude")).then_some(())
        },
    )
    .await;
    for (byte, expected) in [
        (b'g', AgentActivity::Working),
        (b'b', AgentActivity::Blocked),
        (b'd', AgentActivity::Idle),
    ] {
        fixture
            .registry
            .input(SessionInputParams {
                session_id: created.id.clone(),
                text: String::from(char::from(byte)),
                wait: None,
            })
            .await
            .expect("type a command byte");
        fixture
            .wait_activity(&created.id, (expected, StateSource::OscProgress))
            .await;
    }
    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

/// A program no installed runtime recognises gets no reply to its probe, so
/// the first bytes it reads are the ones typed at it.
#[tokio::test]
async fn an_unlisted_program_started_below_a_shell_gets_no_probe_reply() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let fixture = nested_fixture(NESTED_UNLISTED, 1).await;
    let created = fixture.start("shell").await;

    // Type only once the program has printed its probe in raw mode, so a reply
    // would be the first byte it reads.
    wait_until("the program to print its probe", || async {
        fixture.scratch_file("probed").exists().then_some(())
    })
    .await;
    fixture
        .registry
        .input(SessionInputParams {
            session_id: created.id.clone(),
            text: "x".to_owned(),
            wait: None,
        })
        .await
        .expect("type a byte");
    let first = wait_until("the program to record its first byte", || async {
        read_trimmed(&fixture.scratch_file("first.hex"))
    })
    .await;
    assert_eq!(first, "78", "the first byte is the typed `x`, not a reply");
    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

/// The notification projector over an inbox that surfaces attention at once.
struct Attention {
    notifications: NotificationService,
    projector: DriverHandle,
    _coordinator: DriverHandle,
}

impl Attention {
    fn start(fixture: &Fixture) -> Self {
        let attention = Self::spawn(fixture);
        fixture.registry.spawn_agent_state_hooks();
        attention
    }

    /// Spawns the projector and the coordinator on the current runtime.
    fn spawn(fixture: &Fixture) -> Self {
        let notifications = NotificationService::open_with_settings(
            &fixture.env.root().join("daemon-data"),
            pohunek_service_config::NotificationSettings {
                attention_debounce_secs: 0,
                ..pohunek_service_config::DEFAULT_NOTIFICATION_SETTINGS
            },
        )
        .expect("open the notification inbox");
        let tasks = DaemonShutdown::default();
        let (coordinator, attention) =
            AttentionCoordinator::spawn(&tasks, notifications.clone(), &fixture.registry);
        let projector = spawn_projector(
            &tasks,
            &fixture.registry,
            notifications.clone(),
            coordinator,
        );
        Self {
            notifications,
            projector,
            _coordinator: attention,
        }
    }

    fn records(&self, id: &SessionId) -> Vec<NotificationRecord> {
        self.notifications
            .list(NotificationListParams {
                session_id: Some(id.clone()),
                ..NotificationListParams::default()
            })
            .expect("list the notifications")
            .notifications
    }

    /// Waits for the session's first attention record.
    async fn first_record(&self, id: &SessionId) -> NotificationRecord {
        wait_until("the attention record", || async {
            self.records(id).into_iter().next()
        })
        .await
    }

    async fn end(self) {
        self.projector.stop().await;
    }
}

/// The kind of a blocked record picks the attention record: a permission is an
/// approval, a question and an authentication are `agent_blocked` with their
/// reason, and a record without a kind keeps the generic reason. Each wait
/// yields exactly one record.
#[tokio::test]
async fn a_blocked_records_kind_chooses_the_attention_record() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let fixture = Fixture::new(true).await;
    let attention = Attention::start(&fixture);
    for (byte, kind, reason, snapshot_kind) in [
        (
            b'b',
            NotificationKind::ApprovalRequired,
            "permission",
            BlockedKind::Permission,
        ),
        (
            b'u',
            NotificationKind::AgentBlocked,
            "question",
            BlockedKind::Question,
        ),
        (
            b'a',
            NotificationKind::AgentBlocked,
            "auth",
            BlockedKind::Auth,
        ),
        (
            b'n',
            NotificationKind::AgentBlocked,
            "blocked",
            BlockedKind::Unspecified,
        ),
    ] {
        let created = fixture.start("fake-reply-fifo").await;
        fixture
            .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
            .await;
        command(&fixture, byte);
        fixture
            .wait_activity(
                &created.id,
                (AgentActivity::Blocked, StateSource::OscProgress),
            )
            .await;

        assert_eq!(
            fixture.blocked_kind(&created.id).await,
            Some(snapshot_kind),
            "{reason}: the snapshot names what the agent waits for"
        );
        let record = attention.first_record(&created.id).await;
        assert_eq!(record.kind, kind, "{reason}");
        assert_eq!(
            record.metadata.get("reason").map(String::as_str),
            Some(reason)
        );
        assert_eq!(record.status, NotificationStatus::Unread, "{reason}");
        assert_eq!(
            attention.records(&created.id).len(),
            1,
            "{reason}: one record"
        );

        fixture
            .registry
            .stop(&created.id)
            .await
            .expect("stop the session");
    }

    // A blocked reading that names another kind replaces the record.
    let created = fixture.start("fake-reply-fifo").await;
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;
    command(&fixture, b'u');
    let first = attention.first_record(&created.id).await;
    assert_eq!(first.kind, NotificationKind::AgentBlocked);
    fixture
        .wait_blocked_kind(&created.id, Some(BlockedKind::Question))
        .await;
    command(&fixture, b'b');
    fixture
        .wait_blocked_kind(&created.id, Some(BlockedKind::Permission))
        .await;
    wait_until("the permission record to replace the question", || async {
        let records = attention.records(&created.id);
        let unread: Vec<_> = records
            .iter()
            .filter(|record| record.status == NotificationStatus::Unread)
            .collect();
        (unread.len() == 1 && unread[0].kind == NotificationKind::ApprovalRequired).then_some(())
    })
    .await;
    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
    attention.end().await;
}

/// The lines the detector journaled for a record it cannot map.
fn unmapped_journal_lines(log: &str) -> Vec<&str> {
    log.lines()
        .filter(|line| line.contains("session.program_status.unmapped"))
        .collect()
}

/// The lines the detector journaled for a usage-limit screen.
fn usage_limit_journal_lines(log: &str) -> Vec<&str> {
    log.lines()
        .filter(|line| line.contains("session.program_status.limit_screen"))
        .collect()
}

/// A record the detector cannot map is journaled at info without the text it
/// carries, and a usage-limit screen journals the 7501 evidence held at that
/// moment. Neither changes state: an unknown `kind` still applies the record as
/// blocked without a kind, a rejected payload is only journaled, and the
/// usage-limit screen is diagnostics only (#2101).
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "the journal scenario pins both unmapped shapes, their count, the late-line recount, and the usage-limit sighting"
)]
async fn the_program_status_diagnostics_are_journaled_at_info_without_their_text() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let captured = CapturedLog::default();
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_writer(captured.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .finish(),
    )
    .expect("no other subscriber is installed in this test process");
    let fixture = Fixture::new(true).await;
    let attention = Attention::start(&fixture);
    let created = fixture.start("fake-reply-fifo").await;
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;

    command(&fixture, b'L');
    fixture
        .wait_activity(
            &created.id,
            (AgentActivity::Blocked, StateSource::OscProgress),
        )
        .await;
    fixture
        .wait_blocked_kind(&created.id, Some(BlockedKind::Unspecified))
        .await;

    let logged = wait_until("the journal of the unmapped records", || async {
        let logged = String::from_utf8_lossy(&captured.0.lock().expect("log buffer")).into_owned();
        let lines = unmapped_journal_lines(&logged);
        let journaled = |reason: &str| lines.iter().any(|line| line.contains(reason));
        (journaled("reason=\"unknown_kind\"") && journaled("reason=\"rejected\"")).then_some(logged)
    })
    .await;

    let lines = unmapped_journal_lines(&logged);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.contains("reason=\"unknown_kind\""))
            .count(),
        1,
        "{lines:?}"
    );
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.contains("reason=\"rejected\""))
            .count(),
        1,
        "{lines:?}"
    );
    let unknown_kind = lines
        .iter()
        .find(|line| line.contains("reason=\"unknown_kind\""))
        .expect("the unknown kind is journaled");
    for expected in [
        "state=\"blocked\"",
        "kind=\"limit\"",
        "app=\"fake\"",
        "has_msg=true",
        "has_title=false",
    ] {
        assert!(
            unknown_kind.contains(expected),
            "{expected}: {unknown_kind}"
        );
    }
    let rejected = lines
        .iter()
        .find(|line| line.contains("reason=\"rejected\""))
        .expect("the rejected record is journaled");
    // The rejected payload names no `kind`, which renders empty.
    for expected in [
        "state=\"limit\"",
        "kind=\"\"",
        "app=\"fake\"",
        "has_msg=true",
        "has_title=false",
    ] {
        assert!(rejected.contains(expected), "{expected}: {rejected}");
    }
    // The text of `msg` never reaches the log, in clear or encoded form.
    for secret in [
        "secret-limit-text",
        "secret-state-text",
        "c2VjcmV0LWxpbWl0LXRleHQ=",
        "c2VjcmV0LXN0YXRlLXRleHQ=",
    ] {
        assert!(!logged.contains(secret), "{secret}: {logged}");
    }

    assert_eq!(
        fixture.activity(&created.id).await,
        Some((AgentActivity::Blocked, StateSource::OscProgress)),
        "the rejected record leaves the state of the applied one"
    );
    let record = attention.first_record(&created.id).await;
    assert_eq!(record.kind, NotificationKind::AgentBlocked);
    assert_eq!(
        record.metadata.get("reason").map(String::as_str),
        Some("blocked")
    );
    assert_eq!(attention.records(&created.id).len(), 1, "one record");

    command(&fixture, b'Q');
    let logged = wait_until("the usage-limit sighting", || async {
        let logged = String::from_utf8_lossy(&captured.0.lock().expect("log buffer")).into_owned();
        (!usage_limit_journal_lines(&logged).is_empty()).then_some(logged)
    })
    .await;
    let lines = usage_limit_journal_lines(&logged);
    assert_eq!(lines.len(), 1, "one sighting per screen: {lines:?}");
    let sighting = lines[0];
    for expected in [
        "marker=\"usage limit reached\"",
        "record=\"app=fake:state=blocked\"",
        "record_age_ms=",
        "stale=false",
        "activity=\"blocked\"",
        // The rejected payload sent after the applied one is the latest unmapped one.
        "unmapped_reason=\"rejected\"",
        "unmapped_state=\"limit\"",
        "unmapped_kind=\"\"",
        "unmapped_app=\"fake\"",
        "unmapped_has_msg=true",
        "unmapped_has_title=false",
    ] {
        assert!(sighting.contains(expected), "{expected}: {sighting}");
    }
    // The usage-limit screen is diagnostics only: the held record and the
    // activity are unchanged, and no message text reaches the log.
    assert_eq!(
        fixture.activity(&created.id).await,
        Some((AgentActivity::Blocked, StateSource::OscProgress)),
        "the limit screen and the rejected payload sent after the applied record change no activity"
    );
    assert_eq!(
        fixture.blocked_kind(&created.id).await,
        Some(BlockedKind::Unspecified),
        "the rejected payload after the applied one leaves its blocked kind"
    );
    for secret in [
        "secret-limit-text",
        "secret-state-text",
        "c2VjcmV0LWxpbWl0LXRleHQ=",
        "c2VjcmV0LXN0YXRlLXRleHQ=",
    ] {
        assert!(!logged.contains(secret), "{secret}: {logged}");
    }

    let logged = String::from_utf8_lossy(&captured.0.lock().expect("log buffer")).into_owned();
    let lines = unmapped_journal_lines(&logged);
    assert_eq!(
        lines.len(),
        2,
        "a journal line written late is counted too: {lines:?}"
    );

    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
    attention.end().await;
}

/// Regression: a blocked record followed by an idle record (Esc, a denial, an
/// auto-denial) closes the attention record instead of leaving it unread until
/// the next turn.
#[tokio::test]
async fn a_blocked_record_followed_by_an_idle_record_resolves_the_attention() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let fixture = Fixture::new(true).await;
    let attention = Attention::start(&fixture);
    let created = fixture.start("fake-reply-fifo").await;
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;
    command(&fixture, b'b');
    let record = attention.first_record(&created.id).await;
    assert_eq!(record.status, NotificationStatus::Unread);
    assert_eq!(
        fixture.blocked_kind(&created.id).await,
        Some(BlockedKind::Permission)
    );

    command(&fixture, b'i');
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;
    assert_eq!(
        fixture.blocked_kind(&created.id).await,
        None,
        "an idle record ends the blocked kind"
    );
    wait_until("the attention record to resolve", || async {
        attention
            .records(&created.id)
            .iter()
            .all(|record| record.status != NotificationStatus::Unread)
            .then_some(())
    })
    .await;

    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
    attention.end().await;
}

/// A stale blocked record over an idle prompt box resolves the attention:
/// the fallback idle proves the screen showed no dialog for the whole
/// staleness window, the way an idle record proves the dialog closed.
#[tokio::test]
async fn a_stale_blocked_fallback_idle_resolves_the_attention() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let fixture = Fixture::staleness(true).await;
    let attention = Attention::start(&fixture);
    let created = fixture.start("fake-reply-fifo").await;
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;
    // The weak blocker keeps the screen in agreement with the blocked record
    // until the prompt box returns, so the staleness clock starts at `y`.
    command(&fixture, b'W');
    command(&fixture, b'b');
    let record = attention.first_record(&created.id).await;
    assert_eq!(record.status, NotificationStatus::Unread);

    command(&fixture, b'y');
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::Screen))
        .await;
    wait_until("the attention record to resolve", || async {
        attention
            .records(&created.id)
            .iter()
            .all(|record| record.status != NotificationStatus::Unread)
            .then_some(())
    })
    .await;

    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
    attention.end().await;
}

/// After a root `clear` dropped a blocked record, the program's redraw is a
/// repaint and leaves the approval the record opened `Unread` when the erase
/// passes the process edge on its own (`e`, then the box): the split chunking.
/// A later repaint keeps it open, and the program's next working record
/// resolves it straight after a process edge.
#[tokio::test]
async fn a_split_redraw_after_a_cleared_record_leaves_the_approval_open() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let mut cleared = ClearedApproval::start().await;
    command(&cleared.fixture, b'e');
    cleared
        .fixture
        .wait_activity(&cleared.id, (AgentActivity::Working, StateSource::Process))
        .await;
    command(&cleared.fixture, b'y');
    cleared
        .fixture
        .wait_activity(&cleared.id, (AgentActivity::Idle, StateSource::Screen))
        .await;
    cleared
        .assert_open_until_a_turn("after the split redraw")
        .await;
    cleared.finish().await;
}

/// The single-write redraw (`Z`: the erase and the box in one write, which
/// reaches the detector as structured evidence unless the terminal splits
/// the read) leaves the approval `Unread` too, as does a later repaint; the
/// program's next working record resolves it. The chunking is not asserted:
/// the outcome is the same either way, and the projector test
/// `a_repaint_after_a_screen_idle_leaves_a_record_backed_approval_open`
/// pins the single-chunk sequence where no read can split it.
#[tokio::test]
async fn a_single_write_redraw_after_a_cleared_record_leaves_the_approval_open() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let mut cleared = ClearedApproval::start().await;
    command(&cleared.fixture, b'Z');
    cleared
        .fixture
        .wait_activity(&cleared.id, (AgentActivity::Idle, StateSource::Screen))
        .await;
    cleared
        .assert_open_until_a_turn("after the single-write redraw")
        .await;
    cleared.finish().await;
}

/// A session whose blocked record opened an approval and was then dropped by
/// a root `clear`, with the projector and the coordinator running.
struct ClearedApproval {
    fixture: Fixture,
    attention: Attention,
    id: SessionId,
    events: tokio::sync::broadcast::Receiver<Arc<protocol::Event>>,
    fences: Vec<SessionId>,
}

impl ClearedApproval {
    /// Opens the approval and clears the record. The weak blocker keeps the
    /// screen in agreement with the blocked record until the prompt box
    /// returns, so no staleness clock runs.
    async fn start() -> Self {
        let fixture = Fixture::staleness(true).await;
        let attention = Attention::start(&fixture);
        let created = fixture.start("fake-reply-fifo").await;
        fixture
            .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
            .await;
        command(&fixture, b'W');
        command(&fixture, b'b');
        fixture
            .wait_activity(
                &created.id,
                (AgentActivity::Blocked, StateSource::OscProgress),
            )
            .await;
        let record = attention.first_record(&created.id).await;
        assert_eq!(record.kind, NotificationKind::ApprovalRequired);
        assert_eq!(record.status, NotificationStatus::Unread);
        let events = fixture.registry.subscribe();
        command(&fixture, b'C');
        Self {
            fixture,
            attention,
            id: created.id,
            events,
            fences: Vec::new(),
        }
    }

    /// Asserts the approval is still `Unread` once the projector has handled
    /// everything published so far, then repaints again (`e`) and asserts the
    /// same, then reports a working record and waits for the resolve.
    async fn assert_open_until_a_turn(&mut self, after: &str) {
        let published = activities_until_screen_idle(&mut self.events, &self.id);
        eprintln!("published {after}: {published:?}");
        self.fence().await;
        self.assert_unread(&format!("{after}; published: {published:?}"));

        command(&self.fixture, b'e');
        self.fixture
            .wait_activity(&self.id, (AgentActivity::Working, StateSource::Process))
            .await;
        self.fence().await;
        self.assert_unread("after a later repaint");

        command(&self.fixture, b'g');
        self.fixture
            .wait_activity(&self.id, (AgentActivity::Working, StateSource::OscProgress))
            .await;
        wait_until("the working record to resolve the approval", || async {
            let records = self.attention.records(&self.id);
            (records.len() == 1 && records[0].status == NotificationStatus::Acknowledged)
                .then_some(())
        })
        .await;
    }

    fn assert_unread(&self, context: &str) {
        let records = self.attention.records(&self.id);
        assert_eq!(records.len(), 1, "{context}");
        assert_eq!(
            records[0].status,
            NotificationStatus::Unread,
            "a repaint leaves the approval open; {context}"
        );
    }

    /// A new session's blocked record fences the projector and the
    /// coordinator, which handle the events and commands of all sessions in
    /// order.
    async fn fence(&mut self) {
        let fence = self.fixture.start("fake-reply-stdin").await;
        self.fixture
            .wait_activity(&fence.id, (AgentActivity::Idle, StateSource::OscProgress))
            .await;
        self.fixture
            .input(&fence.id, "b", AgentActivity::Blocked)
            .await
            .expect("input until blocked");
        self.attention.first_record(&fence.id).await;
        self.fences.push(fence.id);
    }

    async fn finish(self) {
        for id in std::iter::once(&self.id).chain(&self.fences) {
            self.fixture
                .registry
                .stop(id)
                .await
                .expect("stop the session");
        }
        self.attention.end().await;
    }
}

/// The activities `id` published up to and including its first screen idle.
///
/// Each is the `(activity, source)` pair of one `agent_state` event of `id`.
///
/// # Panics
///
/// Panics when the receiver lagged, since dropped events would hide a working
/// edge, or when no screen idle of `id` is buffered.
fn activities_until_screen_idle(
    events: &mut tokio::sync::broadcast::Receiver<Arc<protocol::Event>>,
    id: &SessionId,
) -> Vec<(String, String)> {
    let mut published = Vec::new();
    loop {
        let event = match events.try_recv() {
            Ok(event) => event,
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(skipped)) => {
                panic!("the event receiver lagged by {skipped} events")
            }
            Err(error) => {
                panic!("no screen idle of {id:?} among the events: {error}; {published:?}")
            }
        };
        let payload = event.payload();
        if event.event() != protocol::event::AGENT_STATE || payload["session_id"] != id.0.as_str() {
            continue;
        }
        let field = |name: &str| {
            payload[name]
                .as_str()
                .unwrap_or_else(|| panic!("an agent_state names its {name}: {payload}"))
                .to_owned()
        };
        let entry = (field("activity"), field("source"));
        let screen_idle = entry.0 == "idle" && entry.1 == "screen";
        published.push(entry);
        if screen_idle {
            return published;
        }
    }
}

/// A screen dialog that wins over a held `blocked` record carries the record's
/// kind: a permission prompt the screen rules read is still an approval.
#[tokio::test]
async fn a_screen_dialog_over_a_permission_record_is_an_approval() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let fixture = Fixture::new(true).await;
    let attention = Attention::start(&fixture);
    let created = fixture.start("fake-reply-fifo").await;
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;
    command(&fixture, b'P');
    fixture
        .wait_activity(&created.id, (AgentActivity::Blocked, StateSource::Screen))
        .await;

    assert_eq!(
        fixture.blocked_kind(&created.id).await,
        Some(BlockedKind::Permission),
        "a screen dialog reports the record's kind"
    );
    let record = attention.first_record(&created.id).await;
    assert_eq!(record.kind, NotificationKind::ApprovalRequired);
    assert_eq!(
        record.metadata.get("reason").map(String::as_str),
        Some("permission")
    );
    assert_eq!(attention.records(&created.id).len(), 1);

    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
    attention.end().await;
}

/// A dialog only the screen saw is not closed by a later idle record: the
/// attention record stays unread. A second session's blocked record fences the
/// projector, which handles the events of all sessions in order.
#[tokio::test]
async fn an_idle_record_after_a_screen_only_dialog_leaves_the_attention_open() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let fixture = Fixture::new(true).await;
    let attention = Attention::start(&fixture);
    let created = fixture.start("fake-reply-fifo").await;
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;
    command(&fixture, b'k');
    fixture
        .wait_activity(&created.id, (AgentActivity::Blocked, StateSource::Screen))
        .await;
    let record = attention.first_record(&created.id).await;
    assert_eq!(record.kind, NotificationKind::AgentBlocked);
    assert_eq!(
        fixture.blocked_kind(&created.id).await,
        None,
        "a dialog only the screen saw names no kind"
    );

    command(&fixture, b'y');
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;

    let fence = fixture.start("fake-reply-stdin").await;
    fixture
        .wait_activity(&fence.id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;
    fixture
        .input(&fence.id, "b", AgentActivity::Blocked)
        .await
        .expect("input until blocked");
    attention.first_record(&fence.id).await;

    let records = attention.records(&created.id);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].status, NotificationStatus::Unread);

    for id in [&created.id, &fence.id] {
        fixture.registry.stop(id).await.expect("stop the session");
    }
    attention.end().await;
}

/// A `blocked` record that names no kind, under a dialog the screen rules also
/// read, is still backed by the record: an idle record after it closes the
/// attention record, and the snapshot reports the kind `unspecified`.
#[tokio::test]
async fn an_idle_record_after_a_kindless_record_under_a_dialog_resolves_the_attention() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let fixture = Fixture::new(true).await;
    let attention = Attention::start(&fixture);
    let created = fixture.start("fake-reply-fifo").await;
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;
    command(&fixture, b'K');
    fixture
        .wait_activity(&created.id, (AgentActivity::Blocked, StateSource::Screen))
        .await;
    let record = attention.first_record(&created.id).await;
    assert_eq!(record.kind, NotificationKind::AgentBlocked);
    assert_eq!(record.status, NotificationStatus::Unread);
    let listed = fixture
        .registry
        .list()
        .await
        .into_iter()
        .find(|info| info.id == created.id)
        .expect("the session is listed");
    assert_eq!(
        serde_json::to_value(&listed).expect("serialize the snapshot")["blocked_kind"],
        "unspecified",
        "the snapshot carries the kind on the wire"
    );

    command(&fixture, b'Y');
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;
    wait_until("the attention record to resolve", || async {
        attention
            .records(&created.id)
            .iter()
            .all(|record| record.status != NotificationStatus::Unread)
            .then_some(())
    })
    .await;

    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
    attention.end().await;
}

/// A projector that lags past the `kind=permission` event re-reads the session
/// snapshot, and the snapshot still says what the agent waits for: the record is
/// an approval, not a generic block. The projector runs on a runtime nobody
/// drives while the events pass, so its receiver overflows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_projector_that_lags_past_a_permission_event_still_derives_an_approval() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let captured = CapturedLog::default();
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_writer(captured.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .finish(),
    )
    .expect("no other subscriber is installed in this test process");
    let fixture = Fixture::new(true).await;
    let idle_runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime that is driven on demand");
    let attention = std::thread::scope(|scope| {
        scope
            .spawn(|| idle_runtime.block_on(async { Attention::spawn(&fixture) }))
            .join()
            .expect("spawn the projector")
    });
    fixture.registry.spawn_agent_state_hooks();

    let created = fixture.start("fake-reply-fifo").await;
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;
    command(&fixture, b'b');
    fixture
        .wait_activity(
            &created.id,
            (AgentActivity::Blocked, StateSource::OscProgress),
        )
        .await;
    for round in 0..LAG_OVERFLOW_EVENTS {
        fixture
            .registry
            .rename(&created.id, Some(format!("lag-{round}")))
            .await
            .expect("rename the session");
    }

    let record = std::thread::scope(|scope| {
        scope
            .spawn(|| idle_runtime.block_on(attention.first_record(&created.id)))
            .join()
            .expect("drive the projector")
    });
    assert_eq!(record.kind, NotificationKind::ApprovalRequired);
    assert_eq!(
        record.metadata.get("reason").map(String::as_str),
        Some("permission")
    );
    let log = String::from_utf8_lossy(&captured.0.lock().expect("log buffer")).into_owned();
    assert!(
        log.contains("notification projector lagged"),
        "the approval came from the snapshot resync, not the live event: {log}"
    );

    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
    std::thread::scope(|scope| {
        scope
            .spawn(|| idle_runtime.block_on(attention.end()))
            .join()
            .expect("stop the projector");
    });
    // A runtime cannot be dropped inside an async context.
    idle_runtime.shutdown_background();
}

/// Events the session registry keeps for a lagging subscriber (the capacity of
/// its produced-event channel is 128); twice that many renames overflow it.
const LAG_OVERFLOW_EVENTS: usize = 256;

/// The blocked kind is derived, not stored: a restarted daemon that re-adopts
/// the worker shows it again once the detector reads the held record.
#[tokio::test]
async fn a_session_reattached_after_a_daemon_restart_shows_its_blocked_kind_again() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let env = Arc::new(TestEnv::new().expect("create the test environment"));
    let scratch = prepare_agents(&env, true, Some(CLAUDE_FLOOR));
    let launcher = Arc::new(SubprocessWorkerLauncher::new());
    let store = Some(env.state_home().join("metadata.jsonl"));
    let hosted = |registry| Fixture {
        env: Arc::clone(&env),
        registry,
        scratch: scratch.clone(),
    };
    let shell = || ShellCommand::new("/bin/sh", ["-c", "sleep 600"]);

    let id = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("first daemon runtime");
                runtime.block_on(async {
                    let registry =
                        registry_over(&env, shell(), store.clone(), Arc::clone(&launcher), true)
                            .await;
                    let first = hosted(registry);
                    let created = first.start("fake-reply-fifo").await;
                    first
                        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
                        .await;
                    command(&first, b'b');
                    first
                        .wait_blocked_kind(&created.id, Some(BlockedKind::Permission))
                        .await;
                    first.registry.begin_daemon_shutdown();
                    created.id
                })
            })
            .join()
            .expect("first daemon thread")
    });

    let restarted = hosted(registry_over(&env, shell(), store, launcher, false).await);
    restarted
        .registry
        .reconcile_workers()
        .await
        .expect("the restarted daemon adopts the worker");
    restarted
        .wait_blocked_kind(&id, Some(BlockedKind::Permission))
        .await;
    restarted
        .wait_activity(&id, (AgentActivity::Blocked, StateSource::OscProgress))
        .await;

    command(&restarted, b'i');
    restarted.wait_blocked_kind(&id, None).await;
    restarted
        .registry
        .stop(&id)
        .await
        .expect("stop the session");
}

/// A client that reseeds after a reconnect reads the blocked kind from
/// `session.list` and `session.inspect` over the control socket.
#[tokio::test]
async fn a_client_reseeding_over_the_control_socket_reads_the_blocked_kind() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let fixture = Fixture::new(true).await;
    let created = fixture.start("fake-reply-fifo").await;
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;
    command(&fixture, b'b');
    fixture
        .wait_blocked_kind(&created.id, Some(BlockedKind::Permission))
        .await;

    let socket = fixture.env.root().join("control.sock");
    let governance = Arc::new(
        HostGovernanceService::open(fixture.env.root().join("governance"))
            .await
            .expect("open the host-governance service"),
    );
    let state = DaemonState::new(
        HealthInfo::new("0.0.0-test"),
        fixture.registry.clone(),
        governance,
        support::overlay_registry(),
        OverlaySource::Default,
    );
    let server = ControlServer::bind_with_state(&socket, state)
        .await
        .expect("bind the control socket");
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let serving = tokio::spawn(async move {
        server
            .serve(
                ConnectionTasks::new(
                    "control_connections",
                    &tokio_util::sync::CancellationToken::new(),
                ),
                async move {
                    let _ = stopped.await;
                },
            )
            .await;
    });

    let stream = tokio::net::UnixStream::connect(&socket)
        .await
        .expect("connect to the control socket");
    let mut client = tokio_util::codec::Framed::new(stream, tokio_util::codec::LinesCodec::new());
    let mut ask = async |method: &str, params: serde_json::Value| -> serde_json::Value {
        let request = protocol::Request::new("reseed", method, params).expect("valid request");
        client
            .send(serde_json::to_string(&request).expect("serialize request"))
            .await
            .expect("send the request");
        let line = client
            .next()
            .await
            .expect("a response line")
            .expect("response framing");
        serde_json::from_str::<protocol::Response>(&line)
            .expect("parse the response")
            .into_result()
            .expect("the request succeeds")
    };

    let listed = ask(method::SESSION_LIST, serde_json::json!({})).await;
    let entry = listed
        .as_array()
        .expect("a session array")
        .iter()
        .find(|session| session["id"] == created.id.0.as_str())
        .expect("the session is listed");
    assert_eq!(entry["activity"], "blocked");
    assert_eq!(
        entry["blocked_kind"], "permission",
        "session.list carries the kind on the wire"
    );
    let inspected = ask(method::SESSION_INSPECT, serde_json::json!(created.id.0)).await;
    assert_eq!(inspected["blocked_kind"], "permission");

    command(&fixture, b'i');
    fixture.wait_blocked_kind(&created.id, None).await;
    let listed = ask(method::SESSION_LIST, serde_json::json!({})).await;
    let entry = listed
        .as_array()
        .expect("a session array")
        .iter()
        .find(|session| session["id"] == created.id.0.as_str())
        .expect("the session is listed");
    assert!(
        entry.get("blocked_kind").is_none(),
        "an idle session lists no kind: {entry}"
    );

    let _ = stop.send(());
    serving.await.expect("the control server stops");
    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

/// Waits until `session.detection` reports the frozen fallback of the idle
/// screen over the stale `blocked` record.
async fn assert_fallback_visible(fixture: &Fixture, id: &SessionId) {
    let fallback = wait_until("the fallback in session.detection", || async {
        fixture
            .registry
            .detection(id)
            .await
            .ok()?
            .status
            .and_then(|status| status.fallback)
    })
    .await;
    assert_eq!(fallback.record_state, "blocked");
    assert_eq!(fallback.rule_id, "live_prompt_box");
    assert_eq!(fallback.screen_state, AgentActivity::Idle);
    assert!(
        fallback.record_age_ms >= STALE_AFTER_MS,
        "the frozen record age passed the window: {}",
        fallback.record_age_ms
    );
}

/// Waits for the `agent_state` event of the fallback idle.
async fn fallback_event(
    events: &mut tokio::sync::broadcast::Receiver<Arc<protocol::Event>>,
) -> serde_json::Value {
    wait_until("the fallback agent_state event", || {
        let states = agent_states(events);
        async move {
            states.into_iter().find(|event| {
                event.payload()["activity"] == "idle" && event.payload().get("fallback").is_some()
            })
        }
    })
    .await
    .payload()
    .clone()
}

/// Checks the frozen fallback of a fallback `agent_state` payload.
fn assert_frozen_fallback(payload: &serde_json::Value) {
    assert_eq!(payload["source"], "screen");
    assert_eq!(payload["fallback"]["record_state"], "blocked");
    assert_eq!(payload["fallback"]["rule_id"], "live_prompt_box");
    assert_eq!(payload["fallback"]["screen_state"], "idle");
    assert!(
        payload["fallback"]["record_age_ms"].as_u64().unwrap_or(0) >= STALE_AFTER_MS,
        "the frozen record age passed the window: {}",
        payload["fallback"]["record_age_ms"]
    );
    // The marker names rule, states and age only: no program text travels in
    // it. The `msg=` direction is covered by
    // `a_msg_carrying_record_keeps_the_generic_notification_body`.
    assert_eq!(
        payload["fallback"].as_object().map(serde_json::Map::len),
        Some(4),
        "the fallback carries exactly its four fields: {payload}"
    );
}

/// The lines the staleness fallback journaled on the gate target.
fn staleness_journal_lines(log: &str) -> Vec<&str> {
    log.lines()
        .filter(|line| line.contains("session.program_status.gate"))
        .collect()
}

/// A stale blocked record over an idle prompt box resolves to the screen:
/// the activity leaves blocked, and the fallback is journaled with the record
/// state, its age, the winning rule and the screen state, never the record's
/// text.
#[tokio::test]
async fn a_stale_blocked_record_falls_back_to_the_idle_screen() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let captured = CapturedLog::default();
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_writer(captured.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .finish(),
    )
    .expect("no other subscriber is installed in this test process");
    let fixture = Fixture::staleness(true).await;
    let created = fixture.start("fake-reply-fifo").await;
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;

    // The weak blocker keeps the screen in agreement with the blocked record,
    // so the staleness clock starts only when the prompt box returns. The
    // subscription predates the record, so the single fallback event cannot
    // be missed. The record carries a marker text, so the journal assertion
    // below means something: the text must never reach the log.
    let mut events = fixture.registry.subscribe();
    command(&fixture, b'W');
    command(&fixture, b'M');
    fixture
        .wait_activity(
            &created.id,
            (AgentActivity::Blocked, StateSource::OscProgress),
        )
        .await;
    command(&fixture, b'y');
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::Screen))
        .await;

    // The `agent_state` event for the fallback idle carries the frozen
    // fallback; an older client that ignores it still reads the activity.
    // While the fallback is on the wire, an older client still decodes
    // `session.detection`: the record is not on it.
    assert_fallback_visible(&fixture, &created.id).await;
    let during = fixture
        .registry
        .detection(&created.id)
        .await
        .expect("session.detection during the fallback");
    let wire = serde_json::to_value(&during).expect("serialize session.detection");
    serde_json::from_value::<LegacyDetection>(wire)
        .expect("an older client decodes session.detection during the fallback");
    let payload = fallback_event(&mut events).await;
    assert_frozen_fallback(&payload);

    let logged = wait_until("the staleness fallback journal", || async {
        let logged = String::from_utf8_lossy(&captured.0.lock().expect("log buffer")).into_owned();
        let began = |line: &str| {
            line.contains("held program-status record is stale")
                && line.contains("session.program_status.gate")
        };
        staleness_journal_lines(&logged)
            .iter()
            .any(|line| began(line))
            .then_some(logged)
    })
    .await;
    let lines = staleness_journal_lines(&logged);
    let began = lines
        .iter()
        .find(|line| line.contains("held program-status record is stale"))
        .expect("the fallback start is journaled");
    for expected in [
        "record_state=\"blocked\"",
        "rule_id=\"live_prompt_box\"",
        "screen_state=\"idle\"",
        "record_age_ms=",
    ] {
        assert!(began.contains(expected), "{expected}: {began}");
    }
    assert!(
        !began.contains("SECRET-PROMPT-TEXT"),
        "no program text reaches the log: {began}"
    );

    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

/// A stale working record over the weak blocker raises a generic blocked
/// attention, the way any kind-less screen blocked does.
#[tokio::test]
async fn a_stale_working_record_falls_back_to_a_weak_screen_blocker() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let fixture = Fixture::staleness(true).await;
    let attention = Attention::start(&fixture);
    let created = fixture.start("fake-reply-fifo").await;
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;

    command(&fixture, b'g');
    fixture
        .wait_activity(
            &created.id,
            (AgentActivity::Working, StateSource::OscProgress),
        )
        .await;
    command(&fixture, b'W');
    fixture
        .wait_activity(&created.id, (AgentActivity::Blocked, StateSource::Screen))
        .await;

    let record = attention.first_record(&created.id).await;
    assert_eq!(record.kind, NotificationKind::AgentBlocked);
    assert_eq!(
        record.metadata.get("reason").map(String::as_str),
        Some("blocked")
    );

    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
    attention.end().await;
}

/// Iterations of the stand-in agent's output loop that must pass while a
/// scenario watches the activity; the loop writes every 40 ms, so the count
/// spans several debounce caps without any wait on the clock.
const HOLD_ITERATIONS: u32 = 60;

/// Waits until the stand-in agent's output loop has written `HOLD_ITERATIONS`
/// more times than `floor` and returns the count.
async fn wait_for_hold_iterations(fixture: &Fixture, floor: u32) -> u32 {
    wait_until("the output loop to write again", || async {
        read_trimmed(&fixture.scratch_file("hold.count"))
            .and_then(|count| count.parse::<u32>().ok())
            .filter(|count| *count >= floor + HOLD_ITERATIONS)
    })
    .await
}

/// The iteration count of the output loop so far.
fn hold_iterations(fixture: &Fixture) -> u32 {
    read_trimmed(&fixture.scratch_file("hold.count"))
        .and_then(|count| count.parse().ok())
        .unwrap_or(0)
}

/// A visible blocking dialog stays blocked while the agent keeps writing bytes
/// that change no screen text: cursor moves and a redraw of the same frame. No
/// process-sourced working edge follows the first `blocked` and the attention
/// record stays raised exactly once.
async fn assert_dialog_holds_under_screen_neutral_output(dialog_command: u8) {
    let fixture = Fixture::new(false).await;
    let attention = Attention::start(&fixture);
    let created = fixture.start("fake-plain-fifo").await;
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::Screen))
        .await;

    command(&fixture, dialog_command);
    command(&fixture, b'h');
    fixture
        .wait_activity(&created.id, (AgentActivity::Blocked, StateSource::Screen))
        .await;
    // The dialog's own draw may reach the detector in pieces, which reads as
    // output before the dialog is complete; only the edges after it count.
    let mut events = fixture.registry.subscribe();
    let record = attention.first_record(&created.id).await;
    assert_eq!(record.kind, NotificationKind::AgentBlocked);

    let floor = hold_iterations(&fixture);
    wait_for_hold_iterations(&fixture, floor).await;
    assert_eq!(
        fixture.activity(&created.id).await,
        Some((AgentActivity::Blocked, StateSource::Screen)),
        "the dialog still reads blocked while the output loop runs"
    );
    assert_eq!(
        fixture.blocked_kind(&created.id).await,
        None,
        "a dialog only the screen saw names no kind"
    );
    let states: Vec<_> = agent_states(&mut events)
        .iter()
        .map(|event| event.payload().to_string())
        .collect();
    assert!(
        states
            .iter()
            .all(|payload| !payload.contains("\"source\":\"process\"")),
        "screen-neutral output is no working evidence under a visible dialog: {states:?}"
    );
    let records = attention.records(&created.id);
    assert_eq!(records.len(), 1, "the dialog raises one attention record");
    assert_eq!(records[0].status, NotificationStatus::Unread);

    command(&fixture, b'H');
    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
    attention.end().await;
}

/// The folder trust dialog under a cursor-and-redraw output loop reads blocked.
#[tokio::test]
async fn a_dialog_under_screen_neutral_output_reads_blocked() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    assert_dialog_holds_under_screen_neutral_output(b'k').await;
}

/// A spinner whose glyph changes outside the dialog does not change the
/// reading: the dialog outranks it, with and without screen-neutral output.
#[tokio::test]
async fn a_dialog_under_a_changing_spinner_reads_blocked() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    assert_dialog_holds_under_screen_neutral_output(b'j').await;
}

/// Once the dialog is gone, output that changes no screen text is process
/// activity again: the session reads working and no blocked follows.
#[tokio::test]
async fn a_dismissed_dialog_under_output_reads_working() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let fixture = Fixture::new(false).await;
    let created = fixture.start("fake-plain-fifo").await;
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::Screen))
        .await;
    command(&fixture, b'k');
    fixture
        .wait_activity(&created.id, (AgentActivity::Blocked, StateSource::Screen))
        .await;

    let mut events = fixture.registry.subscribe();
    command(&fixture, b'e');
    command(&fixture, b'h');
    wait_until("a process working edge", || {
        let seen = saw_process_working(&mut events);
        async move { seen.then_some(()) }
    })
    .await;
    let floor = hold_iterations(&fixture);
    wait_for_hold_iterations(&fixture, floor).await;
    assert_eq!(
        fixture.activity(&created.id).await,
        Some((AgentActivity::Working, StateSource::Process)),
        "an empty screen under output reads working"
    );

    command(&fixture, b'H');
    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

/// Text a transcript can leave behind (no dialog frame, only the weak blocker
/// rule) keeps the byte fallback: output over it reads working.
#[tokio::test]
async fn a_weak_blocker_under_output_still_reads_working() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let fixture = Fixture::new(false).await;
    let created = fixture.start("fake-plain-fifo").await;
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::Screen))
        .await;
    let mut events = fixture.registry.subscribe();

    command(&fixture, b'W');
    command(&fixture, b'h');
    wait_until("a process working edge", || {
        let seen = saw_process_working(&mut events);
        async move { seen.then_some(()) }
    })
    .await;
    let floor = hold_iterations(&fixture);
    wait_for_hold_iterations(&fixture, floor).await;
    assert_eq!(
        fixture.activity(&created.id).await,
        Some((AgentActivity::Working, StateSource::Process)),
        "a weak blocker under output reads working"
    );

    command(&fixture, b'H');
    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

/// A title blocker that outranks a screen dialog (the Codex shape: "Action
/// Required" over its approval prompt) does not let screen-neutral output turn
/// the session into working: the title winner is the held reading while the
/// screen still names a dialog.
#[tokio::test]
async fn a_title_blocker_over_a_screen_dialog_holds_blocked_under_output() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let fixture = Fixture::new(false).await;
    let created = fixture.start("fake-plain-fifo").await;
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::Screen))
        .await;
    command(&fixture, b'k');
    fixture
        .wait_activity(&created.id, (AgentActivity::Blocked, StateSource::Screen))
        .await;
    command(&fixture, b'T');
    command(&fixture, b'h');
    fixture
        .wait_activity(&created.id, (AgentActivity::Blocked, StateSource::OscTitle))
        .await;

    let mut events = fixture.registry.subscribe();
    let floor = hold_iterations(&fixture);
    wait_for_hold_iterations(&fixture, floor).await;
    assert_eq!(
        fixture.activity(&created.id).await,
        Some((AgentActivity::Blocked, StateSource::OscTitle)),
        "the title winner holds while the screen still names the dialog"
    );
    let states = agent_states(&mut events);
    assert!(
        states
            .iter()
            .all(|event| event.payload()["activity"] != "working"),
        "no working edge under the title blocker over a dialog: {states:?}"
    );

    command(&fixture, b'H');
    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

/// A title blocker with no dialog on the screen is no screen evidence: output
/// that changes no screen text keeps the byte fallback and reads working.
#[tokio::test]
async fn a_title_blocker_without_a_screen_dialog_under_output_reads_working() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let fixture = Fixture::new(false).await;
    let created = fixture.start("fake-plain-fifo").await;
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::Screen))
        .await;
    let mut events = fixture.registry.subscribe();

    command(&fixture, b'T');
    command(&fixture, b'h');
    wait_until("a process working edge", || {
        let seen = saw_process_working(&mut events);
        async move { seen.then_some(()) }
    })
    .await;
    let floor = hold_iterations(&fixture);
    wait_for_hold_iterations(&fixture, floor).await;
    assert_eq!(
        fixture.activity(&created.id).await,
        Some((AgentActivity::Working, StateSource::Process)),
        "a title blocker alone under output reads working"
    );

    command(&fixture, b'H');
    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

/// A stale idle record over the spinner follows the screen into working.
#[tokio::test]
async fn a_stale_idle_record_falls_back_to_the_working_screen() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let fixture = Fixture::staleness(true).await;
    let created = fixture.start("fake-reply-fifo").await;
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;

    command(&fixture, b'i');
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;
    command(&fixture, b'S');
    fixture
        .wait_activity(&created.id, (AgentActivity::Working, StateSource::Screen))
        .await;

    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

/// A fresh record after the fallback takes over at once.
#[tokio::test]
async fn a_fresh_record_after_the_fallback_takes_over_at_once() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let fixture = Fixture::staleness(true).await;
    let created = fixture.start("fake-reply-fifo").await;
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;

    command(&fixture, b'W');
    command(&fixture, b'b');
    fixture
        .wait_activity(
            &created.id,
            (AgentActivity::Blocked, StateSource::OscProgress),
        )
        .await;
    command(&fixture, b'y');
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::Screen))
        .await;
    let mut events = fixture.registry.subscribe();
    command(&fixture, b'g');
    fixture
        .wait_activity(
            &created.id,
            (AgentActivity::Working, StateSource::OscProgress),
        )
        .await;

    // The fresh record ends the fallback on the wire too: its `agent_state`
    // event carries no marker, and neither does `session.detection`. An
    // older client still decodes the detection: the record is not on it.
    let payload = wait_until("the fresh agent_state event", || {
        let states = agent_states(&mut events);
        async move {
            states
                .into_iter()
                .find(|event| {
                    event.payload()["activity"] == "working"
                        && event.payload()["source"] == "osc_progress"
                })
                .map(|event| event.payload().clone())
        }
    })
    .await;
    assert_eq!(payload.get("fallback"), None);
    let detection = fixture
        .registry
        .detection(&created.id)
        .await
        .expect("session.detection")
        .status
        .expect("detection status");
    assert_eq!(detection.fallback, None);
    let detection = fixture
        .registry
        .detection(&created.id)
        .await
        .expect("session.detection");
    let wire = serde_json::to_value(detection).expect("serialize session.detection");
    serde_json::from_value::<LegacyDetection>(wire)
        .expect("an older client decodes session.detection");

    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

/// The session boundary propagates the fallback end: a root `clear` after the
/// fallback keeps the session reachable, and the detector task publishes the
/// next fresh record it sees instead of dying on its own refresh.
#[tokio::test]
async fn a_cleared_record_before_the_refresh_keeps_the_detector_task_alive() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let fixture = Fixture::staleness(true).await;
    let created = fixture.start("fake-reply-fifo").await;
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;

    command(&fixture, b'W');
    command(&fixture, b'b');
    fixture
        .wait_activity(
            &created.id,
            (AgentActivity::Blocked, StateSource::OscProgress),
        )
        .await;
    command(&fixture, b'y');
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::Screen))
        .await;
    assert_fallback_visible(&fixture, &created.id).await;

    // The fallback is on the wire; the root `clear` and the fresh record
    // below must not die on the detector task's own refresh. The `clear`
    // ends the fallback but the re-recorded idle stays visible, so its
    // 800ms refresh must fire between the `clear` and the fresh record. A
    // restatement without a waiter is silent since #8b73d6920, so a
    // background `input` wait holds one: while it waits, the refresh
    // restatement arrives as an observable `agent_state` event (no sleep).
    // The background wait itself can never succeed (idle needs a working
    // first); it is only the waiter holder and is aborted afterwards.
    // Without the `clear` ending the fallback, the restatement below still
    // arrives but carries the marked record, so this pins the fallback end
    // rather than a task panic.
    let mut events = fixture.registry.subscribe();
    command(&fixture, b'C');
    let waiter = tokio::spawn({
        let registry = fixture.registry.clone();
        let id = created.id.clone();
        async move {
            registry
                .input(SessionInputParams {
                    session_id: id,
                    text: String::new(),
                    wait: Some(SessionInputWait {
                        until: Some(vec![AgentActivity::Idle]),
                        timeout_ms: Some(WAIT_MS),
                        allow_prompt_accepted: None,
                    }),
                })
                .await
        }
    });
    // The first restatement after the `clear` is the 800ms refresh (the
    // `clear` re-recorded the publish clock): it must carry no fallback.
    let restated = wait_until("the visible refresh to restate the cleared idle", || {
        let states = agent_states(&mut events);
        async move {
            states.into_iter().find(|event| {
                let payload = event.payload();
                payload["activity"] == "idle" && payload["source"] == "screen"
            })
        }
    })
    .await;
    assert_eq!(
        restated.payload().get("fallback"),
        None,
        "the refresh after the fallback end carries no fallback"
    );
    waiter.abort();
    command(&fixture, b'g');
    fixture
        .wait_activity(
            &created.id,
            (AgentActivity::Working, StateSource::OscProgress),
        )
        .await;

    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

/// The `msg=` of a held record never reaches the notification body: the
/// attention carries the same generic permission body as a plain `b` record,
/// and the marker text appears nowhere.
#[tokio::test]
async fn a_msg_carrying_record_keeps_the_generic_notification_body() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let fixture = Fixture::new(true).await;
    let attention = Attention::start(&fixture);
    let created = fixture.start("fake-reply-fifo").await;
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;

    command(&fixture, b'M');
    fixture
        .wait_activity(
            &created.id,
            (AgentActivity::Blocked, StateSource::OscProgress),
        )
        .await;
    fixture
        .wait_blocked_kind(&created.id, Some(BlockedKind::Permission))
        .await;
    let marked = attention.first_record(&created.id).await;
    assert_eq!(marked.kind, NotificationKind::ApprovalRequired);
    assert_eq!(
        marked.metadata.get("reason").map(String::as_str),
        Some("permission")
    );

    command(&fixture, b'd');
    fixture
        .wait_activity(&created.id, (AgentActivity::Idle, StateSource::OscProgress))
        .await;

    command(&fixture, b'b');
    fixture
        .wait_activity(
            &created.id,
            (AgentActivity::Blocked, StateSource::OscProgress),
        )
        .await;
    let plain = wait_until("the second attention record", || async {
        let records = attention.records(&created.id);
        (records.len() >= 2).then(|| records.into_iter().nth(1).expect("two records"))
    })
    .await;
    assert_eq!(marked.body, plain.body, "the body ignores msg=");
    assert_eq!(marked.title, plain.title);
    for text in [&marked.body, &marked.title] {
        assert!(
            !text.contains("SECRET-PROMPT-TEXT"),
            "no program text reaches the attention: {text}"
        );
    }

    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
    attention.end().await;
}
