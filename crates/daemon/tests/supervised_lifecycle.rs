//! Durable worker lifecycle against the real native supervisor of the target.
//!
//! Linux drives the systemd user manager (transient worker units, the
//! namespaced daemon unit); these tests are ignored unless
//! `POHUNEK_SYSTEMD_E2E=1` opts into the real manager. macOS drives launchd's
//! `gui/<uid>` domain; there they run in the ordinary `cargo test` and fail,
//! never skip, when the domain is missing.
//!
//! Every test owns an isolated installation (see `supervised/mod.rs`). The
//! daemon runs as its native login job through the platform
//! `DaemonSupervisor`, so graceful restarts and `SIGKILL` go through the real
//! manager's restart policy. Only the Linux manager-outage scenario runs the
//! daemon as a direct child, because it must point the daemon's D-Bus
//! connection at a relay, and a native job definition cannot carry that
//! variable.
//!
//! Upgrading with live workers is covered with the `pohunek service` engine in
//! `crates/cli/tests/service_upgrade.rs`.

#![cfg(any(target_os = "linux", target_os = "macos"))]

// Rust guideline compliant 2026-10-12

mod supervised;

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use nix::sys::signal::Signal;
use pohunek_client::ClientError;
use pohunek_daemon::store::{Custody, MoveOutcome, MoveRecord, MoveRequester, MoveRole, Store};
use pohunek_platform::process::ProcessIdentity;
#[cfg(target_os = "linux")]
use pohunek_platform::process::{Error as ProcessError, HostInspector, ProcessInspector as _};
use pohunek_platform::supervisor::{
    JobDefinition, JobLogs, JobSpec, Namespace, RestartPolicy, Supervisor, WorkerKey,
};
use pohunek_service_config::{WaitTiming, DEFAULT_KEEPALIVE_TIMING};
use pohunek_worker_protocol::{
    ControlCode, ControlError, ControlMessage, ControlReader, ControlResponse, ControlWriter,
    ResponseKind,
};
use protocol::{
    method, CustodyState, HostRef, MoveStep, RuntimeState, SessionId, SessionInfo,
    SessionInputParams, SessionResizeParams, SessionState as ProtocolSessionState,
    SessionTurnEventKind, SessionWaitTurnParams, SessionWaitTurnReason,
};
use supervised::{
    backend, contains, counters, eventually, explained, loss_reason, read_until, runtime_state,
    signal, stays, Installation, Settings, Snapshot, WAIT,
};

/// Reason of a proven worker crash whose marker sweep completed.
const RUNTIME_LOST: &str = "runtime_lost";

/// Reason of a record whose supervisor could not be inspected.
const SUPERVISION_UNAVAILABLE: &str = "runtime_supervision_unavailable";

/// Reason of a job, worker, or journal naming another generation or peer.
const IDENTITY_MISMATCH: &str = "runtime_identity_mismatch";

/// Reason of a worker that speaks no compatible private protocol.
const PROTOCOL_INCOMPATIBLE: &str = "worker_protocol_incompatible";

/// How long a settled state must hold to rule out a delayed restart or kill.
///
/// Longer than the fixture's restart throttle, sweep grace, and first
/// supervision retry together, so any automatic follow-up would show.
const SETTLED: Duration = Duration::from_secs(4);

/// Counter values the agent must print while the daemon is stopped, so the
/// graceful absence window provably holds output to deliver.
const ABSENT_COUNTERS: u64 = 2;

/// Four rounds cover two graceful restarts and two kills while repeating
/// every stop, remove, recovery, and final convergence assertion.
const CYCLE_ROUNDS: usize = 4;

/// Script of a stand-in job that keeps running until it is retired.
///
/// The shell stays the job's main process (`wait`), so launchd's process match
/// on the definition's executable holds for its whole life.
const RUNNING_JOB: &str = "sleep 600 & wait";

/// Script of a stand-in job that has already ended.
const ENDED_JOB: &str = "exit 3";

/// Test-only stale-job initialization bound, not the product default.
/// Three seconds leaves time to observe the ended job before retirement
/// while keeping the bound well inside the suite's wait limit.
const STALE_JOB_INITIALIZE: Duration = Duration::from_secs(3);

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1 and a systemd user manager"
)]
async fn managed_cli_lists_sessions_and_rejects_self_attach_across_daemon_restart() {
    let fixture = Installation::new(Settings::default()).await;
    let cli = pohunek_test_support::bin_exe("pohunekd").with_file_name("pohunek");
    assert!(cli.is_file(), "build the pohunek CLI at {}", cli.display());
    let script = format!(
        "cli='{}'; while IFS= read -r action; do case \"$action\" in \
         list) \"$cli\" session list --json; printf 'list-exit:%s\\n' \"$?\";; \
         attach-*) printf 'attempt:%s\\n' \"$action\"; \
         \"$cli\" attach \"$POHUNEK_SESSION_ID\" 2>&1; \
         printf '%s-exit:%s\\n' \"$action\" \"$?\";; \
         stop-after) \"$cli\" session stop \"$POHUNEK_SESSION_ID\" --json 2>&1; \
         printf 'stop-after-exit:%s\\n' \"$?\";; esac; done",
        cli.display()
    );
    let profile = format!(
        "base = \"shell\"\nprogram = \"/bin/sh\"\nargs = [\"-c\", {}]\n",
        toml::Value::String(script)
    );
    let profile_path = fixture
        .paths
        .config_dir
        .join("agents")
        .join(format!("{}.toml", supervised::AGENT));
    std::fs::write(&profile_path, profile).expect("write managed CLI agent profile");
    std::fs::set_permissions(&profile_path, std::fs::Permissions::from_mode(0o600))
        .expect("keep managed CLI agent profile private");

    fixture.start_daemon().await;
    let session = fixture.new_session("managed-cli").await.id.0;
    let before = fixture.snapshot(&session).await;

    let mut attach = fixture.attach(&session).await;
    let mut client = fixture.client().await;
    client
        .call::<method::SessionInput>(SessionInputParams {
            session_id: SessionId(session.clone()),
            text: "list".to_owned(),
            wait: None,
        })
        .await
        .expect("request session list inside managed PTY");
    let listing = read_until(&mut attach, "successful managed session list", |bytes| {
        contains(bytes, b"list-exit:0")
    })
    .await;
    assert!(
        contains(&listing, session.as_bytes()),
        "CLI listed its session"
    );

    for (restart, action) in [(false, "attach-before"), (true, "attach-after")] {
        if restart {
            fixture.restart_daemon().await;
            fixture.assert_same_runtime(&before).await;
            client = fixture.client().await;
            attach = fixture.attach(&session).await;
        }
        client
            .call::<method::SessionInput>(SessionInputParams {
                session_id: SessionId(session.clone()),
                text: action.to_owned(),
                wait: None,
            })
            .await
            .expect("request self-attach inside managed PTY");
        let exit_marker = format!("{action}-exit:1");
        let output = read_until(&mut attach, "rejected managed self-attach", |bytes| {
            contains(bytes, exit_marker.as_bytes())
        })
        .await;
        let attempt_marker = format!("attempt:{action}");
        let attempt = output
            .windows(attempt_marker.len())
            .position(|window| window == attempt_marker.as_bytes())
            .expect("CLI attempt marker");
        assert!(
            contains(&output[attempt..], b"refusing to attach to session"),
            "CLI must report the daemon's self-feedback rejection"
        );
    }
    client
        .call::<method::SessionInput>(SessionInputParams {
            session_id: SessionId(session.clone()),
            text: "stop-after".to_owned(),
            wait: None,
        })
        .await
        .expect("request self-target stop inside managed PTY");
    let output = read_until(
        &mut attach,
        "denied self-target stop after restart",
        |bytes| contains(bytes, b"stop-after-exit:1"),
    )
    .await;
    assert!(
        contains(&output, b"plugin_self_target_denied"),
        "CLI must surface the self-target mutation denial"
    );
    fixture.assert_same_runtime(&before).await;
    drop(attach);
    client
        .call::<method::SessionRemove>(SessionId(session).into())
        .await
        .expect("retire managed CLI session");
}

/// Value that stands in for a secret a hand-edited `service.toml` holds under
/// a key this version does not know.
const UNKNOWN_KEY_SECRET: &str = "PH-DAEMON-E2E-sentinel-0c5d-7e13";

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1 and a systemd user manager"
)]
async fn the_daemon_starts_on_a_newer_minor_file_and_warns_per_key() {
    let fixture = Installation::new(Settings::default()).await;
    let text = std::fs::read_to_string(&fixture.config_path).expect("read service.toml");
    let text = text.replacen(
        "[limits]\n",
        &format!("[limits]\nfuture_limit = \"{UNKNOWN_KEY_SECRET}\"\n"),
        1,
    );
    // Writing in place keeps the owner-private mode of the existing file.
    std::fs::write(
        &fixture.config_path,
        format!("{text}\n[future]\nname = \"{UNKNOWN_KEY_SECRET}\"\n"),
    )
    .expect("write service.toml");

    fixture.start_daemon().await;
    fixture.client().await;

    let mut logged = String::new();
    for entry in std::fs::read_dir(&fixture.paths.log_dir).expect("daemon log directory") {
        let path = entry.expect("log entry").path();
        if path.is_file() {
            logged.push_str(&String::from_utf8_lossy(
                &std::fs::read(&path).expect("read log"),
            ));
        }
    }
    assert_eq!(
        logged.matches("service_config.unknown_key").count(),
        3,
        "{logged}"
    );
    assert!(logged.contains("limits.future_limit"), "{logged}");
    assert!(logged.contains("\"key.path\":\"future.name\""), "{logged}");
    assert!(!logged.contains(UNKNOWN_KEY_SECRET), "{logged}");
}

/// The daemon log of `fixture` as one text.
fn daemon_log(fixture: &Installation) -> String {
    let mut logged = String::new();
    for entry in std::fs::read_dir(&fixture.paths.log_dir).expect("daemon log directory") {
        let path = entry.expect("log entry").path();
        if path.is_file() {
            logged.push_str(&String::from_utf8_lossy(
                &std::fs::read(&path).expect("read log"),
            ));
        }
    }
    logged
}

/// Creates the configured session temporary root `name` below the fixture with
/// mode 0700, as the installer does for the default root; the daemon never
/// creates it.
fn private_tmp_root(fixture: &Installation, name: &str) -> PathBuf {
    let root = fixture.root.join(name);
    std::fs::create_dir(&root).expect("create the configured session temporary root");
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))
        .expect("make the configured root private");
    root
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1 and a systemd user manager"
)]
async fn a_launch_under_a_configured_session_tmp_root_gets_its_tmpdir_below_it() {
    let mut fixture = Installation::new(Settings::default()).await;
    let root = private_tmp_root(&fixture, "session-scratch");
    fixture.rewrite_config(|spec| spec.session_tmp_root = root.clone());
    fixture.start_daemon().await;

    let session = fixture.new_session("tmp-root").await.id;

    // `<root>/<store key>/<session id>`: one store key directory below the root.
    let keys: Vec<PathBuf> = std::fs::read_dir(&root)
        .expect("list the configured root")
        .map(|entry| entry.expect("root entry").path())
        .collect();
    assert_eq!(keys.len(), 1, "one store key directory: {keys:?}");
    assert!(
        keys[0].join(&session.0).is_dir(),
        "the session directory is below the configured root: {keys:?}"
    );
    assert_eq!(
        std::fs::read_dir(fixture.paths.cache_dir.join("session-tmp"))
            .expect("list the default root")
            .count(),
        0,
        "nothing is created at the default location"
    );
    assert!(
        !daemon_log(&fixture).contains("session.tmp_root_unusable"),
        "a usable root logs no warning"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1 and a systemd user manager"
)]
async fn a_missing_configured_session_tmp_root_fails_the_launch_and_the_daemon_keeps_serving() {
    let mut fixture = Installation::new(Settings::default()).await;
    let root = fixture.root.join("not-mounted");
    fixture.rewrite_config(|spec| spec.session_tmp_root = root.clone());
    fixture.start_daemon().await;

    let result = fixture
        .client()
        .await
        .call::<method::SessionNew>(fixture.new_params("tmp-root-missing"))
        .await;
    match result {
        Err(ClientError::Protocol(error)) => {
            assert_eq!(error.code, "session_tmpdir_failed", "{error:?}");
            assert!(
                error.msg.contains(&root.display().to_string()),
                "the error names the configured root: {error:?}"
            );
        }
        other => panic!("expected session_tmpdir_failed, got {other:?}"),
    }
    assert!(
        std::fs::symlink_metadata(&root).is_err(),
        "the daemon never creates the configured root"
    );
    assert!(
        fixture.sessions().await.is_empty(),
        "the refused session is not listed"
    );
    let logged = daemon_log(&fixture);
    assert!(logged.contains("session.tmp_root_unusable"), "{logged}");
    assert!(
        logged.contains(&root.display().to_string()),
        "the warning names the configured root: {logged}"
    );
}

/// Column counts of the resizes each session gets before the first restart.
const RESIZES_BEFORE_RESTART_COLS: [u16; 2] = [90, 91];

/// launchd keeps no verdict of its own; the exit watch armed when the
/// runtime became live records the kernel's wait status.
#[cfg(target_os = "macos")]
async fn assert_killed_by_sigkill(fixture: &Installation, session: &str) {
    let exit = fixture
        .inspect(session)
        .await
        .runtime
        .and_then(|runtime| runtime.exit)
        .expect("a watched worker's end is recorded");
    assert_eq!(
        (exit.cause.as_str(), exit.signal, exit.code),
        ("signal", Some(Signal::SIGKILL as i32), None)
    );
}

/// No watch was armed while the daemon was down, so the loss commits without
/// an exit.
#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_that_died_while_the_daemon_was_down_has_no_exit_evidence() {
    let fixture = Installation::new(Settings::default()).await;
    fixture.start_daemon().await;
    let session = fixture.new_session("died-while-down").await.id.0;
    let before = fixture.snapshot(&session).await;

    fixture.stop_daemon().await;
    signal(before.worker.pid, Signal::SIGKILL);
    fixture.start_daemon().await;

    fixture
        .wait_reason(&session, RuntimeState::Lost, RUNTIME_LOST)
        .await;
    let runtime = fixture
        .inspect(&session)
        .await
        .runtime
        .expect("the lost session keeps its runtime");
    assert_eq!(runtime.exit, None, "nothing watched the worker's end");
}

/// #2440: the first request a restarted real daemon serves already sees
/// every kept session. The daemon serves requests only after startup
/// reconciliation loads and reconciles the durable state, so a reconnect
/// probe can never observe a transiently empty registry: `session_not_found`
/// after a restart is permanent.
///
/// The test restarts the real daemon through the native manager without a
/// `session.list` readiness poll: `restart_daemon_unready` waits only for
/// the new job process and the previous process's exit, then a connect
/// poll retries only connect errors until the first connection succeeds. The two `session.inspect`s are the
/// first requests the new daemon serves. One session is a plain shell, the
/// other a seeded resumable record with a resume binding; both keep their
/// ids and post-reconcile states.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1 and a systemd user manager"
)]
async fn the_first_inspect_after_a_restart_finds_every_kept_session() {
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    async fn inspect(
        reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>,
        writer: &mut tokio::net::unix::OwnedWriteHalf,
        session_id: &str,
    ) -> SessionInfo {
        let request = protocol::Request::new(
            "restart-first-inspect",
            protocol::method::SESSION_INSPECT,
            serde_json::to_value(protocol::SessionId(session_id.to_owned())).expect("session id"),
        )
        .expect("inspect request");
        let line = serde_json::to_string(&request).expect("serialize request");
        writer
            .write_all(line.as_bytes())
            .await
            .expect("send inspect");
        writer.write_all(b"\n").await.expect("send inspect");
        let mut reply = String::new();
        reader.read_line(&mut reply).await.expect("read inspect");
        let response: protocol::Response =
            serde_json::from_str(reply.trim_end()).expect("parse inspect");
        serde_json::from_value(
            response
                .into_result()
                .unwrap_or_else(|error| panic!("first connection inspects {session_id}: {error}")),
        )
        .expect("the restarted daemon inspects the kept session")
    }

    let fixture = Installation::new(Settings::default()).await;
    fixture.start_daemon().await;
    let shell = fixture
        .new_session("restart-first-inspect-shell")
        .await
        .id
        .0;
    // A seeded resumable record, next to the plain shell session: it
    // carries a resume binding, so startup reconciliation takes the
    // binding-merge path for it. The store write lands directly; the
    // daemon never created this record. The runtime stays `Live`: a
    // `Lost` record with no worker is swept as unrecoverable, while a
    // live one reconciles into `Lost` and keeps its id.
    fixture.install_claude_package().await;
    let resumable = "restart-first-inspect-resumable";
    fixture.seed_record(
        resumable,
        pohunek_daemon::store::RuntimeRecord {
            state: RuntimeState::Live,
            worker_id: None,
            worker_instance_id: None,
            service_id: None,
            generation: None,
            executable: None,
            reason: None,
        },
    );
    stop_session(&fixture, &shell).await;
    // `restart_daemon_unready` replaces the job and waits for the new
    // job process and the previous process's exit, but serves no
    // request: the connect poll below retries only connect errors
    // through the harness wait helper, so the two inspects are the
    // first requests the new daemon serves.
    fixture.restart_daemon_unready().await;
    let stream = eventually("the restarted daemon to accept a connection", || async {
        match tokio::net::UnixStream::connect(&fixture.paths.socket).await {
            Ok(stream) => Some(stream),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                // The replacement job exists but has not bound its
                // socket yet; only connect errors retry.
                None
            }
            Err(error) => panic!("connect to the restarted daemon: {error}"),
        }
    })
    .await;
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    for id in [&shell, resumable] {
        let inspected = inspect(&mut reader, &mut writer, id).await;
        assert_eq!(&inspected.id.0, id, "the kept session keeps its id");
        assert!(
            !matches!(inspected.state, ProtocolSessionState::Starting),
            "the first connection after the restart serves the reconciled record: {inspected:?}"
        );
    }
    drop(reader);
    drop(writer);
    assert_eq!(
        fixture.inspect(&shell).await.state,
        ProtocolSessionState::Stopped,
        "the stopped shell keeps its terminal state"
    );
    assert_eq!(
        fixture.inspect(resumable).await.id.0,
        resumable,
        "the lost resumable record reconciles and keeps its id"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1 and a systemd user manager"
)]
async fn two_workers_survive_graceful_restart_and_sigkill() {
    let fixture = Installation::new(Settings::default()).await;
    let first_daemon = fixture.start_daemon().await;
    let sessions = [
        fixture.new_session("restart-a").await.id.0,
        fixture.new_session("restart-b").await.id.0,
    ];
    let mut before = Vec::new();
    for session in &sessions {
        before.push(fixture.snapshot(session).await);
    }
    let jobs = sorted_ids(&before);
    assert_eq!(fixture.job_ids().await, jobs, "one job per session");

    // Each worker records the highest resize sequence it accepted from this
    // daemon; the resizes after the restarts must not be ordered against it.
    let mut resizer = fixture.client().await;
    for session in &sessions {
        for cols in RESIZES_BEFORE_RESTART_COLS {
            resizer
                .call::<method::SessionResize>(SessionResizeParams {
                    session_id: SessionId(session.clone()),
                    cols,
                    rows: 30,
                    attach: None,
                })
                .await
                .expect("resize before the first restart");
        }
    }
    drop(resizer);

    let restarted = fixture.restart_daemon().await;
    assert_ne!(restarted, first_daemon);
    for snapshot in &before {
        fixture.assert_same_runtime(snapshot).await;
    }

    // A graceful stop through the manager, held until the agent has produced
    // output: a `replace` restart can be shorter than one counter interval,
    // which would leave nothing to deliver.
    let watched = &sessions[0];
    let at_stop = fixture.counter(watched);
    fixture.stop_daemon().await;
    eventually("output while the daemon is stopped", || async {
        (fixture.counter(watched) >= at_stop + ABSENT_COUNTERS).then_some(())
    })
    .await;
    let stopped_until = fixture.counter(watched);
    let started = fixture.start_daemon().await;
    assert_ne!(started, restarted);
    for snapshot in &before {
        fixture.assert_same_runtime(snapshot).await;
    }
    assert_absence_delivered(&fixture, watched, at_stop, stopped_until).await;

    let at_kill = fixture.counter(watched);
    let (killed, revived) = fixture.kill_daemon().await;
    let at_ready = fixture.counter(watched);
    assert_eq!(killed, started);
    assert_ne!(revived, killed);
    for snapshot in &before {
        fixture.assert_same_runtime(snapshot).await;
    }
    assert_absence_delivered(&fixture, watched, at_kill, at_ready).await;

    let mut client = fixture.client().await;
    for (index, session) in sessions.iter().enumerate() {
        let cols = 100 + u16::try_from(index).expect("small index");
        client
            .call::<method::SessionResize>(SessionResizeParams {
                session_id: SessionId(session.clone()),
                cols,
                rows: 30,
                attach: None,
            })
            .await
            .expect("resize after the daemon returned");
        let text = format!("after-sigkill-{index}");
        let mut attach = fixture.attach(session).await;
        client
            .call::<method::SessionInput>(SessionInputParams {
                session_id: SessionId(session.clone()),
                text: text.clone(),
                wait: None,
            })
            .await
            .expect("input after the daemon returned");
        let marker = format!("input:{text}");
        read_until(&mut attach, &marker, |bytes| {
            contains(bytes, marker.as_bytes())
        })
        .await;
        let info = fixture.inspect(session).await;
        assert_eq!((info.cols, info.rows), (cols, 30));
    }
    for snapshot in &before {
        fixture.assert_same_runtime(snapshot).await;
    }
    assert_eq!(fixture.job_ids().await, jobs, "no duplicate generation");
}

/// `[waits]` written for the turn-wait scenario: the smallest accepted default
/// keeps the scenario short, and both values are far below the built-in
/// 5 min and 30 min, so only a daemon that applied the file passes.
const CONFIGURED_WAITS: WaitTiming = WaitTiming {
    turn_default: Duration::from_secs(5),
    turn_max: Duration::from_mins(1),
    keepalive: DEFAULT_KEEPALIVE_TIMING,
};

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1 and a systemd user manager"
)]
async fn service_config_waits_bound_the_daemon_turn_wait() {
    let mut fixture = Installation::new(Settings::default()).await;
    fixture.rewrite_config(|spec| spec.wait_timing = CONFIGURED_WAITS);
    fixture.start_daemon().await;
    let session = fixture.new_session("turn-wait").await.id;
    let wait = |timeout_ms: Option<u32>| {
        SessionWaitTurnParams::new(
            vec![session.clone()],
            vec![SessionTurnEventKind::Exited],
            None,
            timeout_ms,
        )
        .expect("valid turn wait")
    };
    let ceiling = u32::try_from(CONFIGURED_WAITS.turn_max.as_millis()).expect("ceiling fits");

    // One millisecond above the configured ceiling is refused, never clamped;
    // the built-in 30 min ceiling would have accepted and parked it.
    let above = tokio::time::timeout(
        WAIT,
        fixture
            .client()
            .await
            .session_wait_turn(wait(Some(ceiling + 1))),
    )
    .await
    .expect("a wait above the configured ceiling is refused at once");
    match above {
        Err(ClientError::Protocol(error)) => {
            assert_eq!(error.code, "session_wait_limit_exceeded", "{error:?}");
        }
        other => panic!("expected session_wait_limit_exceeded, got {other:?}"),
    }

    // An omitted timeout takes the configured default. The live session never
    // exits here, so the wait can only end by timing out; the built-in 5 min
    // default would outlast the fixture deadline.
    let started = Instant::now();
    let defaulted =
        tokio::time::timeout(WAIT, fixture.client().await.session_wait_turn(wait(None)))
            .await
            .expect("the configured default ends the wait within the fixture deadline")
            .expect("the defaulted wait succeeds");
    let elapsed = started.elapsed();
    assert_eq!(
        defaulted.reason,
        SessionWaitTurnReason::Timeout,
        "{defaulted:?}"
    );
    assert!(defaulted.event.is_none(), "{defaulted:?}");
    assert!(
        elapsed >= CONFIGURED_WAITS.turn_default,
        "the wait lasted the configured default: {elapsed:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1 and a systemd user manager"
)]
async fn crashed_worker_is_lost_swept_and_never_restarted() {
    let fixture = Installation::new(Settings::default()).await;
    fixture.start_daemon().await;
    let survivor = fixture.new_session("survivor").await.id.0;
    let crashed = fixture.new_session("crashed").await.id.0;
    let survivor_before = fixture.snapshot(&survivor).await;
    let crashed_before = fixture.snapshot(&crashed).await;
    let survivor_descendant = fixture.descendant(&survivor).await;
    let crashed_descendant = fixture.descendant(&crashed).await;

    signal(crashed_before.worker.pid, Signal::SIGKILL);
    fixture
        .wait_reason(&crashed, RuntimeState::Lost, RUNTIME_LOST)
        .await;

    #[cfg(target_os = "macos")]
    assert_killed_by_sigkill(&fixture, &crashed).await;

    // A complete sweep is what `runtime_lost` records; on Linux the unit's
    // control-group kill may have ended the descendant first.
    assert!(
        !fixture.is_running(crashed_descendant),
        "the crashed generation's hangup-ignoring descendant was reaped"
    );
    assert!(
        fixture.is_running(survivor_descendant),
        "the other generation's descendant is untouched"
    );
    fixture.assert_same_runtime(&survivor_before).await;
    assert!(fixture.job_absent(&crashed_before.service_id()).await);
    let only_survivor = vec![survivor_before.service_id().to_string()];
    stays(
        "no restart or duplicate of the crashed session",
        SETTLED,
        || async {
            fixture.job_ids().await == only_survivor
                && fixture
                    .record(&crashed)
                    .and_then(|record| record.runtime.generation)
                    .as_deref()
                    == Some(crashed_before.generation.as_str())
                && runtime_state(&fixture.inspect(&crashed).await) == Some(RuntimeState::Lost)
        },
    )
    .await;
    fixture.assert_same_runtime(&survivor_before).await;
    assert!(fixture.is_running(survivor_descendant));
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1 and a systemd user manager"
)]
#[expect(
    clippy::too_many_lines,
    reason = "the outage evidence and recovery assertions must stay in chronological order"
)]
async fn stale_refused_socket_without_job_recovers_but_silent_job_stays_conflict() {
    let fixture = Installation::new(Settings::default()).await;
    fixture.start_daemon().await;
    let lost = fixture.new_session("lost-after-manager-outage").await.id.0;
    let lost_before = fixture.snapshot(&lost).await;
    let lost_descendant = fixture.descendant(&lost).await;
    fixture.stop_daemon().await;

    // A live journal and the record's exact generation must survive the
    // outage. Give that real session a native binding so this test can prove
    // that reconciliation leaves `session.resume` usable.
    fixture.install_claude_package().await;
    let runtime = fixture.record(&lost).expect("durable session").runtime;
    fixture.seed_record(&lost, runtime);
    assert!(fixture
        .journal_path(&lost, &lost_before.worker_id)
        .is_file());

    signal(lost_before.worker.pid, Signal::SIGKILL);
    fixture.wait_gone(lost_before.worker, "dead worker").await;
    fixture
        .workers
        .retire(&lost_before.service_id())
        .await
        .expect("remove the dead generation's native job");
    eventually("dead worker job absent", || async {
        fixture
            .job_absent(&lost_before.service_id())
            .await
            .then_some(())
    })
    .await;
    let lost_socket = fixture
        .paths
        .runtime_dir
        .join(pohunek_platform::paths::WORKERS_SUBDIR)
        .join(&lost)
        .join(pohunek_platform::paths::WORKER_SOCKET_NAME);
    assert!(
        std::fs::symlink_metadata(&lost_socket)
            .expect("dead worker left its socket")
            .file_type()
            .is_socket(),
        "the dead worker left a stale control.sock"
    );
    assert_eq!(
        UnixStream::connect(&lost_socket)
            .expect_err("stale socket has no listener")
            .raw_os_error(),
        Some(nix::libc::ECONNREFUSED)
    );

    // A separate record names a real native job with the right generation,
    // but the same refused socket condition. This job may still become a
    // worker, so reconciliation must preserve conflict and must not sweep it.
    // The silent job is a platform shell that launchd creates, as a job of its
    // own, after the lost worker. Its environment is withheld on macOS 27 and
    // its fork lineage ends at launchd, so only its coalitions tell it from an
    // orphan of the lost runtime.
    let silent = "s-4200";
    let key = WorkerKey::new(silent, "siln2345").expect("silent generation");
    fixture.seed_record(
        silent,
        pohunek_daemon::store::RuntimeRecord {
            state: RuntimeState::Live,
            worker_id: None,
            worker_instance_id: None,
            service_id: Some(key.service_id().to_string()),
            generation: Some(key.generation().to_owned()),
            executable: Some(PathBuf::from("/bin/bash")),
            reason: None,
        },
    );
    let silent_dir = fixture
        .paths
        .runtime_dir
        .join(pohunek_platform::paths::WORKERS_SUBDIR)
        .join(silent);
    std::fs::create_dir_all(&silent_dir).expect("silent worker directory");
    std::fs::set_permissions(&silent_dir, std::fs::Permissions::from_mode(0o700))
        .expect("private silent worker directory");
    let silent_socket = silent_dir.join(pohunek_platform::paths::WORKER_SOCKET_NAME);
    drop(UnixListener::bind(&silent_socket).expect("bind a stale silent socket"));
    let logs = backend::worker_logs(&fixture.paths, &fixture.namespace(), &key);
    let silent_process = start_running(&fixture, &*fixture.workers, logs, &key).await;

    fixture.start_daemon().await;
    fixture
        .wait_reason(&lost, RuntimeState::Lost, RUNTIME_LOST)
        .await;
    fixture
        .wait_reason(
            silent,
            RuntimeState::Conflict,
            "runtime_supervision_ambiguous",
        )
        .await;
    assert!(
        !fixture.is_running(lost_descendant),
        "lost runtime was swept"
    );
    assert!(
        fixture.is_running(silent_process),
        "silent job was preserved"
    );

    let resumed = fixture
        .client()
        .await
        .call::<method::SessionResume>(SessionId(lost.clone()).into())
        .await
        .expect("resume the proven-lost runtime")
        .session;
    assert_eq!(resumed.id.0, lost);
    let resumed = fixture.snapshot(&lost).await;
    assert_ne!(resumed.generation, lost_before.generation);
    assert!(
        fixture.is_running(silent_process),
        "resume left the silent job alone"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1 and a systemd user manager"
)]
async fn late_worker_is_retired_and_every_path_converges_to_one_generation() {
    let settings = Settings {
        worker_connect: Duration::from_secs(1),
        worker_initialize: Duration::from_secs(6),
        ..Settings::default()
    };
    let fixture = Installation::new(settings).await;
    let held = HeldWorker::install(&fixture);
    fixture.start_daemon().await;

    // Registration succeeds, readiness never comes: the job is watched until
    // the worker's initialization deadline has elapsed, the create fails, and
    // exactly the late generation is retired.
    let late_pending = spawn_create(&fixture, "late").await;
    let late = new_job(&fixture, &[]).await;
    let late_seen = Instant::now();
    // Observe this request independently even while the second registration
    // is being discovered, so that delay cannot hide an early failure.
    let late_watch = tokio::spawn(async move {
        let failure = late_pending
            .await
            .expect("create task")
            .expect_err("a worker that never becomes ready fails the create");
        eprintln!("late create failed with {failure:?}");
        assert_watched_until_initialize(late_seen, settings.worker_initialize, "late");
    });

    // Overlap the held registrations, retaining each generation's own first
    // observation. The client abandons this request after registration, but
    // the daemon must still watch until initialization expires and retire it.
    let cancelled_pending = spawn_create(&fixture, "cancelled").await;
    let cancelled = new_job(&fixture, std::slice::from_ref(&late)).await;
    let cancelled_seen = Instant::now();
    cancelled_pending.abort();
    let cancelled_id = pohunek_platform::supervisor::ServiceId::parse(cancelled.clone())
        .expect("valid service ID");

    // Check this deadline before joining the independent late watcher: a
    // wait for the other generation could hide a premature retirement.
    explained("retirement of the cancelled generation", || async {
        if fixture.job_absent(&cancelled_id).await {
            Ok(())
        } else {
            Err(format!("{cancelled} is still registered"))
        }
    })
    .await;
    assert_watched_until_initialize(cancelled_seen, settings.worker_initialize, "cancelled");
    late_watch.await.expect("late generation deadline watcher");
    wait_converged(&fixture, "late", &[]).await;
    wait_converged(&fixture, "cancelled", &[]).await;

    // The daemon restarts while a registration is pending: the abandoned
    // generation is settled instead of being left behind.
    let pending = spawn_create(&fixture, "restarted").await;
    let restarted = new_job(&fixture, &[]).await;
    fixture.restart_daemon().await;
    let _abandoned = pending.await;
    wait_converged(&fixture, "restarted", &[]).await;

    // A retry with a worker that becomes ready yields exactly one generation.
    held.release();
    let retry = fixture.new_session("retry").await.id.0;
    let retry_before = fixture.snapshot(&retry).await;
    let only_retry = vec![retry_before.service_id().to_string()];
    stays("exactly one generation", SETTLED, || async {
        fixture.job_ids().await == only_retry
    })
    .await;
    fixture.assert_same_runtime(&retry_before).await;
    for retired in [&late, &cancelled, &restarted] {
        assert!(!only_retry.contains(retired));
    }
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1 and a systemd user manager"
)]
async fn foreign_malformed_stale_and_incompatible_inputs_fail_closed() {
    // launchd keeps an exited job loaded without a process, which proves
    // nothing; the daemon retires such an unjournaled stale job only after
    // `worker_initialize`, so it is kept short here.
    let mut fixture = Installation::new(Settings {
        worker_initialize: STALE_JOB_INITIALIZE,
        ..Settings::default()
    })
    .await;
    let namespace = fixture.namespace();

    // A live and an ended job of generations no record names.
    let stale_running = WorkerKey::new("s-4101", "stal2345").expect("key");
    let stale_ended = WorkerKey::new("s-4102", "stal3456").expect("key");
    let logs = |key: &WorkerKey| backend::worker_logs(&fixture.paths, &namespace, key);
    let stale_process = start_running(
        &fixture,
        &*fixture.workers,
        logs(&stale_running),
        &stale_running,
    )
    .await;
    start_job(
        &fixture,
        &*fixture.workers,
        logs(&stale_ended),
        &stale_ended,
        ENDED_JOB,
    )
    .await;

    // A well-formed job of another installation sharing the manager.
    let foreign_namespace = Namespace::derive(
        supervised::uid(),
        &fixture.root.join("foreign-state"),
        &fixture.root.join("foreign-runtime"),
    );
    let foreign_key = WorkerKey::new("s-4103", "frgn2345").expect("key");
    let foreign = backend::foreign_workers(&fixture.root, &foreign_namespace).await;
    fixture.extra().job(&foreign_namespace, &foreign_key);
    let foreign_logs =
        backend::foreign_worker_logs(&fixture.root, &foreign_namespace, &foreign_key);
    let foreign_process = start_running(&fixture, &*foreign, foreign_logs, &foreign_key).await;

    // A job in the namespace whose name carries no session or generation.
    let paths = fixture.paths.clone();
    let malformed = backend::plant_malformed(fixture.extra(), &paths, &namespace);

    // A record whose current generation is served by an incompatible peer.
    let incompatible = WorkerKey::new("s-4104", "inco2345").expect("key");
    let incompatible_process = start_running(
        &fixture,
        &*fixture.workers,
        backend::worker_logs(&fixture.paths, &namespace, &incompatible),
        &incompatible,
    )
    .await;
    let mut runtime = fixture.runtime_record(&incompatible, RuntimeState::Live);
    runtime.worker_id = Some("w-incompatible".to_owned());
    fixture.install_claude_package().await;
    fixture.seed_record(incompatible.session_id(), runtime);
    let peer = IncompatiblePeer::bind(&fixture, incompatible.session_id());

    fixture.start_daemon().await;

    fixture
        .wait_reason(
            incompatible.session_id(),
            RuntimeState::Incompatible,
            PROTOCOL_INCOMPATIBLE,
        )
        .await;
    // Retirement boots the job out before it ends the job's process group and
    // removes its definition, so the job is absent before the file is gone.
    eventually("retirement of the ended stale job", || async {
        let definition_removed = backend::definition_labels(&fixture.paths)
            .is_none_or(|labels| !labels.contains(&namespace.worker_label(&stale_ended)));
        (fixture.job_absent(&stale_ended.service_id()).await && definition_removed).then_some(())
    })
    .await;
    if let Some(labels) = backend::definition_labels(&fixture.paths) {
        assert!(labels.contains(&namespace.worker_label(&stale_running)));
        assert!(labels.contains(&malformed), "unowned definitions are kept");
    }
    stays(
        "nothing but the ended stale job was touched",
        SETTLED,
        || async {
            fixture.is_running(stale_process)
                && fixture.is_running(foreign_process)
                && fixture.is_running(incompatible_process)
                && backend::planted_alive(&malformed)
                && peer.alive()
        },
    )
    .await;
    let info = fixture.inspect(incompatible.session_id()).await;
    assert_eq!(runtime_state(&info), Some(RuntimeState::Incompatible));
    assert_eq!(loss_reason(&info), Some(PROTOCOL_INCOMPATIBLE));
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1 and a systemd user manager"
)]
async fn mismatched_evidence_fails_closed_and_a_reused_pid_counts_as_ended() {
    let fixture = Installation::new(Settings::default()).await;
    fixture.start_daemon().await;
    let peer = fixture.new_session("peer").await.id.0;
    let journal = fixture.new_session("journal").await.id.0;
    let definition = fixture.new_session("definition").await.id.0;
    let reused = fixture.new_session("reused").await.id.0;
    let mut kept = Vec::new();
    for session in [&peer, &journal, &definition] {
        kept.push((
            fixture.snapshot(session).await,
            fixture.descendant(session).await,
        ));
    }
    let reused_before = fixture.snapshot(&reused).await;
    let reused_descendant = fixture.descendant(&reused).await;
    fixture.stop_daemon().await;

    // The record expects another peer than the worker serving the socket.
    fixture.patch_record(&peer, |record| {
        record.runtime.worker_id = Some(format!("{}x", kept[0].0.worker_id));
    });
    // The live worker's journal names another generation than the record.
    fixture.patch_journal(&journal, &kept[1].0.worker_id, |value| {
        value["generation"] = serde_json::Value::from("zzzz2345");
    });
    // The record names another executable than the job's definition runs.
    let foreign_executable = fixture
        .root
        .join("prefix/libexec/pohunek/other/pohunek-sessiond");
    fixture.patch_record(&definition, |record| {
        record.runtime.executable = Some(foreign_executable.clone());
    });
    // The worker crashes while the daemon is away and its journaled PID is
    // reused by an unrelated process.
    signal(reused_before.worker.pid, Signal::SIGKILL);
    fixture
        .wait_gone(reused_before.worker, "crashed worker")
        .await;
    let decoy = Decoy::spawn();
    let decoy_process = fixture.identity(decoy.pid()).expect("decoy runs");
    fixture.patch_journal(&reused, &reused_before.worker_id, |value| {
        value["worker_pid"] = serde_json::Value::from(decoy.pid());
    });

    fixture.start_daemon().await;

    for session in [&peer, &journal, &definition] {
        fixture
            .wait_reason(session, RuntimeState::Conflict, IDENTITY_MISMATCH)
            .await;
    }
    fixture
        .wait_reason(&reused, RuntimeState::Lost, RUNTIME_LOST)
        .await;
    assert!(
        fixture.is_running(decoy_process),
        "the process reusing the PID was not signalled"
    );
    assert!(!fixture.is_running(reused_descendant));
    assert!(fixture.job_absent(&reused_before.service_id()).await);
    stays("mismatched generations are left alive", SETTLED, || async {
        for (snapshot, descendant) in &kept {
            if !fixture.is_running(snapshot.worker)
                || !fixture.is_running(snapshot.child)
                || !fixture.is_running(*descendant)
                || fixture.job_absent(&snapshot.service_id()).await
            {
                return false;
            }
        }
        true
    })
    .await;
}

/// Stand-in jobs of another installation namespace, which launchd creates as
/// jobs of their own, platform processes among them.
///
/// A cycle of the lifecycle scenario starts one after that cycle's workers, so
/// it is a process created after them that no removal or recovery may take for
/// the runtime's own, and none may signal.
///
/// Only launchd gives a job a creator outside the runtime's lineage. A systemd
/// stand-in is a `Type=notify` unit that systemd stops at its start timeout
/// because the stand-in never reports readiness, so other hosts start none.
struct Bystanders {
    /// The namespace and supervisor of the stand-in jobs; absent on hosts
    /// without launchd.
    jobs: Option<(Namespace, Box<dyn Supervisor>)>,
    processes: Vec<ProcessIdentity>,
}

impl Bystanders {
    async fn new(fixture: &Installation) -> Self {
        let jobs = if cfg!(target_os = "macos") {
            let namespace = Namespace::derive(
                supervised::uid(),
                &fixture.root.join("bystander-state"),
                &fixture.root.join("bystander-runtime"),
            );
            let supervisor = backend::foreign_workers(&fixture.root, &namespace).await;
            Some((namespace, supervisor))
        } else {
            None
        };
        Self {
            jobs,
            processes: Vec::new(),
        }
    }

    /// Starts round `round`'s running stand-in job.
    async fn start(&mut self, fixture: &mut Installation, round: usize) {
        let Some((namespace, jobs)) = &self.jobs else {
            return;
        };
        let key = WorkerKey::new(
            format!("s-{}", 6000 + round),
            format!(
                "byst{}345",
                char::from(b'a' + u8::try_from(round).expect("small round"))
            ),
        )
        .expect("bystander key");
        fixture.extra().job(namespace, &key);
        let logs = backend::foreign_worker_logs(&fixture.root, namespace, &key);
        self.processes
            .push(start_running(fixture, &**jobs, logs, &key).await);
    }

    /// Asserts that every stand-in job started so far still runs; `after`
    /// names the step that just finished.
    fn assert_alive(&self, fixture: &Installation, after: &str) {
        for process in &self.processes {
            assert!(
                fixture.is_running(*process),
                "{after} signalled an unrelated job of another installation"
            );
        }
    }
}

/// Reason of a proven worker crash whose marker sweep left a process it could not
/// attribute.
const RUNTIME_LOST_CLEANUP_UNCONFIRMED: &str = "runtime_lost_cleanup_unconfirmed";

/// Agent command whose only descendant is a platform binary that outlives its
/// creator: the shell that forked it ends with the worker's PTY, so neither the
/// process's environment (withheld on macOS 27) nor its fork lineage attributes
/// it, and only its coalitions could.
#[cfg(target_os = "macos")]
fn orphaning_agent_script(probe: &std::path::Path) -> String {
    format!(
        "p='{}'; s=\"$POHUNEK_SESSION_ID\"; \
         (trap '' HUP TERM; exec /bin/sleep 100000) & echo $! > \"$p/$s.orphan\"; \
         while IFS= read -r line; do :; done",
        supervised::path_string(probe)
    )
}

#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread")]
async fn an_orphaned_platform_process_of_the_runtime_is_attributed_by_what_the_host_exposes() {
    use pohunek_platform::process::{Error, HostInspector, ProcessInspector as _};

    let fixture = Installation::new(Settings::default()).await;
    let profile = format!(
        "base = \"shell\"\nprogram = \"/bin/sh\"\nargs = [\"-c\", {}]\n",
        toml::Value::String(orphaning_agent_script(&fixture.probe))
    );
    let profile_path = fixture
        .paths
        .config_dir
        .join("agents")
        .join(format!("{}.toml", supervised::AGENT));
    std::fs::write(&profile_path, profile).expect("write the orphaning agent profile");
    std::fs::set_permissions(&profile_path, std::fs::Permissions::from_mode(0o600))
        .expect("keep the orphaning agent profile private");

    fixture.start_daemon().await;
    let session = fixture.new_session("orphaning").await.id.0;
    let before = fixture.snapshot(&session).await;
    let pid_file = fixture.probe.join(format!("{session}.orphan"));
    let orphan_pid = eventually("the orphan's PID file", || async {
        std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok())
    })
    .await;
    let orphan = fixture.identity(orphan_pid).expect("the orphan runs");
    // Whether the host withholds the environment of the platform binary,
    // read from the live orphan itself.
    let withheld = matches!(
        HostInspector::new().ownership_markers(orphan_pid),
        Err(Error::Unobservable { .. } | Error::PermissionDenied { .. })
    );

    signal(before.worker.pid, Signal::SIGKILL);
    fixture.wait_gone(before.worker, "crashed worker").await;
    if withheld {
        // The orphan shares the worker's coalitions, so no coalition evidence
        // dismisses it, and nothing else attributes it: the cleanup stays
        // unconfirmed and the process is neither signalled nor dismissed.
        fixture
            .wait_reason(
                &session,
                RuntimeState::Lost,
                RUNTIME_LOST_CLEANUP_UNCONFIRMED,
            )
            .await;
        assert!(
            fixture.is_running(orphan),
            "a process the sweep could not attribute was signalled"
        );
    } else {
        // A host that exposes the environment attributes the orphan by its
        // marker, so the sweep ends it and the cleanup is confirmed.
        fixture
            .wait_reason(&session, RuntimeState::Lost, RUNTIME_LOST)
            .await;
        fixture.wait_gone(orphan, "the orphan of the runtime").await;
    }
}

/// An unrelated process that takes over a crashed worker's journaled PID.
struct Decoy(std::process::Child);

impl Decoy {
    fn spawn() -> Self {
        Self(
            std::process::Command::new("sleep")
                .arg("600")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn the PID-reuse decoy"),
        )
    }

    fn pid(&self) -> u32 {
        self.0.id()
    }
}

impl Drop for Decoy {
    fn drop(&mut self) {
        // The decoy is this test's own child; nothing else may reap it.
        let _killed = self.0.kill();
        let _reaped = self.0.wait();
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires POHUNEK_SYSTEMD_E2E=1 and a systemd user manager"]
async fn unavailable_manager_kills_nothing_until_it_answers_again() {
    let settings = Settings {
        manager_command: Duration::from_secs(2),
        ..Settings::default()
    };
    let fixture = Installation::new(settings).await;
    let relay = backend::BusRelay::start(fixture.root.join("bus"));
    let _daemon = fixture
        .spawn_daemon(&[("DBUS_SESSION_BUS_ADDRESS", relay.address())])
        .await;
    let (survivor, affected) = two_sessions(&fixture).await;

    relay.pause();
    signal(affected.0.worker.pid, Signal::SIGKILL);
    fixture
        .wait_reason(
            &affected.0.session_id,
            RuntimeState::Reconnecting,
            SUPERVISION_UNAVAILABLE,
        )
        .await;
    // systemd keeps the failed transient unit loaded until someone resets
    // it; the daemon cannot while its manager is unreachable.
    assert!(!fixture.job_absent(&affected.0.service_id()).await);
    stays(
        "an unreachable manager resolves nothing",
        SETTLED,
        || async {
            loss_reason(&fixture.inspect(&affected.0.session_id).await)
                == Some(SUPERVISION_UNAVAILABLE)
                && fixture.is_running(survivor.1)
        },
    )
    .await;
    fixture.assert_same_runtime(&survivor.0).await;

    relay.resume();
    assert_recovered_after_outage(&fixture, &survivor, &affected).await;
}

#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread")]
async fn unavailable_manager_kills_nothing_until_it_answers_again() {
    /// A `launchctl` deadline no invocation can meet.
    const UNREACHABLE_COMMAND: Duration = Duration::from_millis(1);

    let mut fixture = Installation::new(Settings::default()).await;
    fixture.start_daemon().await;
    let (survivor, affected) = two_sessions(&fixture).await;
    fixture.stop_daemon().await;
    signal(affected.0.worker.pid, Signal::SIGKILL);
    fixture.wait_gone(affected.0.worker, "crashed worker").await;
    let working = fixture.config.deadlines().launchctl_command;
    fixture.rewrite_config(|spec| spec.deadlines.launchctl_command = UNREACHABLE_COMMAND);
    fixture.start_daemon().await;

    fixture
        .wait_reason(
            &affected.0.session_id,
            RuntimeState::Reconnecting,
            SUPERVISION_UNAVAILABLE,
        )
        .await;
    let label = fixture.namespace().worker_label(
        &WorkerKey::new(affected.0.session_id.clone(), affected.0.generation.clone()).expect("key"),
    );
    stays(
        "an unreachable manager resolves nothing",
        SETTLED,
        || async {
            loss_reason(&fixture.inspect(&affected.0.session_id).await)
                == Some(SUPERVISION_UNAVAILABLE)
                && fixture.is_running(affected.1)
                && fixture.is_running(survivor.1)
                && backend::definition_labels(&fixture.paths)
                    .is_some_and(|labels| labels.contains(&label))
        },
    )
    .await;
    fixture.assert_same_runtime(&survivor.0).await;

    fixture.stop_daemon().await;
    fixture.rewrite_config(|spec| spec.deadlines.launchctl_command = working);
    fixture.start_daemon().await;
    assert_recovered_after_outage(&fixture, &survivor, &affected).await;
    assert!(
        backend::definition_labels(&fixture.paths).is_some_and(|labels| !labels.contains(&label))
    );
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1 and a systemd user manager"
)]
async fn repeated_start_stop_recover_cycles_leave_no_orphans() {
    let mut fixture = Installation::new(Settings::default()).await;
    let mut bystanders = Bystanders::new(&fixture).await;
    let recovered = "s-5000";
    fixture.install_claude_package().await;
    fixture.seed_record(
        recovered,
        pohunek_daemon::store::RuntimeRecord {
            state: RuntimeState::Lost,
            worker_id: None,
            worker_instance_id: None,
            service_id: None,
            generation: None,
            executable: None,
            reason: Some("worker_unavailable".to_owned()),
        },
    );
    fixture.start_daemon().await;
    let namespace = fixture.namespace();
    let mut generations = BTreeSet::new();
    // A stopped session's worker is acknowledged and its job retired, so no
    // generation outlives its session's stop.
    let mut stopped_sessions = Vec::new();
    for round in 0..CYCLE_ROUNDS {
        let (stopped_name, removed_name) = (format!("stopped-{round}"), format!("removed-{round}"));
        let (stopped, removed) = tokio::join!(
            fixture.new_session(&stopped_name),
            fixture.new_session(&removed_name),
        );
        let (stopped, removed) = (stopped.id.0, removed.id.0);
        let resumed = fixture
            .client()
            .await
            .call::<method::SessionResume>(SessionId(recovered.to_owned()).into())
            .await
            .unwrap_or_else(|error| panic!("recover round {round}: {error}"))
            .session;
        assert_eq!(resumed.id.0, recovered);
        let snapshots = [
            fixture.snapshot(&stopped).await,
            fixture.snapshot(&removed).await,
            fixture.snapshot(recovered).await,
        ];
        assert!(
            generations.insert(snapshots[2].generation.clone()),
            "every recovery mints a new generation"
        );

        bystanders.start(&mut fixture, round).await;

        tokio::join!(
            stop_session(&fixture, &stopped),
            stop_session(&fixture, recovered),
            remove_session(&fixture, &removed),
        );
        if round % 2 == 0 {
            fixture.restart_daemon().await;
        } else {
            fixture.kill_daemon().await;
        }
        stopped_sessions.push(stopped);
        for (snapshot, what) in [
            (&snapshots[0], "stopped session's worker"),
            (&snapshots[1], "removed session's worker"),
            (&snapshots[2], "stopped recovered session's worker"),
        ] {
            fixture.wait_gone(snapshot.worker, what).await;
        }
        assert_only_current_jobs(&fixture, &namespace, std::iter::empty(), round).await;
        bystanders.assert_alive(
            &fixture,
            &format!("the daemon restart or kill of round {round}"),
        );
    }
    stays("no orphan job reappears", SETTLED, || async {
        fixture.job_ids().await.is_empty()
    })
    .await;
    assert_eq!(generations.len(), CYCLE_ROUNDS);

    futures::future::join_all(
        stopped_sessions
            .iter()
            .map(String::as_str)
            .chain([recovered])
            .map(|session| remove_session(&fixture, session)),
    )
    .await;
    assert_only_current_jobs(&fixture, &namespace, std::iter::empty(), CYCLE_ROUNDS).await;
}

/// Stops `session` over its own connection, so independent sessions stop concurrently.
async fn stop_session(fixture: &Installation, session: &str) {
    fixture
        .client()
        .await
        .call::<method::SessionStop>(SessionId(session.to_owned()))
        .await
        .unwrap_or_else(|error| panic!("stop {session}: {error}"));
}

/// Removes `session` over its own connection, so independent sessions are removed concurrently.
async fn remove_session(fixture: &Installation, session: &str) {
    fixture
        .client()
        .await
        .call::<method::SessionRemove>(SessionId(session.to_owned()).into())
        .await
        .unwrap_or_else(|error| panic!("remove {session}: {error}"));
}

/// Waits until the namespace holds exactly the jobs (and, on launchd, the
/// definitions) of `current`.
async fn assert_only_current_jobs(
    fixture: &Installation,
    namespace: &Namespace,
    current: impl Iterator<Item = &Snapshot>,
    round: usize,
) {
    let current = current.cloned().collect::<Vec<_>>();
    let expected = sorted_ids(&current);
    explained(
        &format!("only current generations after round {round}"),
        || async {
            let ids = fixture.job_ids().await;
            if ids == expected {
                Ok(())
            } else {
                Err(format!("jobs {ids:?}, expected {expected:?}"))
            }
        },
    )
    .await;
    if let Some(labels) = backend::definition_labels(&fixture.paths) {
        let mut wanted = current
            .iter()
            .map(|snapshot| {
                namespace.worker_label(
                    &WorkerKey::new(snapshot.session_id.clone(), snapshot.generation.clone())
                        .expect("key"),
                )
            })
            .collect::<Vec<_>>();
        wanted.sort();
        assert_eq!(labels, wanted, "round {round} definitions");
    }
}

/// Creates two live sessions and captures their runtimes and descendants.
async fn two_sessions(
    fixture: &Installation,
) -> ((Snapshot, ProcessIdentity), (Snapshot, ProcessIdentity)) {
    let survivor = fixture.new_session("survivor").await.id.0;
    let affected = fixture.new_session("affected").await.id.0;
    (
        (
            fixture.snapshot(&survivor).await,
            fixture.descendant(&survivor).await,
        ),
        (
            fixture.snapshot(&affected).await,
            fixture.descendant(&affected).await,
        ),
    )
}

/// Asserts the outage's crash is resolved exactly once the manager answers.
async fn assert_recovered_after_outage(
    fixture: &Installation,
    survivor: &(Snapshot, ProcessIdentity),
    affected: &(Snapshot, ProcessIdentity),
) {
    fixture
        .wait_reason(&affected.0.session_id, RuntimeState::Lost, RUNTIME_LOST)
        .await;
    assert!(
        !fixture.is_running(affected.1),
        "the lost runtime was swept"
    );
    assert!(fixture.job_absent(&affected.0.service_id()).await);
    assert!(fixture.is_running(survivor.1));
    fixture.assert_same_runtime(&survivor.0).await;
    assert_eq!(
        fixture.job_ids().await,
        vec![survivor.0.service_id().to_string()]
    );
}

/// Starts a stand-in job for `key` that keeps running and returns its process.
async fn start_running(
    fixture: &Installation,
    supervisor: &dyn Supervisor,
    logs: Option<JobLogs>,
    key: &WorkerKey,
) -> ProcessIdentity {
    start_job(fixture, supervisor, logs, key, RUNNING_JOB).await;
    job_process(supervisor, key).await
}

/// Waits until the job of `key` has a process and returns it.
async fn job_process(supervisor: &dyn Supervisor, key: &WorkerKey) -> ProcessIdentity {
    eventually(&format!("process of job {}", key.service_id()), || async {
        supervisor
            .inspect(&key.service_id())
            .await
            .ok()
            .and_then(|job| job.process)
    })
    .await
}

/// Asserts that output the agent produced while the daemon was absent,
/// counters in `(before, after]`, reaches a fresh attach.
async fn assert_absence_delivered(fixture: &Installation, session: &str, before: u64, after: u64) {
    assert!(
        after > before,
        "the agent kept producing output while the daemon was absent ({before} -> {after})"
    );
    let mut attach = fixture.attach(session).await;
    let output = read_until(&mut attach, "output from the daemon's absence", |bytes| {
        counters(bytes)
            .iter()
            .any(|value| *value > before && *value <= after)
    })
    .await;
    assert!(
        contains(&output, b"\x1b[2J\x1b[H"),
        "a fresh attach repaints the terminal"
    );
}

/// Sorted service IDs of `snapshots`.
fn sorted_ids(snapshots: &[Snapshot]) -> Vec<String> {
    let mut ids = snapshots
        .iter()
        .map(|snapshot| snapshot.service_id().to_string())
        .collect::<Vec<_>>();
    ids.sort();
    ids
}

/// Sends `session.new` from a task the test can await or abort.
async fn spawn_create(
    fixture: &Installation,
    name: &str,
) -> tokio::task::JoinHandle<Result<protocol::SessionNewResult, pohunek_client::ClientError>> {
    let mut client = fixture.client().await;
    let params = fixture.new_params(name);
    tokio::spawn(async move { client.call::<method::SessionNew>(params).await })
}

/// Waits for a job that is not in `known` and returns its service ID.
async fn new_job(fixture: &Installation, known: &[String]) -> String {
    eventually("a newly registered job", || async {
        fixture
            .job_ids()
            .await
            .into_iter()
            .find(|id| !known.contains(id))
    })
    .await
}

/// Asserts that a late job first seen at `seen` was kept at least until its
/// initialization deadline.
///
/// The job registered before the test saw it, so the bound allows for the
/// test's own discovery latency.
fn assert_watched_until_initialize(seen: Instant, initialize: Duration, what: &str) {
    /// Upper bound on the delay between registration and the test's first
    /// discovery of the job (one poll plus one discovery round trip).
    const DISCOVERY_LATENCY: Duration = Duration::from_millis(1_500);

    let watched = seen.elapsed();
    assert!(
        watched + DISCOVERY_LATENCY >= initialize,
        "the {what} generation was given up after {watched:?}, before its {initialize:?} initialization deadline"
    );
}

/// Waits until the namespace runs exactly `jobs` and no session named `name`
/// still claims a runtime: the abandoned generation was retired by exact
/// service ID and its create was settled.
async fn wait_converged(fixture: &Installation, name: &str, jobs: &[String]) {
    explained(&format!("convergence after {name}"), || async {
        let ids = fixture.job_ids().await;
        let claiming = fixture
            .sessions()
            .await
            .into_iter()
            .filter(|info| info.name.as_deref() == Some(name))
            .filter(|info| {
                matches!(
                    runtime_state(info),
                    Some(
                        RuntimeState::Live
                            | RuntimeState::Starting
                            | RuntimeState::Reconnecting
                            | RuntimeState::Conflict
                    )
                )
            })
            .map(|info| info.runtime)
            .collect::<Vec<_>>();
        if ids == jobs && claiming.is_empty() {
            Ok(())
        } else {
            Err(format!("jobs {ids:?}; {name} runtimes {claiming:?}"))
        }
    })
    .await;
}

/// Starts a stand-in job for `key` through `supervisor`.
///
/// The definition names the session and generation exactly as the daemon's
/// worker definitions do, so only the generation evidence tells it apart.
async fn start_job(
    fixture: &Installation,
    supervisor: &dyn Supervisor,
    logs: Option<JobLogs>,
    key: &WorkerKey,
    script: &str,
) {
    let definition = JobDefinition::new(JobSpec {
        executable: PathBuf::from("/bin/bash"),
        arguments: vec![
            "-c".to_owned(),
            script.to_owned(),
            "pohunek-stand-in".to_owned(),
            "--session-id".to_owned(),
            key.session_id().to_owned(),
            "--worker-generation".to_owned(),
            key.generation().to_owned(),
        ],
        environment: BTreeMap::from([(
            "HOME".to_owned(),
            supervised::path_string(&fixture.home()),
        )]),
        working_directory: fixture.home(),
        logs,
        start_timeout: Duration::from_secs(10),
        exit_timeout: Duration::from_secs(2),
        restart: RestartPolicy::Never,
        open_files: 1_024,
    })
    .expect("valid stand-in definition");
    supervisor
        .start(&key.service_id(), &definition)
        .await
        .expect("start the stand-in job");
}

/// A configured worker executable whose process never becomes a worker.
///
/// While held, the version directory's worker path is a native program that
/// only waits for a signal: its job registers and runs the definition's own
/// executable and arguments, so both backends bind its process, but no worker
/// socket ever appears. That is exactly a registration whose readiness is
/// late. A script would not do: its process image is the interpreter, which
/// neither backend binds to the definition. Releasing moves the real worker
/// back to the same path, so later jobs run the real binary under the path
/// their definitions name.
struct HeldWorker {
    worker: PathBuf,
    real: PathBuf,
}

impl HeldWorker {
    /// Replaces the active version's worker with the holding program.
    fn install(fixture: &Installation) -> Self {
        let worker = fixture.config.worker_executable();
        let real = worker.with_file_name("pohunek-sessiond.real");
        std::fs::rename(&worker, &real).expect("move the real worker aside");
        let source = fixture.probe.join("held-worker.c");
        std::fs::write(
            &source,
            "#include <unistd.h>\nint main(void) { for (;;) pause(); }\n",
        )
        .expect("write the holding program");
        // Every supported target links Rust through the system C compiler.
        let status = std::process::Command::new("cc")
            .arg("-o")
            .arg(&worker)
            .arg(&source)
            .status()
            .expect("run the C compiler");
        assert!(status.success(), "compile the holding program: {status}");
        std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o755))
            .expect("executable holding worker");
        Self { worker, real }
    }

    /// Puts the real worker back under the configured path.
    fn release(&self) {
        std::fs::rename(&self.real, &self.worker).expect("restore the real worker");
    }
}

/// A worker endpoint that negotiates no compatible protocol version.
///
/// It stands in for a worker of an incompatible release at the record's
/// socket, served by the test process because no such build exists.
struct IncompatiblePeer {
    socket: PathBuf,
    task: tokio::task::JoinHandle<()>,
}

impl IncompatiblePeer {
    fn bind(fixture: &Installation, session_id: &str) -> Self {
        let workers = fixture
            .paths
            .runtime_dir
            .join(pohunek_platform::paths::WORKERS_SUBDIR);
        let directory = workers.join(session_id);
        std::fs::create_dir_all(&directory).expect("create the worker directory");
        for path in [&workers, &directory] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
                .expect("private worker directory");
        }
        let socket = directory.join(pohunek_platform::paths::WORKER_SOCKET_NAME);
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind the peer");
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))
            .expect("private peer socket");
        let task = tokio::spawn(async move {
            while let Ok((stream, _address)) = listener.accept().await {
                tokio::spawn(refuse(stream));
            }
        });
        Self { socket, task }
    }

    /// Whether the endpoint still accepts connections.
    fn alive(&self) -> bool {
        !self.task.is_finished() && std::os::unix::net::UnixStream::connect(&self.socket).is_ok()
    }
}

impl Drop for IncompatiblePeer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Answers a negotiation with `worker_protocol_incompatible`.
async fn refuse(stream: tokio::net::UnixStream) {
    let (read, write) = stream.into_split();
    let mut reader = ControlReader::new(read);
    let mut writer = ControlWriter::new(write);
    let Ok(Some(ControlMessage::Request(request))) = reader.read::<ControlMessage>().await else {
        return;
    };
    let response = ControlMessage::Response(ControlResponse {
        request_id: request.request_id,
        kind: ResponseKind::Error {
            error: ControlError {
                code: ControlCode::WorkerProtocolIncompatible,
                message: "no compatible worker protocol version".to_owned(),
                retryable: false,
            },
        },
    });
    if writer.write(&response).await.is_ok() {
        let _flushed = writer.flush().await;
    }
}

/// Variable naming the D-Bus session bus, over which a daemon reaches the
/// systemd user manager.
#[cfg(target_os = "linux")]
const SESSION_BUS_VARIABLE: &str = "DBUS_SESSION_BUS_ADDRESS";

/// Name of the drain process the daemon hands a held hook stderr to.
const DRAIN_COMM: &str = "cat";

/// Writes the hook's background writer must complete after the restart: at
/// one per 100 ms, about three seconds of writing to a stderr that would have
/// raised `SIGPIPE` on the first.
const WRITES_AFTER_RESTART: usize = 30;

/// Creates a git repository with one commit in `dir`, with the scrubbed
/// environment of `env`.
fn init_git_repo(env: &pohunek_test_support::env::TestEnv, dir: &std::path::Path) {
    std::fs::create_dir_all(dir).expect("repository directory");
    let git = |args: &[&str]| {
        let out = env
            .git_command()
            .current_dir(dir)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["-c", "init.defaultBranch=main", "init", "-q"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    git(&["config", "commit.gpgsign", "false"]);
    std::fs::write(dir.join("README.md"), "init\n").expect("write README");
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);
}

/// Writes a host `post-create` hook that leaves a background writer behind:
/// it writes to the hook's stderr every 100 ms and appends a line to
/// `write_log` after each successful write, and records its PID in `pid_file`.
fn background_writer_hook(
    fixture: &Installation,
    write_log: &std::path::Path,
    pid_file: &std::path::Path,
) {
    let hooks = fixture.paths.config_dir.join("hooks");
    std::fs::create_dir_all(&hooks).expect("hook directory");
    let hook = hooks.join("post-create");
    std::fs::write(
        &hook,
        format!(
            "#!/bin/sh\n\
             (while :; do echo tick >&2 || exit 1; echo w >> '{write_log}'; sleep 0.1; done) &\n\
             echo $! > '{pid}'\n",
            write_log = write_log.display(),
            pid = pid_file.display()
        ),
    )
    .expect("write the hook");
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o700)).expect("hook mode");
}

/// Lines the background writer has appended so far.
fn write_count(write_log: &std::path::Path) -> usize {
    std::fs::read_to_string(write_log).map_or(0, |text| text.lines().count())
}

/// Creates a worktree session whose `post-create` hook leaves a writer on its
/// stderr, waits until the daemon handed that stderr to a drain, and returns
/// the writer and the drain.
async fn hand_off_hook_stderr(
    fixture: &Installation,
    daemon_pid: u32,
    write_log: &std::path::Path,
) -> (ProcessIdentity, ProcessIdentity) {
    let pid_file = fixture.root.join("writer.pid");
    background_writer_hook(fixture, write_log, &pid_file);
    let repo = fixture.root.join("repo");
    let env = pohunek_test_support::env::TestEnv::new().expect("git environment");
    init_git_repo(&env, &repo);
    let mut params = fixture.new_params("held-stderr");
    params.cwd = None;
    params.repo = Some(repo);
    params.branch = Some("held".to_owned());
    fixture
        .client()
        .await
        .call::<method::SessionNew>(params)
        .await
        .expect("create the worktree session");
    let writer_pid = eventually("the writer records its PID", || async {
        std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok())
    })
    .await;
    let writer = fixture.identity(writer_pid).expect("the writer runs");
    // The hand-off follows the hook's end by the release grace.
    let drain = eventually("the daemon hands the hook's stderr to a drain", || async {
        fixture
            .children_named(daemon_pid, DRAIN_COMM)
            .into_iter()
            .next()
    })
    .await;
    (writer, drain)
}

/// Asserts that the writer keeps writing to its stderr after the daemon's
/// restart, [`WRITES_AFTER_RESTART`] more times, so it got no `SIGPIPE`.
async fn assert_writer_survives(
    fixture: &Installation,
    writer: ProcessIdentity,
    write_log: &std::path::Path,
) {
    let start = write_count(write_log);
    eventually(
        "the writer keeps writing to its stderr after the restart",
        || async { (write_count(write_log) >= start + WRITES_AFTER_RESTART).then_some(()) },
    )
    .await;
    assert!(
        fixture.is_running(writer),
        "the hook's background writer died after the daemon restart"
    );
}

/// The numbered descriptors `pid` holds, as `lsof` lists them.
#[cfg(target_os = "macos")]
fn open_descriptors(pid: u32) -> Vec<u32> {
    let output = std::process::Command::new("/usr/sbin/lsof")
        .args(["-a", "-p", &pid.to_string(), "-d", "0-65535", "-F", "f"])
        .output()
        .expect("run lsof");
    let mut descriptors: Vec<u32> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.strip_prefix('f'))
        .filter_map(|fd| fd.parse().ok())
        .collect();
    descriptors.sort_unstable();
    descriptors
}

/// A hook's background process that writes to stderr survives a restart of
/// the daemon the native manager supervises (launchd): the daemon handed its
/// stderr to a drain, which the restart does not end. The drain holds only
/// its three standard descriptors.
#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread")]
async fn a_hook_descendant_writing_stderr_survives_a_daemon_restart() {
    let fixture = Installation::new(Settings::default()).await;
    let daemon = fixture.start_daemon().await;
    let write_log = fixture.root.join("writer.write_log");
    let (writer, drain) = hand_off_hook_stderr(&fixture, daemon.pid, &write_log).await;
    assert_eq!(
        open_descriptors(drain.pid),
        [0, 1, 2],
        "the drain inherits only its stdio"
    );

    fixture.restart_daemon().await;

    assert!(fixture.is_running(drain), "the drain outlives the daemon");
    assert_writer_survives(&fixture, writer, &write_log).await;
    signal(writer.pid, Signal::SIGKILL);
    fixture.wait_gone(drain, "drain after its writer").await;
}

/// A hook's background process that writes to stderr survives a restart of
/// a daemon no service manager supervises: the daemon handed its stderr to a
/// drain, which the daemon's exit does not end.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires POHUNEK_SYSTEMD_E2E=1 and a systemd user manager"]
async fn a_hook_descendant_writing_stderr_survives_an_unsupervised_daemon_restart() {
    let fixture = Installation::new(Settings::default()).await;
    // The daemon reaches the user manager over this test's session bus; the
    // fixture's own runtime directory has no bus socket.
    let bus = [(
        SESSION_BUS_VARIABLE,
        std::env::var(SESSION_BUS_VARIABLE).expect("the session bus address is exported"),
    )];
    let mut daemon = fixture.spawn_daemon(&bus).await;
    let daemon_pid = daemon.id().expect("the daemon runs");
    let write_log = fixture.root.join("writer.write_log");
    let (writer, drain) = hand_off_hook_stderr(&fixture, daemon_pid, &write_log).await;

    daemon.kill().await.expect("stop the daemon");
    let _restarted = fixture.spawn_daemon(&bus).await;

    assert!(fixture.is_running(drain), "the drain outlives the daemon");
    assert_writer_survives(&fixture, writer, &write_log).await;
    signal(writer.pid, Signal::SIGKILL);
    fixture.wait_gone(drain, "drain after its writer").await;
}

/// Error code of a removal refused because unreadable-marker processes may
/// belong to the runtime.
#[cfg(target_os = "linux")]
const SUPERVISION_AMBIGUOUS: &str = "runtime_supervision_ambiguous";

/// Opt-in of the scenarios that start a bystander in a scope of the system
/// manager through `sudo`; set by the CI lane, never by a local run.
#[cfg(target_os = "linux")]
const PRIVILEGED_VARIABLE: &str = "POHUNEK_PRIVILEGED_E2E";

/// Name of the copy of the holding image that only its owner may execute.
#[cfg(target_os = "linux")]
const UNREADABLE_SLEEP: &str = "unreadable-sleep";

/// Where a bystander runs relative to the user manager holding the workers.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone)]
enum Placement {
    /// A scope of the system manager (`sudo systemd-run --scope`), outside
    /// every user manager. The CI lane has passwordless `sudo`.
    SystemScope,
    /// A scope of the user manager (`systemd-run --user --scope`), inside the
    /// subtree of `user@<uid>.service` and outside the sessions slice: the
    /// default slice of such a scope is `app.slice`.
    UserScope,
    /// A scope of the user manager placed in the sessions slice that holds the
    /// worker (`--slice=<sessions slice>`), which is where tmux 3.x puts the
    /// panes of a worker's descendants (`tmux-spawn-*.scope`).
    SessionsSlice,
    /// A process moved into the unit cgroup of the worker of another live
    /// session, whose unit is `cgroup`.
    NeighbourWorker { cgroup: String },
}

/// A same-user process that started after a crashed worker and whose
/// environment the kernel withholds, so neither its markers nor its start time
/// attribute it.
///
/// It is the copy of the holding image that only its owner may execute: the kernel marks
/// the image of an unreadable executable non-dumpable, which hides its
/// environment from procfs, as for the field cases of #186 (`op`, `frankenphp`).
#[cfg(target_os = "linux")]
struct Bystander {
    process: ProcessIdentity,
    launcher: std::process::Child,
}

#[cfg(target_os = "linux")]
impl Bystander {
    /// Starts a bystander at `placement` and checks that it is the process the
    /// scenario claims: unreadable markers, in the cgroup class `placement` names.
    async fn start(fixture: &Installation, placement: &Placement, worker_cgroup: &str) -> Self {
        let binary = fixture.probe.join(UNREADABLE_SLEEP);
        if !binary.exists() {
            pohunek_test_support::hold::install_at(&binary).expect("install the holding image");
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o111))
                .expect("make the copy execute-only");
        }
        // `systemd-run` collapses `$$` in its arguments, so the shell cannot
        // record its own PID; the process is found by the image it executes.
        let script = format!(
            "exec \"$1\" {}",
            pohunek_test_support::hold::shell_arguments()
        );
        let mut command = match placement {
            Placement::SystemScope => {
                assert_eq!(
                    std::env::var(PRIVILEGED_VARIABLE).as_deref(),
                    Ok("1"),
                    "set {PRIVILEGED_VARIABLE}=1 explicitly: the scenario needs passwordless sudo and runs in CI only"
                );
                let mut command = std::process::Command::new("sudo");
                command.args(["-n", "systemd-run", "--scope", "--quiet"]);
                command.arg(format!("--uid={}", supervised::uid()));
                command
            }
            Placement::UserScope | Placement::NeighbourWorker { .. } => {
                let mut command = std::process::Command::new("systemd-run");
                command.args(["--user", "--scope", "--quiet"]);
                command
            }
            Placement::SessionsSlice => {
                let (sessions_slice, _unit) = worker_cgroup
                    .rsplit_once('/')
                    .expect("the worker runs in a unit below its sessions slice");
                let slice = sessions_slice
                    .rsplit_once('/')
                    .map_or(sessions_slice, |(_, name)| name);
                let mut command = std::process::Command::new("systemd-run");
                command.args(["--user", "--scope", "--quiet"]);
                command.arg(format!("--slice={slice}"));
                command
            }
        };
        let launcher = command
            .args(["--", "sh", "-c", script.as_str(), "sh"])
            .arg(&binary)
            .current_dir(&fixture.probe)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("start the bystander scope");
        let pid = eventually("the bystander's image", || async {
            process_running_image(&binary)
        })
        .await;
        let bystander = Self {
            process: fixture.identity(pid).expect("the bystander runs"),
            launcher,
        };
        // The execute-only image is what hides the environment from procfs.
        eventually("the bystander's image is non-dumpable", || async {
            matches!(
                HostInspector::new().ownership_markers(pid),
                Err(ProcessError::PermissionDenied { .. } | ProcessError::Unobservable { .. })
            )
            .then_some(())
        })
        .await;
        if let Placement::NeighbourWorker { cgroup } = placement {
            // The delegated subtree of the user manager is writable by its user,
            // which is also how a descendant of a worker could leave its unit.
            std::fs::write(
                format!("/sys/fs/cgroup{cgroup}/cgroup.procs"),
                pid.to_string(),
            )
            .expect("move the bystander into the neighbour's worker unit");
        }
        Self::assert_placement(placement, pid, worker_cgroup);
        bystander
    }

    fn assert_placement(placement: &Placement, pid: u32, worker_cgroup: &str) {
        let cgroups = std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
            .expect("read the bystander's cgroup");
        let unified = cgroups
            .lines()
            .find_map(|line| line.strip_prefix("0::"))
            .expect("the host uses the unified cgroup hierarchy");
        let manager = format!("/user@{}.service", supervised::uid());
        match placement {
            Placement::SystemScope => assert!(
                unified.starts_with("/system.slice/") && !unified.contains(&manager),
                "the bystander is in a system scope: {unified}"
            ),
            Placement::UserScope => assert!(
                unified.contains(&format!("{manager}/app.slice/")),
                "the bystander is in the user manager's app slice: {unified}"
            ),
            Placement::SessionsSlice => {
                let (sessions_slice, _unit) = worker_cgroup
                    .rsplit_once('/')
                    .expect("the worker runs in a unit below its sessions slice");
                assert!(
                    unified.starts_with(&format!("{sessions_slice}/"))
                        && !unified.starts_with(worker_cgroup),
                    "the bystander is beside the worker unit in its sessions slice: {unified}"
                );
            }
            Placement::NeighbourWorker { cgroup } => assert_eq!(
                unified, cgroup,
                "the bystander is in the neighbour's worker unit"
            ),
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for Bystander {
    fn drop(&mut self) {
        // The bystander is this test's own process; the identity check keeps a
        // reused PID safe.
        if HostInspector::new()
            .identity(self.process.pid)
            .ok()
            .flatten()
            == Some(self.process)
        {
            signal(self.process.pid, Signal::SIGKILL);
        }
        let _reaped = self.launcher.wait();
    }
}

/// PID of the process whose `argv[0]` is exactly `image`, if one runs.
///
/// `/proc/<pid>/cmdline` is readable for every process, including one whose
/// environment the kernel withholds.
#[cfg(target_os = "linux")]
fn process_running_image(image: &std::path::Path) -> Option<u32> {
    use std::os::unix::ffi::OsStrExt as _;

    std::fs::read_dir("/proc")
        .expect("list /proc")
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .find(|pid| {
            std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|cmdline| {
                cmdline.split(|byte| *byte == 0).next() == Some(image.as_os_str().as_bytes())
            })
        })
}

/// The session whose worker crashed beside a bystander, with what the scenario
/// asserts on.
#[cfg(target_os = "linux")]
struct Crashed {
    session: String,
    bystander: Bystander,
    /// Worker of the second live session of a neighbour scenario.
    neighbour: Option<ProcessIdentity>,
}

/// Crashes a session's worker while the daemon is away, starts a bystander
/// after it, lets `patch` rewrite the dead worker's journal, and starts the
/// daemon, which then reconciles the lost runtime.
#[cfg(target_os = "linux")]
async fn crash_beside_bystander(
    fixture: &Installation,
    placement: Placement,
    patch: impl FnOnce(&mut serde_json::Value),
) -> Crashed {
    fixture.start_daemon().await;
    let session = fixture.new_session("contained").await.id.0;
    let before = fixture.snapshot(&session).await;
    let worker_cgroup = unified_cgroup_of(before.worker.pid);
    // The neighbour session keeps a live worker the bystander is moved into.
    let (neighbour, placement) = if matches!(placement, Placement::NeighbourWorker { .. }) {
        let other = fixture.new_session("neighbour").await.id.0;
        let worker = fixture.snapshot(&other).await.worker;
        let cgroup = unified_cgroup_of(worker.pid);
        (Some(worker), Placement::NeighbourWorker { cgroup })
    } else {
        (None, placement)
    };
    fixture.stop_daemon().await;
    let bystander = Bystander::start(fixture, &placement, &worker_cgroup).await;
    signal(before.worker.pid, Signal::SIGKILL);
    fixture.wait_gone(before.worker, "crashed worker").await;
    fixture.patch_journal(&session, &before.worker_id, patch);
    fixture.start_daemon().await;
    Crashed {
        session,
        bystander,
        neighbour,
    }
}

/// The unified cgroup path of `pid`, from the initial cgroup namespace.
#[cfg(target_os = "linux")]
fn unified_cgroup_of(pid: u32) -> String {
    std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
        .expect("read the cgroup")
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .expect("the host uses the unified cgroup hierarchy")
        .to_owned()
}

#[cfg(target_os = "linux")]
impl Crashed {
    /// The runtime is lost with a complete sweep, and the removal needs no
    /// consent; the bystander is never signalled.
    async fn assert_removable(&self, fixture: &Installation) {
        fixture
            .wait_reason(&self.session, RuntimeState::Lost, RUNTIME_LOST)
            .await;
        let removed = fixture
            .client()
            .await
            .call::<method::SessionRemove>(SessionId(self.session.clone()).into())
            .await
            .expect("the removal of a runtime whose sweep is complete");
        assert!(removed.removed && removed.accepted_unconfirmed_processes.is_empty());
        assert!(
            fixture.is_running(self.bystander.process),
            "the removal signalled the bystander"
        );
        if let Some(neighbour) = self.neighbour {
            assert!(
                fixture.is_running(neighbour),
                "the removal signalled the neighbour's worker"
            );
        }
    }

    /// The runtime is lost with an unconfirmed sweep, and the removal is refused
    /// naming the bystander, which is never signalled.
    async fn assert_unconfirmed(&self, fixture: &Installation) {
        fixture
            .wait_reason(
                &self.session,
                RuntimeState::Lost,
                RUNTIME_LOST_CLEANUP_UNCONFIRMED,
            )
            .await;
        let refused = fixture
            .client()
            .await
            .call::<method::SessionRemove>(SessionId(self.session.clone()).into())
            .await
            .expect_err("the removal beside an unattributed process is refused");
        let ClientError::Protocol(error) = refused else {
            panic!("the refusal is a daemon error: {refused:?}");
        };
        assert_eq!(error.code, SUPERVISION_AMBIGUOUS, "{error:?}");
        assert!(
            error
                .msg
                .contains(&format!("pid {}", self.bystander.process.pid)),
            "the refusal names the bystander: {}",
            error.msg
        );
        assert!(
            fixture.is_running(self.bystander.process),
            "the refused removal signalled the bystander"
        );
    }
}

/// Journal path of the worker control group the hostile-journal scenarios
/// fabricate: a user manager that is not the one holding the worker, so a real
/// bystander of the user manager is outside it.
#[cfg(target_os = "linux")]
fn fabricated_control_group() -> String {
    format!(
        "/system.slice/user@{}.service/fabricated.service",
        supervised::uid()
    )
}

/// A bystander in a root-owned system scope cannot have descended from the
/// worker, so it no longer keeps the removal of a lost runtime unconfirmed.
///
/// CI only: the scope is started through `sudo`.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires POHUNEK_SYSTEMD_E2E=1, POHUNEK_PRIVILEGED_E2E=1 and passwordless sudo (CI only)"]
async fn privileged_a_bystander_in_a_system_scope_does_not_block_a_lost_runtime_removal() {
    let _host_lock = pohunek_test_support::host_lock::HostLock::acquire(
        pohunek_test_support::host_lock::UNREADABLE_HOLDERS,
        "privileged_a_bystander_in_a_system_scope_does_not_block_a_lost_runtime_removal",
    );
    let fixture = Installation::new(Settings::default()).await;
    let crashed = crash_beside_bystander(&fixture, Placement::SystemScope, |_| {}).await;
    crashed.assert_removable(&fixture).await;
}

/// A journal without the control group, as a previous release writes it, proves
/// nothing, so the same bystander keeps the removal unconfirmed.
///
/// CI only: the scope is started through `sudo`.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires POHUNEK_SYSTEMD_E2E=1, POHUNEK_PRIVILEGED_E2E=1 and passwordless sudo (CI only)"]
async fn privileged_a_journal_without_the_control_group_keeps_the_removal_unconfirmed() {
    let _host_lock = pohunek_test_support::host_lock::HostLock::acquire(
        pohunek_test_support::host_lock::UNREADABLE_HOLDERS,
        "privileged_a_journal_without_the_control_group_keeps_the_removal_unconfirmed",
    );
    let fixture = Installation::new(Settings::default()).await;
    let crashed = crash_beside_bystander(&fixture, Placement::SystemScope, |journal| {
        journal
            .as_object_mut()
            .expect("the journal is an object")
            .remove("worker_control_group")
            .expect("the worker journaled its control group");
    })
    .await;
    crashed.assert_unconfirmed(&fixture).await;
}

/// A bystander in a scope of the user manager's app slice sits where a launcher
/// puts a desktop process, not where a worker's descendants land by accident, so
/// it does not keep the removal of a lost runtime unconfirmed.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires POHUNEK_SYSTEMD_E2E=1 and a systemd user manager"]
async fn a_bystander_in_a_user_scope_does_not_block_the_removal() {
    let _host_lock = pohunek_test_support::host_lock::HostLock::acquire(
        pohunek_test_support::host_lock::UNREADABLE_HOLDERS,
        "a_bystander_in_a_user_scope_does_not_block_the_removal",
    );
    let fixture = Installation::new(Settings::default()).await;
    let crashed = crash_beside_bystander(&fixture, Placement::UserScope, |_| {}).await;
    crashed.assert_removable(&fixture).await;
}

/// A scope beside the worker unit in its sessions slice is where tmux puts the
/// panes of a worker's descendants, with the worker's markers in their
/// environment, so a process there stays unproven.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires POHUNEK_SYSTEMD_E2E=1 and a systemd user manager"]
async fn a_bystander_beside_the_worker_in_its_sessions_slice_keeps_the_removal_unconfirmed() {
    let _host_lock = pohunek_test_support::host_lock::HostLock::acquire(
        pohunek_test_support::host_lock::UNREADABLE_HOLDERS,
        "a_bystander_beside_the_worker_in_its_sessions_slice_keeps_the_removal_unconfirmed",
    );
    let fixture = Installation::new(Settings::default()).await;
    let crashed = crash_beside_bystander(&fixture, Placement::SessionsSlice, |_| {}).await;
    crashed.assert_unconfirmed(&fixture).await;
}

/// A process inside the worker unit of another live session belongs to that
/// session's supervision, so it does not block this removal, and the other
/// session is left alone.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires POHUNEK_SYSTEMD_E2E=1 and a systemd user manager"]
async fn a_bystander_in_another_sessions_worker_unit_does_not_block_the_removal() {
    let _host_lock = pohunek_test_support::host_lock::HostLock::acquire(
        pohunek_test_support::host_lock::UNREADABLE_HOLDERS,
        "a_bystander_in_another_sessions_worker_unit_does_not_block_the_removal",
    );
    let fixture = Installation::new(Settings::default()).await;
    let crashed = crash_beside_bystander(
        &fixture,
        Placement::NeighbourWorker {
            cgroup: String::new(),
        },
        |_| {},
    )
    .await;
    crashed.assert_removable(&fixture).await;
}

/// The worker journals the control group it runs in: the unit of the user
/// manager that holds it, below `user@<uid>.service`.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires POHUNEK_SYSTEMD_E2E=1 and a systemd user manager"]
async fn the_worker_journals_its_unit_control_group() {
    let fixture = Installation::new(Settings::default()).await;
    fixture.start_daemon().await;
    let session = fixture.new_session("journaled").await.id.0;
    let before = fixture.snapshot(&session).await;
    let journal: serde_json::Value = serde_json::from_slice(
        &std::fs::read(fixture.journal_path(&session, &before.worker_id)).expect("read journal"),
    )
    .expect("the journal is JSON");
    let journaled = journal["worker_control_group"]
        .as_str()
        .expect("the worker journaled its control group");
    let cgroups = std::fs::read_to_string(format!("/proc/{}/cgroup", before.worker.pid))
        .expect("read the worker's cgroup");
    let unified = cgroups
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .expect("the host uses the unified cgroup hierarchy");
    assert_eq!(journaled, unified);
    assert!(
        journaled.contains(&format!("/user@{}.service/", supervised::uid())),
        "{journaled}"
    );
}

/// A non-dumpable descendant inside the worker's own unit does not survive the
/// retirement of the unit, and the cgroup never selects it: systemd's
/// control-group kill ends it and the cleanup confirms.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires POHUNEK_SYSTEMD_E2E=1 and a systemd user manager"]
async fn a_non_dumpable_descendant_in_the_worker_unit_does_not_survive_retirement() {
    let _host_lock = pohunek_test_support::host_lock::HostLock::acquire(
        pohunek_test_support::host_lock::UNREADABLE_HOLDERS,
        "a_non_dumpable_descendant_in_the_worker_unit_does_not_survive_retirement",
    );
    let fixture = Installation::new(Settings::default()).await;
    let binary = fixture.probe.join(UNREADABLE_SLEEP);
    pohunek_test_support::hold::install_at(&binary).expect("install the holding image");
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o111))
        .expect("make the copy execute-only");
    let script = format!(
        "p='{}'; s=\"$POHUNEK_SESSION_ID\"; \
         \"$p/{UNREADABLE_SLEEP}\" {holder} & echo $! > \"$p/$s.unreadable\"; \
         while IFS= read -r line; do :; done",
        supervised::path_string(&fixture.probe),
        holder = pohunek_test_support::hold::shell_arguments()
    );
    let profile = format!(
        "base = \"shell\"\nprogram = \"/bin/sh\"\nargs = [\"-c\", {}]\n",
        toml::Value::String(script)
    );
    let profile_path = fixture
        .paths
        .config_dir
        .join("agents")
        .join(format!("{}.toml", supervised::AGENT));
    std::fs::write(&profile_path, profile).expect("write the agent profile");
    std::fs::set_permissions(&profile_path, std::fs::Permissions::from_mode(0o600))
        .expect("keep the agent profile private");

    fixture.start_daemon().await;
    let session = fixture.new_session("unit-descendant").await.id.0;
    let before = fixture.snapshot(&session).await;
    let pid_file = fixture.probe.join(format!("{session}.unreadable"));
    let pid = eventually("the unreadable descendant's PID file", || async {
        std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok())
    })
    .await;
    let descendant = fixture.identity(pid).expect("the descendant runs");

    signal(before.worker.pid, Signal::SIGKILL);
    fixture
        .wait_reason(&session, RuntimeState::Lost, RUNTIME_LOST)
        .await;
    fixture
        .wait_gone(descendant, "the unit's unreadable descendant")
        .await;
    let removed = fixture
        .client()
        .await
        .call::<method::SessionRemove>(SessionId(session).into())
        .await
        .expect("the removal needs no consent");
    assert!(removed.removed && removed.accepted_unconfirmed_processes.is_empty());
}

/// Positive control of the hostile-journal scenarios: the journal names a user
/// manager other than the one the user-scope bystander lives in, so it is
/// outside the worker's user manager and does not block the removal. The same
/// decision as the privileged scenario, driven by the journal and the live
/// `/proc/<pid>/cgroup` read of the bystander.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires POHUNEK_SYSTEMD_E2E=1 and a systemd user manager"]
async fn a_bystander_outside_the_journaled_user_manager_does_not_block_the_removal() {
    let _host_lock = pohunek_test_support::host_lock::HostLock::acquire(
        pohunek_test_support::host_lock::UNREADABLE_HOLDERS,
        "a_bystander_outside_the_journaled_user_manager_does_not_block_the_removal",
    );
    let fixture = Installation::new(Settings::default()).await;
    let crashed = crash_beside_bystander(&fixture, Placement::UserScope, |journal| {
        journal["worker_control_group"] = fabricated_control_group().into();
    })
    .await;
    crashed.assert_removable(&fixture).await;
}

/// A journaled control group that proves nothing leaves the removal
/// unconfirmed, whatever the live cgroup of the bystander says.
#[cfg(target_os = "linux")]
async fn a_journal_that_proves_nothing_keeps_the_removal_unconfirmed(
    patch: impl FnOnce(&mut serde_json::Value),
) {
    let fixture = Installation::new(Settings::default()).await;
    let crashed = crash_beside_bystander(&fixture, Placement::UserScope, patch).await;
    crashed.assert_unconfirmed(&fixture).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires POHUNEK_SYSTEMD_E2E=1 and a systemd user manager"]
async fn a_control_group_recorded_in_another_boot_proves_nothing() {
    let _host_lock = pohunek_test_support::host_lock::HostLock::acquire(
        pohunek_test_support::host_lock::UNREADABLE_HOLDERS,
        "a_control_group_recorded_in_another_boot_proves_nothing",
    );
    a_journal_that_proves_nothing_keeps_the_removal_unconfirmed(|journal| {
        journal["worker_control_group"] = fabricated_control_group().into();
        journal["boot_identity"] = "another-boot".into();
    })
    .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires POHUNEK_SYSTEMD_E2E=1 and a systemd user manager"]
async fn a_relative_control_group_proves_nothing() {
    let _host_lock = pohunek_test_support::host_lock::HostLock::acquire(
        pohunek_test_support::host_lock::UNREADABLE_HOLDERS,
        "a_relative_control_group_proves_nothing",
    );
    a_journal_that_proves_nothing_keeps_the_removal_unconfirmed(|journal| {
        journal["worker_control_group"] = fabricated_control_group().trim_start_matches('/').into();
    })
    .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires POHUNEK_SYSTEMD_E2E=1 and a systemd user manager"]
async fn a_control_group_with_a_parent_segment_proves_nothing() {
    let _host_lock = pohunek_test_support::host_lock::HostLock::acquire(
        pohunek_test_support::host_lock::UNREADABLE_HOLDERS,
        "a_control_group_with_a_parent_segment_proves_nothing",
    );
    a_journal_that_proves_nothing_keeps_the_removal_unconfirmed(|journal| {
        journal["worker_control_group"] =
            format!("{}/../other.service", fabricated_control_group()).into();
    })
    .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires POHUNEK_SYSTEMD_E2E=1 and a systemd user manager"]
async fn a_control_group_with_an_empty_segment_proves_nothing() {
    let _host_lock = pohunek_test_support::host_lock::HostLock::acquire(
        pohunek_test_support::host_lock::UNREADABLE_HOLDERS,
        "a_control_group_with_an_empty_segment_proves_nothing",
    );
    a_journal_that_proves_nothing_keeps_the_removal_unconfirmed(|journal| {
        journal["worker_control_group"] =
            format!("{}//other.service", fabricated_control_group()).into();
    })
    .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires POHUNEK_SYSTEMD_E2E=1 and a systemd user manager"]
async fn a_control_group_with_a_dot_segment_proves_nothing() {
    let _host_lock = pohunek_test_support::host_lock::HostLock::acquire(
        pohunek_test_support::host_lock::UNREADABLE_HOLDERS,
        "a_control_group_with_a_dot_segment_proves_nothing",
    );
    a_journal_that_proves_nothing_keeps_the_removal_unconfirmed(|journal| {
        journal["worker_control_group"] =
            format!("{}/./other.service", fabricated_control_group()).into();
    })
    .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires POHUNEK_SYSTEMD_E2E=1 and a systemd user manager"]
async fn a_control_group_over_the_length_bound_proves_nothing() {
    let _host_lock = pohunek_test_support::host_lock::HostLock::acquire(
        pohunek_test_support::host_lock::UNREADABLE_HOLDERS,
        "a_control_group_over_the_length_bound_proves_nothing",
    );
    a_journal_that_proves_nothing_keeps_the_removal_unconfirmed(|journal| {
        journal["worker_control_group"] = format!(
            "{}/{}",
            fabricated_control_group(),
            "a".repeat(pohunek_platform::process::MAX_CONTROL_GROUP_BYTES)
        )
        .into();
    })
    .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires POHUNEK_SYSTEMD_E2E=1 and a systemd user manager"]
async fn a_control_group_outside_any_user_manager_proves_nothing() {
    let _host_lock = pohunek_test_support::host_lock::HostLock::acquire(
        pohunek_test_support::host_lock::UNREADABLE_HOLDERS,
        "a_control_group_outside_any_user_manager_proves_nothing",
    );
    a_journal_that_proves_nothing_keeps_the_removal_unconfirmed(|journal| {
        journal["worker_control_group"] = "/system.slice/fabricated.service".into();
    })
    .await;
}

/// Ownership epoch a session holds after one move.
const ARRIVED_EPOCH: u64 = 2;

/// Writes the fixture agent of a moved session: it asks a question, waits for
/// one line in the pipe `probe/answer`, then shows its prompt. Every launch
/// adds a line to `probe/launches`.
fn write_asking_agent(fixture: &Installation) {
    let answer = fixture.probe.join("answer");
    nix::unistd::mkfifo(&answer, nix::sys::stat::Mode::S_IRWXU).expect("answer pipe");
    let script = format!(
        "echo launched >>'{launches}'; printf 'action required\\r\\n'; read -r line <'{answer}'; \
         printf '\\033[2J\\033[3J\\033[H'; printf 'ready\\r\\n'; exec sleep 3600",
        launches = fixture.probe.join("launches").display(),
        answer = answer.display(),
    );
    let profile = format!(
        "base = \"shell\"\nprogram = \"/bin/sh\"\nargs = [\"-c\", {}]\n",
        toml::Value::String(script)
    );
    let path = fixture
        .paths
        .config_dir
        .join("agents")
        .join(format!("{}.toml", supervised::AGENT));
    std::fs::write(&path, profile).expect("write the asking agent profile");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .expect("keep the asking agent profile private");
}

fn launches(fixture: &Installation) -> usize {
    std::fs::read_to_string(fixture.probe.join("launches")).map_or(0, |log| log.lines().count())
}

/// Waits until the agent has been launched once.
async fn launched(fixture: &Installation) {
    eventually("the agent launched", || async {
        (launches(fixture) == 1).then_some(())
    })
    .await;
}

/// Leaves the store as a daemon leaves it that ended after the commit of a
/// move to this host, with the start of the session at `step`. The daemon is
/// stopped.
fn arrived_by_move(fixture: &Installation, session: &str, step: MoveStep) {
    let now = "2026-12-22T00:00:00Z".to_owned();
    let peer = HostRef {
        host_id: "h-source".to_owned(),
        overlay: "netbird".to_owned(),
        peer_id: "peer-source".to_owned(),
        label: "laptop".to_owned(),
    };
    let record = MoveRecord {
        schema_version: pohunek_daemon::store::STORE_SCHEMA_VERSION,
        move_id: "move-0001".to_owned(),
        session_id: session.to_owned(),
        role: MoveRole::Target,
        epoch_from: ARRIVED_EPOCH - 1,
        epoch_to: ARRIVED_EPOCH,
        peer: peer.clone(),
        step,
        manifest_digest: None,
        reason: None,
        requested_by: MoveRequester::Owner,
        outcome: Some(MoveOutcome::Committed),
        restart_on_rollback: false,
        interrupted: false,
        request: None,
        sent: None,
        notice_epoch: None,
        notice_owner: None,
        created_at: now.clone(),
        updated_at: now.clone(),
        peer_acknowledged: true,
        archived: false,
        post_create: None,
        forgotten: false,
        peer_newer_work: false,
        checkpoint_id: None,
    };
    let custody = Custody {
        epoch: ARRIVED_EPOCH,
        state: CustodyState::Owner,
        move_id: Some(record.move_id.clone()),
        peer: Some(peer),
        since: now,
        may_hold_newer_work: false,
    };
    Store::new(fixture.paths.data_dir.join("metadata.jsonl"))
        .record_ownership(session, Some(&custody), &[record])
        .expect("write the arrived session");
}

/// Waits until the daemon reports the start of the move at `step`, and checks
/// that this host still owns the session.
async fn start_reaches(fixture: &Installation, session: &str, step: MoveStep) -> SessionInfo {
    let info = explained(&format!("the start of {session} at {step:?}"), || async {
        let info = fixture.inspect(session).await;
        match info.custody.as_ref().and_then(|custody| custody.move_step) {
            Some(now) if now == step => Ok(info),
            now => Err(format!("step {now:?}, activity {:?}", info.activity)),
        }
    })
    .await;
    let custody = info.custody.as_ref().expect("custody");
    assert_eq!(custody.state, CustodyState::Owner);
    assert_eq!(custody.epoch, ARRIVED_EPOCH);
    info
}

/// Gives the waiting agent its answer.
async fn answer(fixture: &Installation) {
    let pipe = fixture.probe.join("answer");
    tokio::task::spawn_blocking(move || std::fs::write(pipe, "yes\n"))
        .await
        .expect("join")
        .expect("answer the agent");
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1 and a systemd user manager"
)]
async fn a_restarted_daemon_reads_the_first_screen_of_a_moved_agent_it_adopts() {
    let fixture = Installation::new(Settings::default()).await;
    write_asking_agent(&fixture);
    fixture.start_daemon().await;
    let session = fixture.new_session("moved-asking").await.id.0;
    launched(&fixture).await;
    let before = fixture.snapshot(&session).await;

    fixture.stop_daemon().await;
    arrived_by_move(&fixture, &session, MoveStep::Starting);
    fixture.start_daemon().await;
    start_reaches(&fixture, &session, MoveStep::NeedsAttention).await;

    // Answered while no daemon runs.
    fixture.stop_daemon().await;
    answer(&fixture).await;
    fixture.start_daemon().await;
    start_reaches(&fixture, &session, MoveStep::Running).await;

    assert_eq!(fixture.snapshot(&session).await, before, "the same agent");
    assert_eq!(launches(&fixture), 1, "a second agent was launched");
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1 and a systemd user manager"
)]
async fn a_restarted_daemon_fails_a_start_whose_agent_is_gone() {
    let fixture = Installation::new(Settings::default()).await;
    write_asking_agent(&fixture);
    fixture.start_daemon().await;
    let session = fixture.new_session("moved-gone").await.id.0;
    launched(&fixture).await;
    fixture
        .client()
        .await
        .call::<method::SessionStop>(SessionId(session.clone()))
        .await
        .expect("stop the session");

    fixture.stop_daemon().await;
    arrived_by_move(&fixture, &session, MoveStep::Starting);
    fixture.start_daemon().await;
    start_reaches(&fixture, &session, MoveStep::StartFailed).await;
    assert_eq!(launches(&fixture), 1, "a second agent was launched");
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1 and a systemd user manager"
)]
async fn a_start_given_up_on_a_silent_worker_is_watched_again_once_it_answers() {
    let fixture = Installation::new(Settings::default()).await;
    write_asking_agent(&fixture);
    fixture.start_daemon().await;
    let session = fixture.new_session("moved-frozen").await.id.0;
    launched(&fixture).await;
    let worker = fixture.snapshot(&session).await.worker;

    fixture.stop_daemon().await;
    arrived_by_move(&fixture, &session, MoveStep::Starting);
    signal(worker.pid, Signal::SIGSTOP);
    fixture.start_daemon().await;
    start_reaches(&fixture, &session, MoveStep::StartFailed).await;
    assert_eq!(launches(&fixture), 1, "a second agent was launched");

    signal(worker.pid, Signal::SIGCONT);
    // The agent still asks what it asked before the daemon restarted.
    start_reaches(&fixture, &session, MoveStep::NeedsAttention).await;
    answer(&fixture).await;
    start_reaches(&fixture, &session, MoveStep::Running).await;
    assert_eq!(launches(&fixture), 1, "a second agent was launched");
}
