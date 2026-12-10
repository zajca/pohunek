//! The working latch of one `feed` call.

use std::sync::Arc;

use pohunek_terminal::lines;
use protocol::AgentActivity;

use super::screen_context::ScreenRows;
use super::{
    manifest_hit, overlay_program_status, ActivityEvidence, Arrivals, ContextFreshness, Manifest,
    ProgramStatusRecord, RecordGate,
};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct OscChanges {
    pub(super) title: bool,
    pub(super) progress: bool,
}

/// The working latch of one `feed` call: a `Working` winner seen at an
/// intermediate point of the chunk, before a later point hid it.
pub(super) struct ChunkLatch {
    /// Whether further points are still evaluated: the gate was open at the
    /// chunk start and nothing was sighted yet.
    pub(super) open: bool,
    /// The screen text at the chunk start, for screen freshness.
    recent_before: String,
    /// The rows of the grid as the last fed segment left it, while known: the
    /// next segment's starting screen, and the chunk's final screen.
    pub(super) rows: Option<Arc<[String]>>,
    /// Title and progress changes among the bytes consumed so far.
    pub(super) osc_changes: OscChanges,
    /// The program-status record as held at the latest point of the chunk, so
    /// every point arbitrates with the record the stream had reached there.
    pub(super) program_status: Option<ProgramStatusRecord>,
    /// Whether characters were drawn at an earlier point of this chunk.
    drew: bool,
    pub(super) evaluations: usize,
    pub(super) sighted: Option<ActivityEvidence>,
    /// The program-status gate is open, so `below_authority` rules are skipped.
    authority_open: bool,
}

impl ChunkLatch {
    pub(super) fn new(
        open: bool,
        rows_before: Arc<[String]>,
        program_status: Option<ProgramStatusRecord>,
        authority_open: bool,
    ) -> Self {
        Self {
            open,
            authority_open,
            program_status,
            recent_before: lines::recent_text(&rows_before),
            rows: Some(rows_before),
            osc_changes: OscChanges::default(),
            drew: false,
            evaluations: 0,
            sighted: None,
        }
    }

    /// Evaluates the manifest over the context at one point with the freshness
    /// of the bytes consumed so far, so a cached title never latches on a
    /// repaint and a visible blocker still outranks a stale spinner. A
    /// `Working` winner is kept and closes the latch.
    pub(super) fn evaluate(
        &mut self,
        manifest: &Manifest,
        rows: ScreenRows<'_>,
        latest_title: Option<&str>,
        latest_progress: Option<&str>,
        drew_chars: bool,
    ) {
        if !self.open {
            return;
        }
        self.evaluations += 1;
        self.drew |= drew_chars;
        let freshness = if self.program_status.is_some() {
            ContextFreshness::all()
        } else {
            ContextFreshness {
                screen: self.drew || lines::recent_text(rows.get()) != self.recent_before,
                osc_title: self.osc_changes.title,
                osc_progress: self.osc_changes.progress,
            }
        };
        let hit = overlay_program_status(
            self.program_status.as_ref(),
            None,
            manifest_hit(
                manifest,
                rows,
                latest_title,
                latest_progress,
                Arrivals::default(),
                freshness,
                RecordGate {
                    held: self.program_status.is_some(),
                    authority_open: self.authority_open && self.program_status.is_some(),
                },
            ),
        );
        if let Some(hit) =
            hit.filter(|hit| hit.evidence.activity == AgentActivity::Working && !hit.skip)
        {
            self.sighted = Some(hit.evidence);
            self.open = false;
        }
    }
}
