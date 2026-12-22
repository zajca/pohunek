//! Worker-boundary scenarios for `SearchOutput`: the scan runs on a dedicated
//! data stream off the worker's control connection, and its results are
//! bounded, deadline-checked and UTF-8-safe.
//!
//! A real in-process `pohunek_session_worker::Server` runs a real PTY child
//! and the daemon's runtime client talks to it over its socket, so every
//! scenario drives the production request path of both crates.

// Rust guideline compliant 2026-11-30

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use pohunek_daemon::runtime::{Worker, WorkerError};
use pohunek_session_worker::{Server, ServerArgs, WorkerConfig};
use pohunek_test_support::env::TestEnv;
use pohunek_test_support::wait::{guard, wait_until};
use pohunek_worker_protocol::{
    BaseEnv, Dimensions, Initialize, InitializeLimits, InputFragment, InputPolicy, LaunchIdentity,
    SecretBytes, SecretEnv, SessionId, StopPolicy, TransactionId, Version, WorkerId,
    PREVIOUS_VERSION,
};

const DAEMON_ID: &str = "daemon-search-stream";
const SESSION_ID: &str = "s-9401";
const WORKER_ID: &str = "worker-search-stream";
const GENERATION: &str = "abcd2345";

/// Bytes the child prints as one unterminated line of `x`, so each excerpt
/// build scans to the ring end and a 1 ms deadline ends the scan mid-ring.
const BIG_RING_BYTES: usize = 4 * 1024 * 1024;

fn session_id() -> SessionId {
    SessionId::new(SESSION_ID).expect("session id")
}

fn worker_id() -> WorkerId {
    WorkerId::new(WORKER_ID).expect("worker id")
}

fn initialize(root: &Path, script: &str) -> Initialize {
    Initialize {
        session_id: session_id(),
        daemon_instance_id: Some(
            pohunek_worker_protocol::DaemonId::new(DAEMON_ID).expect("daemon id"),
        ),
        transaction_id: TransactionId::new("search-stream").expect("transaction id"),
        expected_worker_id: worker_id(),
        launch: LaunchIdentity {
            agent: "shell".to_owned(),
            agent_base: "shell".to_owned(),
            reference_kind: None,
        },
        executable: PathBuf::from("/bin/sh"),
        arguments: vec!["-c".to_owned(), script.to_owned()],
        cwd: root.to_path_buf(),
        dimensions: Dimensions::new(80, 24).expect("dimensions"),
        environment: SecretEnv::new(BTreeMap::new()).expect("environment"),
        base_environment: BaseEnv::new(BTreeMap::from([
            ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
            ("SHELL".to_owned(), "/bin/sh".to_owned()),
        ]))
        .expect("base environment"),
        limits: InitializeLimits::new(
            u64::try_from(BIG_RING_BYTES * 2).expect("ring bytes fit u64"),
            1_048_576,
            128,
            60_000,
        )
        .expect("limits"),
        stop_policy: StopPolicy::new(500).expect("stop policy"),
        input_policy: InputPolicy::new(30_000).expect("input policy"),
        hook_protocol_version: Version::new(1).expect("hook version"),
        public_protocol_version: 8,
        hook_schema: None,
        answers_program_status_probe: false,
        probe_foreground_programs: Vec::new(),
        placement_check_interval_ms: None,
        placement_owned_helpers: Vec::new(),
        handshake_file: None,
        sandbox: None,
    }
}

fn input_of(text: &str) -> Vec<InputFragment> {
    vec![InputFragment {
        bytes: SecretBytes::new(text.as_bytes().to_vec()),
        delay_after_ms: 0,
    }]
}

/// A real worker server bound under a scenario directory.
struct Served {
    root: PathBuf,
    socket: PathBuf,
    server: tokio::task::JoinHandle<()>,
    _env: TestEnv,
}

impl Served {
    async fn start() -> Self {
        let env = TestEnv::new().expect("create the fixture environment");
        let root = env.root().to_path_buf();
        let socket = root.join("socket/worker.sock");
        let server = Server::bind(ServerArgs {
            session_id: SESSION_ID.to_owned(),
            worker_id: WORKER_ID.to_owned(),
            generation: GENERATION.to_owned(),
            socket_path: socket.clone(),
            journal_path: root.join("journal/worker.json"),
            daemon_socket_path: root.join("daemon.sock"),
            hook_trace_path: root.join(pohunek_platform::logging::config::HOOK_TRACE_FILE_NAME),
            config: WorkerConfig::new(),
        })
        .await
        .expect("bind the worker");
        let server = tokio::spawn(async move {
            let _ = server.serve().await;
        });
        Self {
            root,
            socket,
            server,
            _env: env,
        }
    }

    async fn connect(&self) -> Worker {
        Worker::connect(&self.socket, SESSION_ID, DAEMON_ID)
            .await
            .expect("connect the controller")
    }

    /// Waits until the child created `name` under the scenario root.
    async fn created(&self, name: &str) {
        let path = self.root.join(name);
        wait_until("the child to create its marker", || async {
            path.exists().then_some(())
        })
        .await;
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// Waits until the ring holds `needle` by searching for it.
async fn wait_for_hit(worker: &Worker, needle: &str) {
    wait_until("the ring to hold the needle", || async {
        let searched = worker
            .search_output(needle, 8, 5_000)
            .await
            .expect("search");
        (!searched.hits.is_empty()).then_some(())
    })
    .await;
}

#[tokio::test]
async fn search_reports_hits_with_cursor_line_and_bounded_excerpt() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let served = Served::start().await;
    let worker = served.connect().await;
    worker
        .initialize(initialize(
            &served.root,
            "stty raw -echo; printf 'first line\\nneedle in second\\nthird\\n'; : > ready; exec cat >/dev/null",
        ))
        .await
        .expect("initialize the runtime");
    served.created("ready").await;

    wait_for_hit(&worker, "needle").await;
    let searched = worker
        .search_output("needle", 8, 5_000)
        .await
        .expect("search");
    assert_eq!(searched.hits.len(), 1);
    let hit = &searched.hits[0];
    assert_eq!(hit.excerpt, "needle in second");
    assert_eq!(hit.line_start, 11);
    assert_eq!(hit.line_end, 28);
    assert_eq!(hit.offset, 11);
    assert!(searched.complete);
    assert!(!searched.deadline_hit);
    assert!(
        hit.excerpt.len() <= pohunek_worker_protocol::OUTPUT_SEARCH_EXCERPT_BYTES,
        "the excerpt stays inside the byte bound"
    );
}

#[tokio::test]
async fn search_clips_the_excerpt_at_a_utf8_character_boundary() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let served = Served::start().await;
    let worker = served.connect().await;
    // The review's input: a needle followed by 100 box-drawing characters
    // (U+2500, three UTF-8 bytes each) on one line.
    worker
        .initialize(initialize(
            &served.root,
            "stty raw -echo; printf 'needle'; i=0; while [ $i -lt 100 ]; do printf '\\342\\224\\200'; i=$((i+1)); done; printf '\\n'; : > ready; exec cat >/dev/null",
        ))
        .await
        .expect("initialize the runtime");
    served.created("ready").await;

    wait_for_hit(&worker, "needle").await;
    let searched = worker
        .search_output("needle", 8, 5_000)
        .await
        .expect("search");
    assert_eq!(searched.hits.len(), 1);
    let excerpt = &searched.hits[0].excerpt;
    assert!(
        excerpt.len() <= pohunek_worker_protocol::OUTPUT_SEARCH_EXCERPT_BYTES,
        "the excerpt stays inside the byte bound: {excerpt:?}"
    );
    assert!(
        !excerpt.contains('\u{FFFD}'),
        "the excerpt is clipped at a character boundary, not mid-codepoint: {excerpt:?}"
    );
    assert!(excerpt.starts_with("needle"), "{excerpt:?}");
    assert_eq!(
        excerpt.chars().last(),
        Some('\u{2500}'),
        "the excerpt ends on a complete character: {excerpt:?}"
    );
}

#[tokio::test]
async fn search_stops_at_its_deadline_and_reports_the_hit() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let served = Served::start().await;
    let worker = served.connect().await;
    worker
        .initialize(initialize(
            &served.root,
            &format!(
                "stty raw -echo; head -c {BIG_RING_BYTES} /dev/zero | tr '\\0' x; : > ready; exec cat >/dev/null"
            ),
        ))
        .await
        .expect("initialize the runtime");
    served.created("ready").await;
    // Wait until the whole blob is in the ring.
    wait_until("the ring to be full", || async {
        let searched = worker.search_output("x", 1, 5_000).await.expect("search");
        (searched.end_offset >= BIG_RING_BYTES as u64).then_some(())
    })
    .await;

    // A 1 ms deadline over a full unterminated ring: the excerpt building of
    // each hit scans to the ring end, so the deadline really ends the scan.
    let searched = worker
        .search_output("x", 64, 1)
        .await
        .expect("the bounded search runs");
    assert!(searched.deadline_hit, "{searched:?}");
    assert!(!searched.complete, "{searched:?}");
}

#[tokio::test]
async fn search_decodes_genuinely_invalid_utf8_lossily() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let served = Served::start().await;
    let worker = served.connect().await;
    worker
        .initialize(initialize(
            &served.root,
            "stty raw -echo; printf '\\n\\377arg\\n'; : > ready; exec cat >/dev/null",
        ))
        .await
        .expect("initialize the runtime");
    served.created("ready").await;

    wait_for_hit(&worker, "arg").await;
    let searched = worker.search_output("arg", 8, 5_000).await.expect("search");
    assert_eq!(searched.hits.len(), 1);
    assert!(
        searched.hits[0].excerpt.contains('\u{FFFD}'),
        "a genuinely invalid byte still decodes lossily: {:?}",
        searched.hits[0].excerpt
    );
}

#[tokio::test]
async fn search_refuses_an_uncompilable_pattern() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let served = Served::start().await;
    let worker = served.connect().await;
    worker
        .initialize(initialize(
            &served.root,
            "stty raw -echo; printf 'needle\\n'; : > ready; exec cat >/dev/null",
        ))
        .await
        .expect("initialize the runtime");
    served.created("ready").await;

    let error = worker
        .search_output("(unclosed", 8, 5_000)
        .await
        .expect_err("an uncompilable pattern is refused");
    assert!(
        matches!(error, WorkerError::Rejected { .. }),
        "the pattern error surfaces as a typed rejection: {error:?}"
    );
}

#[tokio::test]
async fn a_previous_version_controller_gets_search_unsupported() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let served = Served::start().await;
    // Negotiate at version nine, below the search version, exactly like a
    // v0.45-era worker (window 7..=8) or any worker below the search
    // version; the window minimum is 8, so version 9 still negotiates.
    let worker = Worker::connect_with_range(
        &served.socket,
        SESSION_ID,
        DAEMON_ID,
        PREVIOUS_VERSION,
        Version::new(9).expect("version nine"),
    )
    .await
    .expect("negotiate below the search version");
    worker
        .initialize(initialize(
            &served.root,
            "stty raw -echo; printf 'needle\\n'; : > ready; exec cat >/dev/null",
        ))
        .await
        .expect("initialize the runtime");
    served.created("ready").await;

    let error = worker
        .search_output("needle", 8, 5_000)
        .await
        .expect_err("a previous-version worker does not serve search");
    assert!(
        matches!(error, WorkerError::SearchUnsupported { .. }),
        "the skip classification starts here: {error:?}"
    );
}

#[tokio::test]
async fn input_is_answered_while_a_long_search_runs() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let served = Served::start().await;
    let worker = served.connect().await;
    worker
        .initialize(initialize(
            &served.root,
            &format!(
                "stty raw -echo; head -c {BIG_RING_BYTES} /dev/zero | tr '\\0' x; : > ready; exec cat >/dev/null"
            ),
        ))
        .await
        .expect("initialize the runtime");
    served.created("ready").await;
    wait_until("the ring to be full", || async {
        let searched = worker.search_output("x", 1, 5_000).await.expect("search");
        (searched.end_offset >= BIG_RING_BYTES as u64).then_some(())
    })
    .await;

    // The long scan runs on its own data stream; the input exchange on the
    // control connection must be answered before the scan finishes.
    let search_done = Arc::new(AtomicBool::new(false));
    let done_flag = Arc::clone(&search_done);
    let search_worker = worker.clone();
    let search = tokio::spawn(async move {
        let searched = search_worker
            .search_output("x", 64, 30_000)
            .await
            .expect("the long search runs");
        done_flag.store(true, Ordering::SeqCst);
        searched
    });
    // Let the search open its stream and start scanning.
    wait_until("the search to be in flight", || async {
        worker
            .search_output("x", 1, 5_000)
            .await
            .expect("probe search");
        (!search_done.load(Ordering::SeqCst)).then_some(())
    })
    .await;
    let written = guard(
        "input answered while the long search runs",
        worker.write(input_of("go")),
    )
    .await
    .expect("the input is answered on the control connection");
    assert_eq!(written, 2);
    assert!(
        !search_done.load(Ordering::SeqCst),
        "the input landed before the long search finished, so the scan no longer holds the control connection"
    );
    let searched = guard("the long search completes", search)
        .await
        .expect("the search task joins");
    assert!(searched.deadline_hit || !searched.hits.is_empty());
}
