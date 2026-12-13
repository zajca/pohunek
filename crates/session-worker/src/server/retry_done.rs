use tracing::{event, Level};

/// Signals a finished launch-claim retry when it is dropped, on every exit
/// path of the retry task.
///
/// The channel holds one slot and the accept loop receives the signal before
/// it spawns another retry, so the slot is free when the guard drops and the
/// `try_send` never waits. A panicking retry drops the guard during
/// unwinding and clears the loop's running flag the same way, so no later
/// retry is skipped silently.
pub(super) struct RetryDoneGuard {
    done: Option<tokio::sync::mpsc::Sender<()>>,
}

impl RetryDoneGuard {
    pub(super) fn new(done: tokio::sync::mpsc::Sender<()>) -> Self {
        Self { done: Some(done) }
    }
}

impl Drop for RetryDoneGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            event!(name: "worker.launch_identity.retry.failed", Level::ERROR,
                error.type = "retry_panicked",
                error.message = "launch identity retry task panicked",
                "launch identity retry task panicked; later retries continue on the next tick");
        }
        if let Some(done) = self.done.take() {
            let _ = done.try_send(());
        }
    }
}
