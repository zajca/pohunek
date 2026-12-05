## Unreleased (2026-12-05, libghostty links read failures, #2723)

- A failed libghostty read while collecting screen links no longer panics under
  the worker's output lock. `TerminalTracker::links` returns
  `Result<Vec<ScreenLink>, SnapshotError>`, and the `AnchorScreen` view the
  OSC 8 record reads through reports a failed read instead of unwrapping it.
  A read that fails while an OSC 8 sequence is recorded latches on the tracker:
  `links` keeps returning the error, never a list that silently lacks the
  anchor, until a resize or buffer switch rebuilds the record. The worker
  answers a `terminal_snapshot` request that asks for links with a
  non-retryable `worker_runtime_fault` (`session.screen` then reports
  `session_terminal_unavailable`) instead of panicking the request. The `size()` read of the
  libghostty screen is fallible too, so `Debug` formatting of a tracker cannot
  panic. The libghostty-sys crate gains a test-only `fault-injection` feature
  that fails the reads of the calling thread, which the new
  `links_read_failure` scenarios sweep across every read position.
