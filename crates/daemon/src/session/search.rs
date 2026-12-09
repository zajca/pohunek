//! Bounded fan-out search across sessions' retained output rings.

use std::time::Duration;

use futures::StreamExt;
use protocol::{
    ErrorClass, OutputOffset, ProtocolError, SessionId, SessionSearchHit, SessionSearchParams,
    SessionSearchResult, SessionSearchSkip, SessionSearchSkipReason,
};

use super::{RuntimeHandle, SessionRegistry, WorkerError};
use crate::runtime::SearchedOutput;
use crate::session::observation::ManagedSession;

/// How many session scans one `session.search` runs at once.
///
/// Eight scans keep one call responsive without saturating the host: each scan
/// is a bounded CPU burst on the session's own worker, and the deadline, not
/// the concurrency, bounds the total.
const SEARCH_FANOUT_CONCURRENCY: usize = 8;

// The search limits are declared once per crate that owns a side of the
// contract: the public protocol's client-facing ceilings and the worker
// protocol's worker-facing ones. These assertions keep the declarations equal,
// so one side cannot drift from the other.
const _: () = assert!(
    protocol::MAX_SESSION_SEARCH_EXCERPT_BYTES
        == pohunek_worker_protocol::OUTPUT_SEARCH_EXCERPT_BYTES,
    "excerpt byte limit drifted between the protocol and worker protocol"
);
const _: () = assert!(
    protocol::MAX_SESSION_SEARCH_PATTERN_BYTES
        == pohunek_worker_protocol::OUTPUT_SEARCH_PATTERN_BYTES,
    "pattern byte limit drifted between the protocol and worker protocol"
);
const _: () = assert!(
    protocol::MAX_SESSION_SEARCH_HITS == pohunek_worker_protocol::OUTPUT_SEARCH_MAX_HITS,
    "hit cap ceiling drifted between the protocol and worker protocol"
);
const _: () = assert!(
    protocol::SESSION_SEARCH_REGEX_SIZE_LIMIT
        == pohunek_worker_protocol::OUTPUT_SEARCH_REGEX_SIZE_LIMIT,
    "regex size limit drifted between the protocol and worker protocol"
);

/// One resolved scan target.
struct SearchTarget {
    session_id: SessionId,
    managed: ManagedSession,
}

impl SessionRegistry {
    /// Search the retained output rings of the selected sessions.
    ///
    /// An empty target list searches every live managed session in id order.
    /// The pattern is compiled here first, so an invalid regex fails with the
    /// typed error before any session is scanned. Each scan runs on the
    /// session's own worker with the remaining call deadline; a scan that
    /// fails, belongs to a replaced runtime, or belongs to a worker that does
    /// not serve search is skipped, never fatal to the call. A daemon
    /// shutdown that starts during the call fails it with
    /// `daemon_shutting_down`. Once the overall hit cap is full, no further
    /// scan is started.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::session_search_pattern_invalid`] for a pattern
    /// that does not compile, and a per-target error for an explicitly named
    /// session that has no live managed runtime.
    pub async fn search(
        &self,
        params: &SessionSearchParams,
    ) -> Result<SessionSearchResult, ProtocolError> {
        let regex = regex::bytes::RegexBuilder::new(params.pattern())
            .size_limit(protocol::SESSION_SEARCH_REGEX_SIZE_LIMIT)
            .build()
            .map_err(|error| ProtocolError::session_search_pattern_invalid(error.to_string()))?;
        let per_session_cap = params
            .max_hits_per_session()
            .unwrap_or(protocol::DEFAULT_SESSION_SEARCH_MAX_HITS_PER_SESSION);
        let total_cap = params
            .max_hits()
            .unwrap_or(protocol::DEFAULT_SESSION_SEARCH_MAX_HITS);
        let timeout_ms = params
            .timeout_ms()
            .unwrap_or(protocol::DEFAULT_SESSION_SEARCH_TIMEOUT_MS);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(u64::from(timeout_ms));

        let targets = self.resolve_search_targets(params).await?;
        let fan_out =
            run_scans(self, targets, &regex, per_session_cap, total_cap, deadline).await?;

        // `buffer_unordered` yields scans in completion order; the result is
        // promised in session-id order, then offset order.
        let mut hits = fan_out.hits;
        hits.sort_by(|left, right| {
            left.session_id
                .0
                .cmp(&right.session_id.0)
                .then_with(|| left.offset.cmp(&right.offset))
        });

        let mut result = SessionSearchResult::new(
            hits,
            fan_out.sessions_searched,
            fan_out.skipped,
            fan_out.sessions_with_more,
            fan_out.total_cap_hit,
            fan_out.deadline_hit,
        )
        .map_err(|_error| {
            ProtocolError::daemon_internal_error(
                "a session search result failed its own validation",
            )
        })?;
        // Enforce the serialized result bound: drop whole hits from the end
        // until the result fits, and record the truncation like the hit caps.
        while serde_json::to_vec(&result)
            .is_ok_and(|bytes| bytes.len() > protocol::MAX_SESSION_SEARCH_RESULT_BYTES)
        {
            let Some(hit) = result.hits.pop() else {
                break;
            };
            result.total_cap_hit = true;
            if !result.sessions_with_more.contains(&hit.session_id) {
                result.sessions_with_more.push(hit.session_id);
            }
        }
        Ok(result)
    }

    /// Resolves the sessions one search scans, in id order.
    ///
    /// An explicit target must resolve to a live managed runtime, exactly like
    /// `session.output`; the default set never contains a session the call
    /// could not scan.
    async fn resolve_search_targets(
        &self,
        params: &SessionSearchParams,
    ) -> Result<Vec<SearchTarget>, ProtocolError> {
        if params.session_ids().is_empty() {
            let sessions = self.inner.sessions.write().await;
            let mut targets = Vec::new();
            for (id, entry) in sessions.iter() {
                let RuntimeHandle::Worker(worker) = &entry.runtime else {
                    continue;
                };
                let Some(runtime) = entry
                    .info
                    .runtime
                    .as_ref()
                    .filter(|runtime| runtime.state == protocol::RuntimeState::Live)
                else {
                    continue;
                };
                let (Some(worker_id), Some(worker_instance_id)) = (
                    runtime.worker_id.clone(),
                    runtime.worker_instance_id.clone(),
                ) else {
                    continue;
                };
                targets.push(SearchTarget {
                    session_id: id.clone(),
                    managed: ManagedSession {
                        worker: worker.clone(),
                        worker_id,
                        worker_instance_id,
                        runtime_generation: runtime.runtime_generation,
                    },
                });
            }
            targets.sort_by(|left, right| left.session_id.0.cmp(&right.session_id.0));
            return Ok(targets);
        }
        let mut targets = Vec::with_capacity(params.session_ids().len());
        for id in params.session_ids() {
            targets.push(SearchTarget {
                session_id: id.clone(),
                managed: self.managed_session(id).await?,
            });
        }
        Ok(targets)
    }
}

/// The result of one session's scan, already classified for aggregation.
struct ScanOutcome {
    /// Session the scan covered.
    session_id: SessionId,
    /// Matches in offset order.
    hits: Vec<SessionSearchHit>,
    /// Why the scan contributed nothing, when it did not run.
    skip: Option<SessionSearchSkip>,
    /// Whether the ring may hold more matches than reported.
    may_have_more: bool,
    /// Whether the scan stopped at its deadline before the ring end.
    deadline_hit: bool,
}

/// The aggregated fan-out of one `session.search`, before result assembly.
struct FanOut {
    /// Matches in completion order.
    hits: Vec<SessionSearchHit>,
    /// Number of target sessions actually scanned.
    sessions_searched: u32,
    /// Targets that contributed no hits for a stated reason.
    skipped: Vec<SessionSearchSkip>,
    /// Sessions whose ring may hold more matches than reported.
    sessions_with_more: Vec<SessionId>,
    /// Whether the overall hit cap stopped the fan-out.
    total_cap_hit: bool,
    /// Whether the deadline ended some session's scan.
    deadline_hit: bool,
}

/// Runs the bounded fan-out over `targets` and aggregates every outcome.
///
/// Each target is dispatched with the deadline still remaining, computed when
/// the fan-out actually starts the scan. A target whose dispatch would begin
/// after the deadline is reported as deadline-truncated, so the worker never
/// receives the zero deadline it would refuse as a scan failure.
async fn run_scans(
    registry: &SessionRegistry,
    targets: Vec<SearchTarget>,
    regex: &regex::bytes::Regex,
    per_session_cap: u32,
    total_cap: u32,
    deadline: tokio::time::Instant,
) -> Result<FanOut, ProtocolError> {
    let target_ids: Vec<SessionId> = targets
        .iter()
        .map(|target| target.session_id.clone())
        .collect();
    let mut hits = Vec::new();
    let mut sessions_searched = 0u32;
    let mut skipped = Vec::new();
    let mut sessions_with_more = Vec::new();
    let mut deadline_hit = false;
    let mut total_cap_hit = false;
    let mut cap_truncated = false;
    let mut processed: Vec<SessionId> = Vec::with_capacity(target_ids.len());

    let mut scans = futures::stream::iter(targets)
        .map(|target| {
            let pattern = regex.as_str();
            async move {
                let remaining_ms = u64::try_from(
                    deadline
                        .saturating_duration_since(tokio::time::Instant::now())
                        .as_millis(),
                )
                .unwrap_or(0);
                if remaining_ms == 0 {
                    // The deadline passed before this scan could start, so no
                    // scan is attempted and the worker never receives the zero
                    // deadline it would refuse as a scan failure.
                    Ok(ScanOutcome {
                        session_id: target.session_id.clone(),
                        hits: Vec::new(),
                        skip: Some(SessionSearchSkip {
                            session_id: target.session_id.clone(),
                            reason: SessionSearchSkipReason::DeadlineTruncated,
                        }),
                        may_have_more: false,
                        deadline_hit: true,
                    })
                } else {
                    scan_one(
                        registry,
                        target,
                        pattern,
                        per_session_cap,
                        Duration::from_millis(remaining_ms),
                    )
                    .await
                }
            }
        })
        .buffer_unordered(SEARCH_FANOUT_CONCURRENCY);
    while let Some(outcome) = scans.next().await {
        let outcome = match outcome {
            Ok(outcome) => outcome,
            // The one failure scan_one reports is daemon shutdown; the
            // documented answer for a shutdown during the call is the
            // `daemon_shutting_down` error, so the call fails instead of
            // returning a partial result.
            Err(error) => return Err(error),
        };
        processed.push(outcome.session_id.clone());
        if let Some(skip) = outcome.skip {
            skipped.push(skip);
        } else {
            sessions_searched += 1;
        }
        if outcome.may_have_more {
            sessions_with_more.push(outcome.session_id.clone());
        }
        if outcome.deadline_hit {
            deadline_hit = true;
        }
        for hit in outcome.hits {
            if hits.len() >= usize::try_from(total_cap).unwrap_or(usize::MAX) {
                total_cap_hit = true;
                // This hit and everything after it belongs to this
                // session but no longer fits the result.
                cap_truncated = true;
                break;
            }
            hits.push(hit);
        }
        if total_cap_hit {
            if cap_truncated && !sessions_with_more.contains(&outcome.session_id) {
                // The session's hit list was cut short by the overall
                // cap; record it so the caller knows its ring may hold
                // more matches than reported.
                sessions_with_more.push(outcome.session_id);
            }
            // Bounded work: stop starting scans once the result is full.
            break;
        }
    }
    // Targets the overall-cap break left unstarted (or still in flight when it
    // dropped them) are reported as possibly holding more matches, so they
    // appear in no other list but are not invisible either.
    for id in &target_ids {
        if !processed.contains(id) && !sessions_with_more.contains(id) {
            sessions_with_more.push(id.clone());
        }
    }
    Ok(FanOut {
        hits,
        sessions_searched,
        skipped,
        sessions_with_more,
        total_cap_hit,
        deadline_hit,
    })
}

/// Runs one session's scan and verifies the runtime still owns the ring.
///
/// The only error this reports is daemon shutdown, which ends the call; every
/// other scan failure becomes a classified skip.
async fn scan_one(
    registry: &SessionRegistry,
    target: SearchTarget,
    pattern: &str,
    per_session_cap: u32,
    remaining: Duration,
) -> Result<ScanOutcome, ProtocolError> {
    let SearchTarget {
        session_id,
        managed,
    } = &target;
    let scan = managed.worker.search_output(
        pattern,
        per_session_cap,
        u64::try_from(remaining.as_millis()).unwrap_or(0),
    );
    let searched = tokio::select! {
        biased;
        () = registry.inner.daemon_shutdown.cancelled() => {
            return Err(ProtocolError::new(
                ErrorClass::Daemon,
                "daemon_shutting_down",
                "daemon shutdown cancelled the bounded session search",
                None,
            ));
        }
        searched = scan => searched,
    };
    let searched = match searched {
        Ok(searched) => searched,
        Err(WorkerError::SearchUnsupported { .. }) => {
            return Ok(skipped(
                session_id,
                SessionSearchSkipReason::SearchUnsupported,
            ));
        }
        Err(error) => {
            tracing::warn!(
                session_id = %session_id.0,
                error = %error,
                "session output search scan failed; the session is skipped"
            );
            return Ok(skipped(session_id, SessionSearchSkipReason::ScanFailed));
        }
    };
    if registry
        .verify_managed_identity(session_id, managed)
        .await
        .is_err()
    {
        // The runtime was replaced while it was scanned; its partial hits
        // cannot be trusted and are dropped.
        return Ok(skipped(session_id, SessionSearchSkipReason::RuntimeChanged));
    }
    Ok(classified(session_id, searched))
}

/// Builds the outcome of a completed scan.
#[expect(
    clippy::needless_pass_by_value,
    reason = "the searched output is consumed field by field; ownership keeps the caller simple"
)]
fn classified(session_id: &SessionId, searched: SearchedOutput) -> ScanOutcome {
    let hits = searched
        .hits
        .iter()
        .map(|hit| SessionSearchHit {
            session_id: session_id.clone(),
            offset: OutputOffset::new(hit.offset),
            line_start: OutputOffset::new(hit.line_start),
            line_end: OutputOffset::new(hit.line_end),
            excerpt: hit.excerpt.clone(),
        })
        .collect();
    ScanOutcome {
        session_id: session_id.clone(),
        hits,
        skip: None,
        may_have_more: !searched.complete,
        deadline_hit: searched.deadline_hit,
    }
}

/// Builds the outcome of a scan that contributed nothing.
fn skipped(session_id: &SessionId, reason: SessionSearchSkipReason) -> ScanOutcome {
    ScanOutcome {
        session_id: session_id.clone(),
        hits: Vec::new(),
        skip: Some(SessionSearchSkip {
            session_id: session_id.clone(),
            reason,
        }),
        may_have_more: false,
        deadline_hit: false,
    }
}
