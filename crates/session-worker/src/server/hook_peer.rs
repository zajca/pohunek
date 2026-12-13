//! Kernel-peer attestation of one hook reporter.
//!
//! A hook connection carries exactly one request, so the single authority
//! decision for it -- may the already-read bytes speak for the reported
//! process? -- is taken once, after the request was read and before the worker
//! waits for session state. [`AttestedReporter`] binds the reported process's
//! `(pid, start_identity)`, a pair that is safe against pid reuse, so the
//! state-dependent checks under the lock consume the proof and never read the
//! peer live again. Liveness of the peer after the read is not part of the
//! decision: the peer controls its own lifetime, so a later liveness check
//! would refuse honest reporters that exit during the lock wait without
//! stopping a malicious connector that simply stays alive.

// Rust guideline compliant 2026-10-14

use pohunek_worker_protocol::AncestryMatcher;

use super::{is_descendant, process_start, validate_hook_process, Shared};
use crate::identity::{PeerContext, RejectReason};
use crate::journal::ChildIdentity;
use crate::WorkerError;

/// The agent process that reported a hook claim.
///
/// The fields stay private to this module: [`attest_hook_reporter`] is the
/// way hook arms get one, from the attested peer. The journaled-state
/// reconstructions in `super` build one with [`Reporter::journaled`];
/// `journaled` is visible to every module under `super`, hook dispatch
/// included, so nothing stops a hook arm from calling it -- hook arms do
/// not, by convention. A hook arm consumes the [`Reporter`] the attested
/// peer vouched for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Reporter {
    pid: u32,
    start_identity: u64,
}

impl Reporter {
    /// The journaled process paired with the start identity it reported.
    ///
    /// The parent module's journaled-state reconstructions use this:
    /// forwarded claims, identity pins and marks. It is visible to every
    /// module under `super`, hook dispatch included; hook arms do not call
    /// it, by convention only -- the compiler does not enforce that.
    pub(super) const fn journaled(pid: u32, start_identity: u64) -> Self {
        Self {
            pid,
            start_identity,
        }
    }

    /// Process id of the reporting process.
    pub(super) const fn pid(&self) -> u32 {
        self.pid
    }

    /// Kernel start identity of the reporting process.
    pub(super) const fn start_identity(&self) -> u64 {
        self.start_identity
    }

    /// Whether the journaled `process` is this reporter.
    pub(super) fn is_process(&self, process: &ChildIdentity) -> bool {
        process.pid == self.pid && process.start_identity == self.start_identity.to_string()
    }
}

/// Proof that the kernel peer was attested for the reported process.
///
/// The proof binds the subject's `(pid, start_identity)`, which cannot be
/// reused while the process lives, so checks that consume the proof never need
/// to read the peer live. It is produced only by [`attest_hook_reporter`]; the
/// field stays private so no caller can mint the authority from wire fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AttestedReporter {
    subject: Reporter,
}

impl AttestedReporter {
    /// The `(pid, start_identity)` pair the peer was attested for.
    pub(super) const fn subject(&self) -> Reporter {
        self.subject
    }
}

/// Attests the kernel peer for the reported process, before any state lock.
///
/// The order is the invariant. The first `reverify` sees any hand-off that
/// re-stamped the socket while the request bytes were written. The ancestry
/// walk then binds the live peer to the subject's subtree. The start check
/// pins the vouched-for subject to the claimed `(pid, start_identity)` pair, so
/// a pid reused during the coming lock wait cannot match the proof. The
/// trailing `reverify` closes pid reuse of the peer during the walk itself: if
/// the peer's pid was reused mid-walk, the captured identity no longer matches
/// the live process and the attestation fails.
///
/// # Errors
///
/// Returns the stable rejection reason the caller logs once. A walk failure
/// and a wrong start both map to [`RejectReason::ReportedProcessInvalid`],
/// the existing code for a subject that no longer resolves; a peer outside
/// the subject's subtree maps to [`RejectReason::PeerOutsideSubject`].
pub(super) fn attest_hook_reporter(
    peer: &PeerContext,
    pid: u32,
    start_identity: u64,
) -> Result<AttestedReporter, RejectReason> {
    peer.reverify()?;
    if !peer_vouches_for(peer, pid).map_err(|_error| RejectReason::ReportedProcessInvalid)? {
        return Err(RejectReason::PeerOutsideSubject);
    }
    if process_start(pid).ok() != Some(start_identity) {
        return Err(RejectReason::ReportedProcessInvalid);
    }
    peer.reverify()?;
    Ok(AttestedReporter {
        subject: Reporter {
            pid,
            start_identity,
        },
    })
}

/// Returns whether the connecting peer may speak for the reported process.
///
/// A report is accepted only from the subject itself or from a process it
/// spawned, which is the shape every shipped hook already has: Codex and Claude
/// run their hook as a child of the agent whose id they report, and the pinned
/// Hermes plugin reports from the agent process. Binding a claim to the process
/// that vouches for it keeps an unrelated command in the same terminal from
/// rewriting another process's identity, which matters because the PTY root's
/// environment carries the worker instance id and the private socket path to everything
/// the operator runs.
///
/// The ancestry walk reads live parent links, so the relationship holds only
/// while the chain is alive. A reporter whose intermediate parent has exited is
/// reparented out of the subject's subtree and is rejected, which is the
/// conservative direction and stays distinguishable through its own reason code.
///
/// The stricter `peer == subject` binding belongs to the explicit in-process
/// identity mode in <https://github.com/zajca/pohunek/issues/52>, which can
/// demand it on a wire shape of its own without breaking child hooks. A session
/// whose launch rule is the frozen root already demands it for a report naming
/// the PTY root, in [`super::root_report_from_root`].
fn peer_vouches_for(peer: &PeerContext, subject: u32) -> Result<bool, WorkerError> {
    let peer_pid = peer.identity().pid;
    if peer_pid == subject {
        return Ok(true);
    }
    is_descendant(peer_pid, subject)
}

/// Validates one hook claim under the lock and records why it was rejected.
///
/// Consumes the [`AttestedReporter`] proof taken before the lock: the only
/// remaining check is the state-dependent one against the managed PTY tree.
/// The peer is taken only so a refusal can log the kernel-attested peer id;
/// the proof, not the live peer, decides authority. Emits exactly one
/// payload-free event naming the stable reason.
pub(super) fn hook_claim_valid(
    shared: &Shared,
    operation: &'static str,
    peer: &PeerContext,
    ancestry: AncestryMatcher,
    attested: &AttestedReporter,
    root_pid: u32,
) -> bool {
    let subject = attested.subject();
    if validate_hook_process(ancestry, subject.pid(), subject.start_identity(), root_pid).is_err() {
        super::reject_identity(
            shared,
            operation,
            RejectReason::ReportedProcessInvalid,
            peer,
        );
        return false;
    }
    true
}
