//! Arbitration of the manifest screen winner with the held program-status
//! record, and the context pieces the winner is computed from.

use pohunek_terminal::{
    lines, BlockedKind as RecordKind, ProgramState, ProgramStatusRecord, ScreenObservation,
};
use protocol::{AgentActivity, AgentErrorClass, AgentErrorCondition, BlockedKind, StateSource};

use super::classify_provider_error;
use super::machine::ActivityEvidence;
use super::manifest::{Manifest, ManifestRegion};
use super::screen_context::{match_context_for, ScreenRows};

/// Sequence points of the latest arrival of the title and of the screen text.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct Arrivals {
    pub(super) title: u64,
    pub(super) screen: u64,
}

/// What the program-status layer tells a manifest match.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct RecordGate {
    /// A record is held, which enables the rules that override it.
    pub(super) held: bool,
    /// The release gate is open, which skips the `below_authority` rules.
    pub(super) authority_open: bool,
}

/// The winning manifest evidence over explicit context pieces: the pure,
/// shared counterpart of [`Detector::manifest_evidence`], for the same
/// borrow-split reason as [`match_context_for`]. `program_status_held`
/// enables the rules that override a record; readiness passes `false`, so a
/// record never releases a prompt. `authority_open` skips the `below_authority`
/// rules; readiness passes `false`, so those rules still release a prompt.
pub(super) fn manifest_hit(
    manifest: &Manifest,
    rows: ScreenRows<'_>,
    latest_title: Option<&str>,
    latest_progress: Option<&str>,
    arrivals: Arrivals,
    freshness: ContextFreshness,
    gate: RecordGate,
) -> Option<ManifestEvidenceHit> {
    let context = match_context_for(manifest, rows, latest_title, latest_progress, freshness)
        .with_program_status_held(gate.held)
        .with_authority_open(gate.authority_open);
    let (matched, skip) = manifest.match_with_skip(&context)?;
    let source = manifest_source(&matched.region);
    if matched.activity == AgentActivity::Blocked
        && matched.visible_blocker
        && !is_visible_manifest_source(source)
    {
        return None;
    }

    // Arrival sequence for eligible idle sources; other sources cannot
    // release strict initial input.
    let arrival = match source {
        StateSource::OscTitle => arrivals.title,
        StateSource::Screen => arrivals.screen,
        StateSource::OscProgress
        | StateSource::Process
        | StateSource::Report
        | StateSource::Unknown => 0,
    };

    Some(ManifestEvidenceHit {
        evidence: ActivityEvidence {
            activity: matched.activity,
            source,
            blocked_kind: None,
            error: None,
            fallback: false,
        },
        visible_blocker: matched.visible_blocker,
        overrides_program_status: matched.overrides_program_status,
        skip,
        arrival,
    })
}

/// Region name of the program-status preview in `session.detection`.
pub(super) const PROGRAM_STATUS_REGION: &str = "program_status";

/// Whether the held record disagrees with the screen winner evaluated
/// without the record. The window governs only the no-dialog direction; a
/// known dialog still wins at once through the arbitration itself. No screen
/// winner means no fallback: the clock does not run.
pub(super) fn disagrees_with_record(
    record: &ProgramStatusRecord,
    screen: Option<&ManifestEvidenceHit>,
) -> bool {
    let Some(hit) = screen else {
        return false;
    };
    let screen = hit.evidence.activity;
    match record.state {
        ProgramState::Blocked(_) => {
            // An agreeing dialog or weak blocker keeps the record; the
            // fallback covers the cases where the screen reads idle or
            // working while nothing waits.
            !matches!(screen, AgentActivity::Blocked)
        }
        ProgramState::Working => {
            matches!(
                screen,
                AgentActivity::Blocked if !hit.visible_blocker
            )
        }
        ProgramState::Done | ProgramState::Idle | ProgramState::Error => {
            matches!(screen, AgentActivity::Working)
        }
    }
}

/// The closed class of the error `record` reports, when it reports one.
pub(super) fn error_class_of(record: &ProgramStatusRecord) -> Option<AgentErrorClass> {
    (record.state == ProgramState::Error).then(|| {
        record
            .error_text
            .as_ref()
            .map_or(AgentErrorClass::Other, |text| {
                classify_provider_error(text.as_str())
            })
    })
}

/// Arbitrates the screen winner with the held program-status record.
///
/// A visible blocker wins over every record. Over a `blocked` record only a
/// screen dialog is the reported source; a title blocker or no blocker reports
/// the record. Otherwise a
/// winner whose rule overrides the record stays the screen result; any other
/// screen result yields to the record: `working` reads working, and `done`,
/// `idle` and `error` read idle (a failed turn leaves the program at its
/// prompt). With no record the screen winner is returned as is. The record is
/// included whatever the chunk's freshness: it is a state, not an event.
///
/// An `error` record yields the closed [`AgentErrorClass`] of its `msg` text
/// and the wall-clock time the record was first applied with that class (a
/// restated record keeps it, so `agent_error_age` does not reset); the text
/// itself stays in the record and never reaches the evidence.
pub(super) fn overlay_program_status(
    record: Option<&ProgramStatusRecord>,
    applied_at_ms: Option<u64>,
    screen: Option<ManifestEvidenceHit>,
) -> Option<ManifestEvidenceHit> {
    // Without a record a viewer winner passes through still flagged, so the
    // caller keeps the previous state. A held record is the program's own
    // state, not screen text, so beside it a viewer is no screen winner.
    let Some(record) = record else {
        return screen;
    };
    let screen = screen.filter(|hit| !hit.skip);
    let blocked_kind = match record.state {
        ProgramState::Blocked(kind) => Some(kind.map_or(BlockedKind::Unspecified, blocked_kind_of)),
        _ => None,
    };
    let error = error_class_of(record).map(|class| AgentErrorCondition {
        class,
        at_ms: applied_at_ms.unwrap_or_default(),
    });
    let from_record = |activity, visible_blocker| ManifestEvidenceHit {
        evidence: ActivityEvidence {
            activity,
            source: StateSource::OscProgress,
            blocked_kind,
            error,
            fallback: false,
        },
        visible_blocker,
        overrides_program_status: false,
        skip: false,
        arrival: 0,
    };
    match record.state {
        // A dialog on the screen is the more specific evidence of the same
        // state, so the screen is the reported source when both say blocked; a
        // title blocker is not a dialog and the record stays the source.
        ProgramState::Blocked(_) => {
            let dialog = screen.filter(|hit| {
                hit.evidence.activity == AgentActivity::Blocked
                    && hit.visible_blocker
                    && hit.evidence.source == StateSource::Screen
            });
            Some(match dialog {
                Some(mut hit) => {
                    hit.evidence.blocked_kind = blocked_kind;
                    hit
                }
                None => from_record(AgentActivity::Blocked, true),
            })
        }
        state => {
            if let Some(hit) = screen.filter(|hit| {
                (hit.evidence.activity == AgentActivity::Blocked && hit.visible_blocker)
                    || hit.overrides_program_status
            }) {
                return Some(hit);
            }
            Some(match state {
                ProgramState::Working => from_record(AgentActivity::Working, false),
                // A failed turn leaves the program at its prompt: `idle` is the
                // closest existing activity, and the closed `agent_error`
                // carried in the evidence states that the turn failed.
                _ => from_record(AgentActivity::Idle, false),
            })
        }
    }
}

/// The protocol spelling of a record's blocked kind.
pub(super) fn blocked_kind_of(kind: RecordKind) -> BlockedKind {
    match kind {
        RecordKind::Permission => BlockedKind::Permission,
        RecordKind::Question => BlockedKind::Question,
        RecordKind::Auth => BlockedKind::Auth,
    }
}

/// A manifest match with the strict-latch inputs `input_ready` and the feed
/// path need: the winning evidence, whether it names a visible blocker, and
/// the arrival sequence of the winning source.
#[derive(Debug, Clone, Copy)]
pub(super) struct ManifestEvidenceHit {
    pub(super) evidence: ActivityEvidence,
    pub(super) visible_blocker: bool,
    /// The winning rule beats a non-blocked program-status record.
    pub(super) overrides_program_status: bool,
    /// The winning rule marks a viewer overlay (`skip_state_update`): it
    /// publishes no state and is no evidence of any kind.
    pub(super) skip: bool,
    /// Sequence point of the winning source's most recent real arrival: the
    /// title's receipt for `osc_title`, the last screen text change for the
    /// screen regions.
    pub(super) arrival: u64,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct ContextFreshness {
    pub(super) screen: bool,
    pub(super) osc_title: bool,
    pub(super) osc_progress: bool,
}

impl ContextFreshness {
    pub(super) fn all() -> Self {
        Self {
            screen: true,
            osc_title: true,
            osc_progress: true,
        }
    }

    pub(super) fn includes(self, region: &ManifestRegion) -> bool {
        match region {
            ManifestRegion::OscTitle => self.osc_title,
            ManifestRegion::OscProgress => self.osc_progress,
            ManifestRegion::WholeRecent
            | ManifestRegion::BottomLines(_)
            | ManifestRegion::BottomNonEmptyLines(_)
            | ManifestRegion::TopNonEmptyLines(_)
            | ManifestRegion::LastNonEmptyAbovePromptBox
            | ManifestRegion::AfterLastPromptMarker
            | ManifestRegion::PromptBoxBody
            | ManifestRegion::AfterLastHorizontalRule => self.screen,
        }
    }
}

pub(super) fn manifest_source(region: &ManifestRegion) -> StateSource {
    match region {
        ManifestRegion::OscTitle => StateSource::OscTitle,
        ManifestRegion::OscProgress => StateSource::OscProgress,
        ManifestRegion::WholeRecent
        | ManifestRegion::BottomLines(_)
        | ManifestRegion::BottomNonEmptyLines(_)
        | ManifestRegion::TopNonEmptyLines(_)
        | ManifestRegion::LastNonEmptyAbovePromptBox
        | ManifestRegion::AfterLastPromptMarker
        | ManifestRegion::PromptBoxBody
        | ManifestRegion::AfterLastHorizontalRule => StateSource::Screen,
    }
}

pub(super) fn is_visible_manifest_source(source: StateSource) -> bool {
    matches!(
        source,
        StateSource::OscTitle | StateSource::OscProgress | StateSource::Screen
    )
}

/// Observer behind one observed screen segment under strict `manifest_idle`
/// readiness.
///
/// It stamps screen freshness into the detector's own sequence counters and
/// re-arms the idle barrier when the full context at an observation names a
/// visible blocker — the same barrier the whole-detector path keeps — using
/// only disjoint borrows so the screen can be fed while it writes.
pub(super) struct ReadinessObserver<'sight> {
    pub(super) manifest: Option<&'sight Manifest>,
    pub(super) latest_title: Option<&'sight str>,
    pub(super) latest_progress: Option<&'sight str>,
    pub(super) title_arrival: u64,
    pub(super) strict_seq: &'sight mut u64,
    pub(super) screen_seq: &'sight mut u64,
    pub(super) idle_barrier: &'sight mut u64,
    pub(super) baseline: String,
}

impl ReadinessObserver<'_> {
    /// Observes the grid at one control-action boundary (or the segment
    /// tail): freshness comes from the text the boundary sees or a redraw
    /// since the previous observation, and the barrier re-arms on a visible
    /// blocker.
    pub(super) fn observe(&mut self, rows: ScreenRows<'_>, observed: ScreenObservation) {
        let text = lines::recent_text(rows.get());
        let changed = text != self.baseline || observed.drew_chars;
        self.baseline = text;
        // OSC changes are sighted by the outer pipeline. An unchanged grid
        // cannot introduce a blocker between those ordered OSC arrivals.
        if !changed {
            return;
        }
        *self.strict_seq += 1;
        *self.screen_seq = *self.strict_seq;

        let hit = self.manifest.and_then(|manifest| {
            manifest_hit(
                manifest,
                rows,
                self.latest_title,
                self.latest_progress,
                Arrivals {
                    title: self.title_arrival,
                    screen: *self.screen_seq,
                },
                ContextFreshness::all(),
                RecordGate::default(),
            )
        });
        if hit.is_some_and(|hit| {
            hit.evidence.activity == AgentActivity::Blocked && hit.visible_blocker
        }) {
            *self.idle_barrier = *self.strict_seq;
        }
    }
}
