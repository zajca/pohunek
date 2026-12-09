//! Launch of a real Claude session that runs a background shell.
//!
//! The launch is three readiness stages, each under its own hang guard, so a
//! hang names the stage that never arrived and carries what the session had
//! reached (CI keeps no worker log).

// Rust guideline compliant 2026-10-13

use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};

use std::time::Duration;

use pohunek_test_support::wait::{wait_until, HANG_GUARD};
use serde_json::Value;

use super::{messages_stub, Fixture};

/// How long before [`HANG_GUARD`] a stage panics with its evidence. `wait_until`
/// ends the wait while it sleeps between probes, so a panic placed exactly at
/// the guard would never run; this margin spans many probes (each is a few
/// tens of milliseconds) and only shortens the wait, never extends it.
const EVIDENCE_MARGIN: Duration = Duration::from_secs(5);

/// Collects every hook-trace file below `dir`.
fn trace_files_under(dir: &Path, found: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            trace_files_under(&path, found);
        } else if path.file_name().is_some_and(|name| {
            name == std::ffi::OsStr::new(pohunek_platform::logging::config::HOOK_TRACE_FILE_NAME)
        }) {
            found.push(path);
        }
    }
}

impl Fixture {
    /// Starts a session that runs a background shell until `gate` exists, and
    /// returns once the main turn's `Stop` listed the shell.
    pub(super) async fn launch_background_shell(&self, name: &str, gate: &Path) -> String {
        assert!(
            gate.to_str()
                .is_some_and(|path| path.chars().all(|character| {
                    character.is_ascii_alphanumeric() || matches!(character, '/' | '.' | '_' | '-')
                })),
            "the stub reads a plain gate path: {}",
            gate.display()
        );
        let id = self.new_session_id(name).await;
        self.wait_activity(&id, "idle").await;
        let prompt = format!(
            "{} {}",
            messages_stub::BACKGROUND_SHELL_MARKER,
            gate.display()
        );
        self.input(&id, &prompt).await;
        // The entry lines stay on stderr when nextest terminates the test
        // before a stage's own guard fires.
        eprintln!("launch_background_shell stage 1: the shell prompt's model request");
        wait_until("the background shell prompt's model request", || async {
            (self.stub.requests_with_prompt(&prompt) >= 1).then_some(())
        })
        .await;
        eprintln!("launch_background_shell stage 2: the worker log of the main Stop snapshot");
        self.wait_for_stage(
            &id,
            &prompt,
            "the worker log of the main Stop snapshot",
            || async { !self.snapshots(&id).is_empty() },
        )
        .await;
        eprintln!("launch_background_shell stage 3: the background shell in the snapshot");
        self.wait_for_stage(
            &id,
            &prompt,
            "the background shell in the snapshot",
            || async { self.background_kinds(&id).await == ["shell"] },
        )
        .await;
        id
    }

    /// The lines of the state hooks' trace (`pohunek-hooks.jsonl` below the
    /// worker's state directory) that belong to session `id`; empty when the
    /// hooks wrote none.
    fn hook_trace(&self, id: &str) -> Vec<Value> {
        let mut files = Vec::new();
        trace_files_under(&self.harness.env.root().join("worker"), &mut files);
        files
            .iter()
            .filter_map(|path| fs::read_to_string(path).ok())
            .flat_map(|text| {
                text.lines()
                    .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                    .collect::<Vec<_>>()
            })
            .filter(|line| line["session"] == id)
            .collect()
    }

    /// Waits until `ready` holds, bounded by [`HANG_GUARD`] through
    /// [`wait_until`]. The probe that would run past the guard panics first
    /// with what the session reached (#2621): the stub's request count for
    /// `prompt`, the last background kinds, the worker's snapshot events, the
    /// hook trace and the worker log. Three readings, in this order:
    /// - the worker named a reason: an `identity.reason` or `background.reason`
    ///   in the worker events, or `worker_refused` in the hook trace (the worker
    ///   answered `ok: false`);
    /// - the hook named a drop: a hook-trace `reason` that is none of the
    ///   lifecycle markers `hook_started` and `hook_finished`, `worker_refused`,
    ///   `worker_timeout` and `worker_closed` (for example `no_snapshot`,
    ///   `input_*` or `worker_socket_missing`): the hook dropped the report
    ///   itself. `worker_timeout` and `worker_closed` are ambiguous: the report
    ///   may have reached the worker, so only the worker events decide;
    /// - neither named anything, with a request at the stub: the Bash reply or
    ///   the `Stop` hook never ran.
    async fn wait_for_stage<F, Fut>(&self, id: &str, prompt: &str, what: &str, ready: F)
    where
        F: Fn() -> Fut,
        Fut: Future<Output = bool>,
    {
        let start = tokio::time::Instant::now();
        wait_until(what, || async {
            if ready().await {
                return Some(());
            }
            assert!(
                start.elapsed() + EVIDENCE_MARGIN < HANG_GUARD,
                "hang guard of {HANG_GUARD:?} nearly reached after {:?} waiting for {what}: {} model \
                 request(s) ended with the shell prompt, last background kinds {:?}, snapshot \
                 events {:?}, hook trace (worker_refused: the worker refused; worker_timeout and \
                 worker_closed: unknown; any other reason besides hook_started and \
                 hook_finished: the hook dropped the report): {:?}, worker events (an \
                 `identity.reason` or `background.reason`: the worker refused the report): {:?}",
                start.elapsed(),
                self.stub.requests_with_prompt(prompt),
                self.background_kinds(id).await,
                self.snapshots(id),
                self.hook_trace(id),
                self.worker_events(id),
            );
            None
        })
        .await;
    }
}
