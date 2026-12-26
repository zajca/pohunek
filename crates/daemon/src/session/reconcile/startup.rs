//! The entry of startup reconciliation and the bound it holds readiness to.

use protocol::ProtocolError;

use crate::runtime::retirement::with_startup_retire_budget;
use crate::session::SessionRegistry;

// Rust guideline compliant 2026-06-26

impl SessionRegistry {
    /// Loads logical records and adopts their exact surviving workers.
    ///
    /// Evidence is the native supervisor's jobs, the worker sockets, and the
    /// worker journals, joined on each record's current generation; every
    /// record is classified under its session's lifecycle lock. Ended jobs of
    /// stale generations are retired, and sessions whose supervisor cannot be
    /// inspected are retried in the background.
    ///
    /// The daemon reports readiness after this pass, so all its process sweeps
    /// and job retirements share one budget: a sweep or job that does not
    /// finish within it is held pending without publishing the session as
    /// ended, and the background retry finishes it with no budget.
    ///
    /// This never invokes provider-native resume. An absent, conflicting, or
    /// incompatible runtime remains visible with an explicit runtime state.
    ///
    /// Afterwards every private temporary directory without a record or a
    /// resume binding is deleted.
    ///
    /// # Errors
    ///
    /// Returns a store error when logical records cannot be loaded. Individual
    /// worker failures are classified per session and do not abort startup.
    pub async fn reconcile_workers(&self) -> Result<(), ProtocolError> {
        with_startup_retire_budget(Box::pin(self.reconcile_workers_pass())).await
    }
}
