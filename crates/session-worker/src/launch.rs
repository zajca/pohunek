//! Owns deferred launch claims until verification or bounded rejection.

// Rust guideline compliant 2026-09-19

use std::future::Future;
use std::pin::Pin;

use serde::Serialize;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

use crate::journal::{JournalRecord, PendingLaunchClaim, RuntimePhase};
use crate::WorkerError;

/// Verification of one launch claim: `Ok(true)` accepts it, `Ok(false)`
/// refuses it, and an error defers it to a retry. It may inspect processes off
/// the runtime thread before it resolves.
pub(crate) type Verification = Pin<Box<dyn Future<Output = Result<bool, WorkerError>> + Send>>;

/// Launch-specific disposition, separate from acceptance of active identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LaunchClaimStatus {
    Accepted,
    Pending,
    Rejected,
    NotApplicable,
}

/// Records ownership before the caller durably commits and acknowledges it.
pub(crate) async fn submit(
    journal: &mut JournalRecord,
    claim: PendingLaunchClaim,
    capacity: usize,
    mut verify: impl FnMut(&PendingLaunchClaim) -> Verification,
) -> Result<LaunchClaimStatus, WorkerError> {
    if let Some(existing) = journal.launch_identity.as_ref() {
        return Ok(if existing == &claim.identity {
            LaunchClaimStatus::Accepted
        } else {
            LaunchClaimStatus::Rejected
        });
    }
    if let Some(existing) = journal.pending_launch_claims.iter_mut().find(|existing| {
        existing.identity.process == claim.identity.process
            && existing.identity.provider == claim.identity.provider
    }) {
        // A later report cannot replace or extend the first launch claim, but
        // the launch process's latest reference is kept to promote with it.
        existing.note_report(claim.promoted_reference());
        return Ok(
            if existing.retry_pending && existing.identity == claim.identity {
                LaunchClaimStatus::Pending
            } else {
                LaunchClaimStatus::Rejected
            },
        );
    }
    match verify(&claim).await {
        Ok(true) => {
            journal.native_reference_claim = Some(claim.promoted_reference());
            journal.launch_identity = Some(claim.identity);
            journal.pending_launch_claims.clear();
            Ok(LaunchClaimStatus::Accepted)
        }
        outcome => {
            if journal.pending_launch_claims.len() >= capacity {
                return Err(WorkerError::Protocol(
                    "pending launch claim capacity exhausted".to_owned(),
                ));
            }
            let mut claim = claim;
            claim.retry_pending = outcome.is_err();
            journal.pending_launch_claims.push(claim);
            Ok(if outcome.is_err() {
                LaunchClaimStatus::Pending
            } else {
                LaunchClaimStatus::Rejected
            })
        }
    }
}

/// Retries only original, unexpired claims against their complete generations.
/// Returns whether durable state changed; observation errors retain ownership.
pub(crate) async fn retry(
    journal: &mut JournalRecord,
    now: OffsetDateTime,
    mut verify: impl FnMut(&PendingLaunchClaim) -> Verification,
) -> bool {
    let mut changed = false;
    let mut retained = Vec::with_capacity(journal.pending_launch_claims.len());
    for mut claim in std::mem::take(&mut journal.pending_launch_claims) {
        if !claim.retry_pending {
            retained.push(claim);
            continue;
        }
        let current = journal.phase == RuntimePhase::Live
            && journal.worker_instance_id.as_ref() == Some(&claim.worker_instance_id)
            && journal.child.as_ref() == Some(&claim.root)
            && OffsetDateTime::parse(&claim.expires_at, &Rfc3339).is_ok_and(|expiry| expiry > now);
        if !current || journal.launch_identity.is_some() {
            claim.retry_pending = false;
            retained.push(claim);
            changed = true;
            continue;
        }
        match verify(&claim).await {
            Ok(true) => {
                // The verified claim promotes the latest reference its process
                // reported while verification was pending.
                journal.native_reference_claim = Some(claim.promoted_reference());
                journal.launch_identity = Some(claim.identity);
                changed = true;
            }
            Ok(false) => {
                claim.retry_pending = false;
                retained.push(claim);
                changed = true;
            }
            Err(_) => retained.push(claim),
        }
    }
    if journal.launch_identity.is_some() {
        retained.clear();
    }
    journal.pending_launch_claims = retained;
    changed
}

#[cfg(test)]
mod tests {
    use super::{LaunchClaimStatus, Verification};
    use crate::journal::{
        ChildIdentity, JournalRecord, LaunchIdentity, PendingLaunchClaim, RuntimePhase,
    };
    use crate::WorkerError;
    use time::{format_description::well_known::Rfc3339, OffsetDateTime};

    /// Runs `future` to completion; every verification here is already decided.
    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("test runtime")
            .block_on(future)
    }

    /// A verification whose verdict `verify` decides when it is asked.
    fn decided(result: Result<bool, WorkerError>) -> Verification {
        Box::pin(std::future::ready(result))
    }

    fn submit(
        journal: &mut JournalRecord,
        claim: PendingLaunchClaim,
        capacity: usize,
        mut verify: impl FnMut(&PendingLaunchClaim) -> Result<bool, WorkerError>,
    ) -> Result<LaunchClaimStatus, WorkerError> {
        block_on(super::submit(journal, claim, capacity, |claim| {
            decided(verify(claim))
        }))
    }

    fn retry(
        journal: &mut JournalRecord,
        now: OffsetDateTime,
        mut verify: impl FnMut(&PendingLaunchClaim) -> Result<bool, WorkerError>,
    ) -> bool {
        block_on(super::retry(journal, now, |claim| decided(verify(claim))))
    }

    fn fixture() -> (JournalRecord, PendingLaunchClaim, OffsetDateTime) {
        let now = OffsetDateTime::UNIX_EPOCH;
        let root = ChildIdentity {
            pid: 10,
            process_group: 10,
            start_identity: "100".into(),
        };
        let mut journal = JournalRecord::bootstrap(
            "s-1".into(),
            "worker-1".into(),
            crate::test_support::test_origin(),
            1,
            "1".into(),
            "boot-test".into(),
            (1, 1),
            "now".into(),
        );
        journal.phase = RuntimePhase::Live;
        journal.worker_instance_id = Some("runtime-1".into());
        journal.child = Some(root.clone());
        let claim = PendingLaunchClaim {
            retry_pending: true,
            worker_instance_id: "runtime-1".into(),
            root: root.clone(),
            identity: LaunchIdentity {
                provider: "claude".into(),
                process: root,
                reference_kind: "id".into(),
                native_reference: "first-reference".into(),
            },
            expires_at: (now + time::Duration::seconds(60))
                .format(&Rfc3339)
                .unwrap(),
            sequence: 0,
            latest_reference: None,
        };
        (journal, claim, now)
    }

    fn unavailable(_: &PendingLaunchClaim) -> Result<bool, WorkerError> {
        Err(WorkerError::Protocol("transient inspection failure".into()))
    }

    #[test]
    fn transient_error_retains_original_claim_until_later_success() {
        let (mut journal, claim, now) = fixture();
        assert_eq!(
            submit(&mut journal, claim.clone(), 1, unavailable).unwrap(),
            LaunchClaimStatus::Pending
        );
        assert!(journal.launch_identity.is_none());
        // The durable representation contains the full retry input, not an active-report pointer.
        let mut journal: JournalRecord =
            serde_json::from_slice(&serde_json::to_vec(&journal).unwrap()).unwrap();
        assert!(!retry(&mut journal, now, unavailable));
        let mut later = claim.clone();
        later.identity.native_reference = "later-reference".into();
        assert_eq!(
            submit(&mut journal, later.clone(), 1, |_| panic!(
                "must not replace pending claim"
            ))
            .unwrap(),
            LaunchClaimStatus::Rejected
        );
        assert!(retry(&mut journal, now, |pending| {
            assert_eq!(pending, &claim);
            Ok(true)
        }));
        assert_eq!(journal.launch_identity, Some(claim.identity));
        assert!(journal.pending_launch_claims.is_empty());
        assert_eq!(
            submit(&mut journal, later, 1, |_| panic!(
                "immutable launch must not be reprobed"
            ))
            .unwrap(),
            LaunchClaimStatus::Rejected
        );
    }

    #[test]
    fn the_latest_reference_reported_while_verification_is_pending_is_promoted_with_the_claim() {
        let (mut journal, claim, now) = fixture();
        assert_eq!(
            submit(&mut journal, claim.clone(), 1, unavailable).unwrap(),
            LaunchClaimStatus::Pending
        );
        let report = |sequence: u64, reference: &str| {
            let mut later = claim.clone();
            later.sequence = sequence;
            later.identity.native_reference = reference.into();
            later
        };
        // A switch while pending, an older number arriving late, and a release
        // of the active claim in between: only the newest reference survives.
        submit(&mut journal, report(5, "switched"), 1, unavailable).unwrap();
        submit(&mut journal, report(3, "older"), 1, unavailable).unwrap();
        journal.active_identity = None;

        assert!(retry(&mut journal, now, |_| Ok(true)));
        let promoted = journal.native_reference_claim.expect("promoted reference");
        assert_eq!(
            (promoted.native_reference.as_str(), promoted.sequence),
            ("switched", 5)
        );
        assert_eq!(
            journal
                .launch_identity
                .expect("launch identity")
                .native_reference,
            "first-reference",
            "the launch identity stays the first claim"
        );
    }

    #[test]
    fn a_report_of_another_process_never_becomes_the_pending_reference() {
        let (mut journal, claim, now) = fixture();
        submit(&mut journal, claim.clone(), 2, unavailable).unwrap();
        let mut nested = claim;
        nested.identity.process = crate::journal::ChildIdentity {
            pid: 99,
            process_group: 10,
            start_identity: "990".into(),
        };
        nested.identity.native_reference = "nested-reference".into();
        nested.sequence = 9;
        submit(&mut journal, nested, 2, unavailable).unwrap();

        assert!(retry(&mut journal, now, |pending| {
            Ok(pending.identity.native_reference == "first-reference")
        }));
        assert_eq!(
            journal
                .native_reference_claim
                .expect("promoted reference")
                .native_reference,
            "first-reference"
        );
    }

    #[test]
    fn a_refused_child_claim_leaves_the_pending_parent_claim_and_reference_untouched() {
        let (mut journal, claim, now) = fixture();
        submit(&mut journal, claim.clone(), 3, unavailable).unwrap();
        let mut child = claim.clone();
        child.identity.process = crate::journal::ChildIdentity {
            pid: 99,
            process_group: 10,
            start_identity: "990".into(),
        };
        child.identity.native_reference = "child-reference".into();
        child.sequence = 4;
        assert_eq!(
            submit(&mut journal, child, 3, |_| Ok(false)).unwrap(),
            LaunchClaimStatus::Rejected
        );
        assert!(journal.launch_identity.is_none());
        assert!(journal.native_reference_claim.is_none());
        assert_eq!(journal.pending_launch_claims[0], claim);

        assert!(retry(&mut journal, now, |pending| Ok(pending
            .identity
            .process
            .pid
            == 10)));
        assert_eq!(
            journal
                .launch_identity
                .expect("launch identity")
                .native_reference,
            "first-reference"
        );
    }

    #[test]
    fn expiration_runtime_and_root_changes_reject_without_inspection() {
        for mutation in 0..4 {
            let (mut journal, claim, now) = fixture();
            submit(&mut journal, claim, 1, unavailable).unwrap();
            match mutation {
                0 => journal.pending_launch_claims[0].expires_at = now.format(&Rfc3339).unwrap(),
                1 => journal.worker_instance_id = Some("replacement".into()),
                2 => journal.child.as_mut().unwrap().start_identity = "101".into(),
                3 => journal.phase = RuntimePhase::Terminal,
                _ => unreachable!(),
            }
            assert!(retry(&mut journal, now, |_| panic!(
                "stale claim must not be inspected"
            )));
            assert!(journal.launch_identity.is_none());
            assert!(!journal.pending_launch_claims[0].retry_pending);
        }
    }

    #[test]
    fn rejected_generation_or_authorization_cannot_become_launch() {
        let (mut journal, claim, now) = fixture();
        submit(&mut journal, claim.clone(), 1, unavailable).unwrap();
        assert!(retry(&mut journal, now, |_| Ok(false)));
        assert!(journal.launch_identity.is_none());
        assert!(!journal.pending_launch_claims[0].retry_pending);
        let mut replacement = claim;
        replacement.identity.native_reference = "replacement".into();
        assert_eq!(
            submit(&mut journal, replacement, 1, |_| panic!(
                "rejection fence must remain final"
            ))
            .unwrap(),
            LaunchClaimStatus::Rejected
        );
    }

    #[test]
    fn immediate_rejection_persists_an_immutable_fence() {
        let (mut journal, claim, now) = fixture();
        assert_eq!(
            submit(&mut journal, claim.clone(), 1, |_| Ok(false)).unwrap(),
            LaunchClaimStatus::Rejected
        );
        assert_eq!(journal.pending_launch_claims.len(), 1);
        assert!(!journal.pending_launch_claims[0].retry_pending);

        let mut journal: JournalRecord =
            serde_json::from_slice(&serde_json::to_vec(&journal).unwrap()).unwrap();
        assert!(!retry(&mut journal, now, |_| panic!(
            "rejection fence must not be retried"
        )));
        for reference in ["first-reference", "replacement-reference"] {
            let mut later = claim.clone();
            later.identity.native_reference = reference.into();
            assert_eq!(
                submit(&mut journal, later, 1, |_| panic!(
                    "rejection fence must not be reprobed"
                ))
                .unwrap(),
                LaunchClaimStatus::Rejected
            );
        }
        assert_eq!(
            journal.pending_launch_claims,
            vec![PendingLaunchClaim {
                retry_pending: false,
                ..claim
            }]
        );
    }

    #[test]
    fn duplicate_does_not_extend_expiry_and_capacity_fails_before_acknowledgment() {
        let (mut journal, claim, _) = fixture();
        submit(&mut journal, claim.clone(), 1, unavailable).unwrap();
        let mut duplicate = claim.clone();
        duplicate.expires_at = "later".into();
        assert_eq!(
            submit(&mut journal, duplicate, 1, |_| panic!("already owned")).unwrap(),
            LaunchClaimStatus::Pending
        );
        assert_eq!(journal.pending_launch_claims, vec![claim.clone()]);
        let mut other = claim;
        other.identity.process.pid += 1;
        let error = submit(&mut journal, other, 1, unavailable).unwrap_err();
        assert!(error.to_string().contains("capacity exhausted"));
        assert_eq!(journal.pending_launch_claims.len(), 1);
    }

    #[test]
    fn immediate_rejection_capacity_failure_leaves_the_journal_unchanged() {
        let (mut journal, first, _) = fixture();
        assert_eq!(
            submit(&mut journal, first.clone(), 1, |_| Ok(false)).unwrap(),
            LaunchClaimStatus::Rejected
        );
        let before = journal.clone();
        let mut second = first;
        second.identity.process.pid += 1;
        let error = submit(&mut journal, second, 1, |_| Ok(false)).unwrap_err();
        assert!(error.to_string().contains("capacity exhausted"));
        assert_eq!(journal, before);
    }
}
