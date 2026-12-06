//! The real host process table, gated by the shared host lock of the tests.
//!
//! A `test-util` daemon on the real process table must not sweep it while a
//! test holds the unreadable-holder lock exclusively. The lock is taken on a
//! background thread when the registry is built, so building the registry
//! never waits for an exclusive holder. Only the read of another process's
//! ownership markers waits for it: that read is what an unreadable process
//! turns into an unattributable one. Listing processes never waits.
//!
//! The startup of a daemon lists processes (journal collection, the first
//! reconciliation), so it is ready while a producer holds the lock. It reads
//! markers when it reconciles a journaled worker that has ended: that sweep
//! classifies every same-user process before the control socket is bound, so a
//! restart over such a worker waits for a producer for up to one hang guard.
//! A test that does this runs in the `unreadable-holders` group, where no
//! producer overlaps it, or marks its daemon as started by the holder. A
//! release build does not compile this module.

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

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use pohunek_test_support::host_lock::{HostLock, UNREADABLE_HOLDERS};

    use crate::procwatch::production_host;

    /// How long a read that must wait is observed before it counts as waiting.
    // The short window is the policy under test: a marker read that returned while the lock
    // was held would break the guarantee, so the bound stays far below the hang guard.
    // timing-allowed: #2710 the observation window is the guarantee under test
    const WAIT_OBSERVATION: Duration = Duration::from_millis(500);
    /// Upper bound for a call that must not wait or must end once the lock drops.
    const PROMPT: Duration = pohunek_test_support::wait::HANG_GUARD;

    /// Runs `read` on its own thread and reports its result on the channel.
    fn spawn_read<T: Send + 'static>(
        read: impl FnOnce() -> T + Send + 'static,
    ) -> mpsc::Receiver<T> {
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(read());
        });
        receiver
    }

    #[test]
    fn a_marker_read_waits_for_an_exclusive_holder_and_listing_processes_does_not() {
        let held = HostLock::acquire(UNREADABLE_HOLDERS, "lock_gated_host scenario");
        let host = production_host();

        let listing = spawn_read({
            let host = std::sync::Arc::clone(&host);
            move || host.same_user_processes().map(|processes| processes.len())
        });
        let listed = listing
            .recv_timeout(PROMPT)
            .expect("listing processes does not wait for the lock holder");
        assert!(listed.is_ok(), "listing processes failed: {listed:?}");

        let markers = spawn_read({
            let host = std::sync::Arc::clone(&host);
            move || host.ownership_markers(std::process::id()).is_ok()
        });
        assert!(
            markers.recv_timeout(WAIT_OBSERVATION).is_err(),
            "an ownership marker read returned while the lock was held exclusively"
        );

        drop(held);
        let read = markers
            .recv_timeout(PROMPT)
            .expect("the marker read ends once the lock drops");
        assert!(read, "the marker read of this process failed");
    }
}
