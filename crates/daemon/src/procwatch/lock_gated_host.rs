//! The real host process table, gated by the shared host lock of the tests.
//!
//! A `test-util` daemon on the real process table must not sweep it while a
//! test holds the unreadable-holder lock exclusively. The lock is taken on a
//! background thread when the registry is built, so readiness never waits for
//! an exclusive holder. Only the read of another process's ownership markers
//! waits for it: that read is what an unreadable process turns into an
//! unattributable one, while the startup sweeps of the daemon (journal
//! collection, worker reconciliation) only list processes. A release build
//! does not compile this module.

// Rust guideline compliant 2026-09-28

use std::path::PathBuf;
use std::time::Duration;

use pohunek_platform::process::{
    ControlGroupPath, Error, ExitWatch, HostInspector, OwnershipMarkers, Pid, ProcessCoalitions,
    ProcessFact, ProcessIdentity, ProcessInspector, ProcessLineage, ProcessSession,
};
use pohunek_test_support::spawned_daemon::hold_host_lock_shared;

/// [`HostInspector`] whose sweeps wait for the shared host lock.
#[derive(Debug, Default)]
pub(crate) struct LockGatedHost {
    host: HostInspector,
}

impl LockGatedHost {
    /// Creates the view over the real host process table.
    pub(crate) fn new() -> Self {
        Self::default()
    }
}

impl ProcessInspector for LockGatedHost {
    fn identity(&self, pid: Pid) -> Result<Option<ProcessIdentity>, Error> {
        self.host.identity(pid)
    }

    fn is_running(&self, identity: ProcessIdentity) -> Result<bool, Error> {
        self.host.is_running(identity)
    }

    fn lineage(&self, pid: Pid) -> Result<Option<ProcessLineage>, Error> {
        self.host.lineage(pid)
    }

    fn coalitions(&self, pid: Pid) -> Result<Option<ProcessCoalitions>, Error> {
        self.host.coalitions(pid)
    }

    fn control_group(&self, pid: Pid) -> Result<Option<ControlGroupPath>, Error> {
        self.host.control_group(pid)
    }

    fn process_age(&self, identity: ProcessIdentity) -> Result<Option<Duration>, Error> {
        self.host.process_age(identity)
    }

    fn parent_pid(&self, pid: Pid) -> Result<Option<Pid>, Error> {
        self.host.parent_pid(pid)
    }

    fn process(&self, pid: Pid) -> Result<Option<ProcessFact>, Error> {
        self.host.process(pid)
    }

    fn same_user_processes(&self) -> Result<Vec<ProcessFact>, Error> {
        self.host.same_user_processes()
    }

    fn descendants(&self, root: Pid) -> Result<Vec<ProcessFact>, Error> {
        self.host.descendants(root)
    }

    fn descendant_identities(&self, root: ProcessIdentity) -> Result<Vec<ProcessIdentity>, Error> {
        self.host.descendant_identities(root)
    }

    fn cwd(&self, pid: Pid) -> Result<PathBuf, Error> {
        self.host.cwd(pid)
    }

    fn executable(&self, pid: Pid) -> Result<Option<PathBuf>, Error> {
        self.host.executable(pid)
    }

    fn exit_watch(&self, identity: ProcessIdentity) -> Result<ExitWatch, Error> {
        self.host.exit_watch(identity)
    }

    fn ownership_markers(&self, pid: Pid) -> Result<OwnershipMarkers, Error> {
        hold_host_lock_shared();
        self.host.ownership_markers(pid)
    }

    fn foreground_process_group(&self, root_pid: Pid) -> Result<Option<Pid>, Error> {
        self.host.foreground_process_group(root_pid)
    }

    fn process_session(&self, pid: Pid) -> Result<Option<ProcessSession>, Error> {
        self.host.process_session(pid)
    }

    fn holds_listener(&self, pid: Pid) -> Result<Option<bool>, Error> {
        self.host.holds_listener(pid)
    }
}
