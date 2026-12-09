//! Verifies launch identity claims against the session's frozen launch rule.
//!
//! Every rule inspects live processes, and the frozen-root rule also re-reads
//! the frozen entrypoint files; the inspection runs on the blocking pool so the
//! worker's single runtime thread keeps relaying output and serving every
//! request that does not wait for the session state lock meanwhile.

// Rust guideline compliant 2026-12-09

use std::sync::Arc;

use pohunek_platform::process::{
    HostInspector, ProcessIdentity as OsProcessIdentity, ProcessInspector, StartIdentity,
};

use super::{
    designated_launch_process_with, is_provider_child_of_launch, reject_launch, ChildIdentity,
    FrozenEntrypoint, LaunchRefusal, LaunchRule, LaunchVerdict, PendingLaunchClaim, Shared,
    WorkerError,
};
use crate::launch::Verification;

/// Verifies `claim` against the session's frozen launch rule and logs a
/// refusal.
///
/// The inspection reads the process table and the frozen entrypoint files, so
/// it runs on the blocking pool: on the worker's only runtime thread it would
/// stall every stream and request the session serves. A worker that froze no
/// rule refuses every claim rather than fall back to a looser rule.
pub(super) fn verify_launch_claim(shared: Arc<Shared>, claim: PendingLaunchClaim) -> Verification {
    Box::pin(async move {
        let pid = claim.identity.process.pid;
        if shared.launch_rule.get().is_none() {
            reject_launch(&shared, None, LaunchRefusal::NoRuleFrozen, pid);
            return Ok(false);
        }
        let inspected = Arc::clone(&shared);
        let verdict = match tokio::task::spawn_blocking(move || {
            let rule = inspected
                .launch_rule
                .get()
                .expect("the launch rule is frozen once");
            verify_launch_claim_with_rule(&HostInspector::new(), &claim, rule)
        })
        .await
        {
            Ok(verdict) => verdict?,
            Err(join) if join.is_panic() => std::panic::resume_unwind(join.into_panic()),
            Err(join) => {
                return Err(WorkerError::Protocol(format!(
                    "launch claim verification did not finish: {join}"
                )))
            }
        };
        if let Err(reason) = verdict {
            reject_launch(&shared, shared.launch_rule.get(), reason, pid);
        }
        Ok(verdict.is_ok())
    })
}

#[cfg(test)]
pub(super) fn verify_launch_claim_with(
    inspector: &dyn ProcessInspector,
    claim: &PendingLaunchClaim,
) -> Result<bool, WorkerError> {
    verify_launch_claim_with_rule(inspector, claim, &LaunchRule::NamedForProvider)
        .map(|verdict| verdict.is_ok())
}

fn verify_launch_claim_with_rule(
    inspector: &dyn ProcessInspector,
    claim: &PendingLaunchClaim,
    rule: &LaunchRule,
) -> Result<LaunchVerdict, WorkerError> {
    match rule {
        LaunchRule::NamedForProvider => verify_named_launch_claim(inspector, claim),
        LaunchRule::FrozenRoot(entrypoint) => {
            verify_frozen_root_claim(inspector, claim, entrypoint.as_deref())
        }
        LaunchRule::RootInProcess => verify_root_in_process_claim(inspector, claim),
    }
}

/// The claim's root and reporting process, when both still have the exact
/// generation the claim recorded.
fn live_claim_processes(
    inspector: &dyn ProcessInspector,
    claim: &PendingLaunchClaim,
) -> Result<Result<(OsProcessIdentity, OsProcessIdentity), LaunchRefusal>, WorkerError> {
    let exact_identity = |process: &ChildIdentity| -> Result<OsProcessIdentity, WorkerError> {
        Ok(OsProcessIdentity {
            pid: process.pid,
            start_identity: process
                .start_identity
                .parse::<StartIdentity>()
                .map_err(|error| WorkerError::Protocol(error.to_string()))?,
        })
    };
    let root = exact_identity(&claim.root)?;
    let candidate = exact_identity(&claim.identity.process)?;
    for expected in [root, candidate] {
        match inspector.identity(expected.pid) {
            Ok(Some(current)) if current == expected => {}
            Ok(None) => return Ok(Err(LaunchRefusal::ProcessGone)),
            Ok(Some(_)) | Err(pohunek_platform::process::Error::Race { .. }) => {
                return Ok(Err(LaunchRefusal::GenerationChanged));
            }
            Err(error) => return Err(WorkerError::Protocol(error.to_string())),
        }
    }
    Ok(Ok((root, candidate)))
}

/// Verifies a claim under [`LaunchProcess::NamedForProvider`](super::LaunchProcess::NamedForProvider).
fn verify_named_launch_claim(
    inspector: &dyn ProcessInspector,
    claim: &PendingLaunchClaim,
) -> Result<LaunchVerdict, WorkerError> {
    let (root, candidate) = match live_claim_processes(inspector, claim)? {
        Ok(processes) => processes,
        Err(reason) => return Ok(Err(reason)),
    };
    // This probe also rechecks root/candidate generations after executable and
    // ancestry inspection. The stored PID alone never authorizes a retry.
    let provider = &claim.identity.provider;
    let Some(designated) = designated_launch_process_with(inspector, root, provider)? else {
        return Ok(Err(LaunchRefusal::NoLaunchProcess));
    };
    if designated.pid == candidate.pid
        && designated.start_identity.to_string() == candidate.start_identity.to_string()
    {
        return Ok(Ok(()));
    }
    Ok(
        if is_provider_child_of_launch(inspector, candidate, &designated, provider)? {
            Ok(())
        } else {
            Err(LaunchRefusal::NotLaunchProcess)
        },
    )
}

/// Verifies a claim under [`LaunchProcess::FrozenRootEntrypoint`](super::LaunchProcess::FrozenRootEntrypoint).
///
/// Only the PTY root qualifies, and only while its command line is the frozen
/// argv, its executable is the frozen image, and the frozen files are
/// unchanged. Without a frozen entrypoint no claim qualifies. That the kernel
/// peer filing the report is the root itself is checked when the report is
/// received, by [`root_report_from_root`](super::root_report_from_root).
fn verify_frozen_root_claim(
    inspector: &dyn ProcessInspector,
    claim: &PendingLaunchClaim,
    entrypoint: Option<&FrozenEntrypoint>,
) -> Result<LaunchVerdict, WorkerError> {
    let inspection =
        |error: pohunek_platform::process::Error| WorkerError::Protocol(error.to_string());
    // A non-root claim is refused before any process or file inspection.
    if claim.identity.process.pid != claim.root.pid {
        return Ok(Err(LaunchRefusal::NotRootProcess));
    }
    let Some(entrypoint) = entrypoint else {
        return Ok(Err(LaunchRefusal::NoFrozenEntrypoint));
    };
    let (root, candidate) = match live_claim_processes(inspector, claim)? {
        Ok(processes) => processes,
        Err(reason) => return Ok(Err(reason)),
    };
    if candidate != root {
        return Ok(Err(LaunchRefusal::NotRootProcess));
    }
    let Some(fact) = inspector.process(root.pid).map_err(inspection)? else {
        return Ok(Err(LaunchRefusal::ProcessGone));
    };
    if fact.identity() != root {
        return Ok(Err(LaunchRefusal::GenerationChanged));
    }
    if fact.cmdline != entrypoint.argv {
        return Ok(Err(LaunchRefusal::CmdlineMismatch));
    }
    let executable = inspector.executable(root.pid).map_err(inspection)?;
    if executable.as_deref() != Some(entrypoint.image().canonical_path.as_path()) {
        return Ok(Err(LaunchRefusal::ImageMismatch));
    }
    if !entrypoint.unchanged() {
        return Ok(Err(LaunchRefusal::EntrypointChanged));
    }
    // The generation is rechecked last, so a root that exited and whose PID
    // was reused during inspection fails closed.
    Ok(match inspector.identity(root.pid).map_err(inspection)? {
        Some(current) if current == root => Ok(()),
        Some(_) => Err(LaunchRefusal::GenerationChanged),
        None => Err(LaunchRefusal::ProcessGone),
    })
}

/// Verifies a claim under [`LaunchProcess::RootInProcess`](super::LaunchProcess::RootInProcess).
///
/// Only the PTY root qualifies, and only while it still has the generation the
/// worker started: the pid and kernel start identity of the journaled child.
/// The rule pins no image or command line, because the runtime it serves
/// cannot be recognized by either; that the kernel peer filing the report is
/// the root itself is checked when the report is received, by
/// [`root_report_from_root`](super::root_report_from_root).
fn verify_root_in_process_claim(
    inspector: &dyn ProcessInspector,
    claim: &PendingLaunchClaim,
) -> Result<LaunchVerdict, WorkerError> {
    // A non-root claim is refused before any process inspection.
    if claim.identity.process.pid != claim.root.pid {
        return Ok(Err(LaunchRefusal::NotRootProcess));
    }
    let (root, candidate) = match live_claim_processes(inspector, claim)? {
        Ok(processes) => processes,
        Err(reason) => return Ok(Err(reason)),
    };
    if candidate != root {
        return Ok(Err(LaunchRefusal::NotRootProcess));
    }
    // The generation is rechecked last, so a root that exited and whose PID
    // was reused during inspection fails closed. A probe the kernel cannot
    // answer is the same generation change `live_claim_processes` reports, so
    // both halves of the rule give one reason.
    let verdict = match inspector.identity(root.pid) {
        Ok(Some(current)) if current == root => Ok(()),
        Ok(Some(_)) | Err(pohunek_platform::process::Error::Race { .. }) => {
            Err(LaunchRefusal::GenerationChanged)
        }
        Ok(None) => Err(LaunchRefusal::ProcessGone),
        Err(error) => return Err(WorkerError::Protocol(error.to_string())),
    };
    Ok(verdict)
}
