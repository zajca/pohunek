//! Time bounds of the daemon that its installer and its configuration share.

use std::time::Duration;

use crate::SECONDS_PER_DAY;

// Rust guideline compliant 2026-06-26

/// How long the journal directory of a session that no longer exists is kept
/// before the daemon's startup collection may delete it, used when
/// `[worker_journals]` names none.
///
/// The journals of a removed session are evidence for cleaning up its worker
/// and for a replayed removal. Seven days is long enough for the owner to
/// notice and investigate a failed removal or a crashed worker, and short
/// enough that orphans of a busy host do not accumulate for weeks. Raising it
/// keeps the evidence longer; lowering it frees the disk sooner but narrows the
/// forensic window.
pub const DEFAULT_WORKER_JOURNAL_MAX_AGE: Duration = Duration::from_secs(7 * SECONDS_PER_DAY);

/// How long the service manager waits for the daemon to report readiness.
///
/// Startup reconciles every durable session before `READY=1`, which can take
/// tens of seconds on a host with many sessions. `pohunek service` renders it
/// as the start timeout of the daemon job, and the daemon bounds its startup
/// retirements against it.
pub const DAEMON_START_TIMEOUT: Duration = Duration::from_secs(60);
