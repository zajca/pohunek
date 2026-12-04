//! Launch of a real Claude session that runs a background shell.
//!
//! The launch is three readiness stages, each under its own hang guard, so a
//! hang names the stage that never arrived and carries what the session had
//! reached (CI keeps no worker log).

// Rust guideline compliant 2026-10-13

use std::future::Future;
use std::path::Path;

use std::time::Duration;

use pohunek_test_support::wait::{wait_until, HANG_GUARD};

use super::{messages_stub, Fixture};

/// How long before [`HANG_GUARD`] a stage panics with its evidence. `wait_until`
/// ends the wait while it sleeps between probes, so a panic placed exactly at
/// the guard would never run; this margin spans many probes (each is a few
/// tens of milliseconds) and only shortens the wait, never extends it.
const EVIDENCE_MARGIN: Duration = Duration::from_secs(5);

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

    /// Waits until `ready` holds, bounded by [`HANG_GUARD`] through
    /// [`wait_until`]. The probe that would run past the guard panics first
    /// with what the session reached (#2621): the stub's request count for
    /// `prompt`, the last background kinds, the worker's snapshot events and
    /// its log. No snapshot event with a request at the stub is a Stop or
    /// reporter that sent nothing; a `no_snapshot` line in the log is a report
    /// the worker refused.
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
                 events {:?}, worker events: {:?}",
                start.elapsed(),
                self.stub.requests_with_prompt(prompt),
                self.background_kinds(id).await,
                self.snapshots(id),
                self.worker_events(id),
            );
            None
        })
        .await;
    }
}
