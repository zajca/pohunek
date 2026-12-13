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

use pohunek_platform::process::{
    HostInspector as PlatformHostInspector, ProcessIdentity as PlatformProcessIdentity,
    ProcessInspector as PlatformProcessInspector,
};

use super::{is_descendant, process_start, validate_hook_process, LaunchIdentity, Shared};
use crate::identity::{PeerContext, RejectReason};
use crate::journal::ChildIdentity;
use crate::{ProcessIdentity, WorkerError};

/// The agent process a kernel peer was attested for.
///
/// This type is built in this module only, by [`attest_hook_reporter`],
/// after the peer checks pass; the fields stay private and there is no
/// other constructor in the crate, so no code outside the attestation can
/// produce a `Reporter` from a reported pid and start identity. Hook
/// authorization consumes a `Reporter` only as the subject of an
/// [`AttestedReporter`] proof. Reconstructions of journaled state use the
/// separate [`JournaledReporter`] type, which the authorization paths do
/// not accept and which cannot be converted back into a `Reporter`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Reporter {
    pid: u32,
    start_identity: u64,
}

impl Reporter {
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

/// A process reconstructed from journaled or forwarded state, not attested.
///
/// Forwarded daemon claims, identity pins and marks, and stored subagent
/// evidence name their process with this type. It is deliberately not a
/// `Reporter`: no hook authorization path accepts it, and there is no
/// conversion from it back to `Reporter` or [`AttestedReporter`], so
/// journaled state alone can never authorize a hook claim. The one-way
/// conversion from an attested `Reporter` exists so that, after
/// attestation, a hook path can store its subject in the marks and
/// evidence keyed by this type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct JournaledReporter {
    pid: u32,
    start_identity: u64,
}

impl JournaledReporter {
    /// The process identified by this pid and start identity pair.
    pub(super) const fn new(pid: u32, start_identity: u64) -> Self {
        Self {
            pid,
            start_identity,
        }
    }

    /// Process id of the journaled process.
    pub(super) const fn pid(&self) -> u32 {
        self.pid
    }

    /// Kernel start identity of the journaled process.
    pub(super) const fn start_identity(&self) -> u64 {
        self.start_identity
    }

    /// Whether the journaled `process` is this reporter.
    pub(super) fn is_process(&self, process: &ChildIdentity) -> bool {
        process.pid == self.pid && process.start_identity == self.start_identity.to_string()
    }
}

impl From<Reporter> for JournaledReporter {
    /// The journaled form of an attested reporter, for marks and evidence.
    fn from(reporter: Reporter) -> Self {
        Self {
            pid: reporter.pid,
            start_identity: reporter.start_identity,
        }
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

/// The processes whose identity marks are pinned: the PTY root and, once
/// established, the launch process.
pub(super) fn identity_pins(
    root: &ProcessIdentity,
    launch: Option<&LaunchIdentity>,
) -> Vec<JournaledReporter> {
    [
        Some((root.pid, root.start_identity.as_str())),
        launch.map(|launch| (launch.process.pid, launch.process.start_identity.as_str())),
    ]
    .into_iter()
    .flatten()
    .filter_map(|(pid, start_identity)| {
        start_identity
            .parse()
            .ok()
            .map(|start_identity| JournaledReporter::new(pid, start_identity))
    })
    .collect()
}

/// Whether `reporter` has exited, or its pid names a different process.
///
/// An exited process its parent has not reaped yet keeps its identity but
/// can never report again, so it counts as exited. A failed inspection counts
/// as alive, so an uncertain answer keeps the mark.
pub(super) fn reporter_exited(reporter: JournaledReporter) -> bool {
    let identity = PlatformProcessIdentity {
        pid: reporter.pid(),
        start_identity: pohunek_platform::process::StartIdentity::new(reporter.start_identity()),
    };
    match PlatformHostInspector::new().is_running(identity) {
        Ok(running) => !running,
        Err(_error) => false,
    }
}
