//! OSC 7501 program-status records the attach client writes to its own
//! terminal (issue #2625, Rex Program Status Protocol).
//!
//! The daemon's live agent-state detection already knows `working`, `blocked`
//! and `idle` for every runtime (`agent_state` events, `session.inspect`).
//! The attach client translates that state into OSC 7501 reports and queues
//! them like any other client output, so a terminal that implements the
//! protocol can show what the attached agent is doing. The records are client
//! output only: they never enter the attach stream, so they cannot reach the
//! session's PTY input, and they do not touch the worker's probe/answer path
//! or the reply ordering of #2622.
//!
//! The session's output reaches the terminal in arbitrary chunks, so a chunk
//! can end inside an escape sequence or a UTF-8 character. A record written
//! there would break the agent's sequence, so records wait until the
//! forwarded output is back at the parser's ground state; for each record id
//! only the newest pending body is kept.
//!
//! Record shape (protocol rev 0.4):
//!
//! - the root record carries no `id` key, so `state=clear` removes it together
//!   with every child;
//! - `app=pohunek` identifies the emitting program; panels group on it;
//! - the runtime id (the session's worker instance id) rides on every record
//!   as the custom pair `runtime=<id>`. The protocol's record keys have no
//!   slot for it — an `id` segment is capped at 32 bytes, a runtime id is not —
//!   and unknown pairs are ignored by terminals, so the pair is a forward
//!   compatible extension, not a compatibility risk. An id outside the worker
//!   identifier grammar is left out, so the pair never breaks the report;
//! - subagent child records are addressed `id=sub/<subagent-id>` below the
//!   root record, with a `title` label when the provider reports one.

use std::collections::BTreeMap;

use base64::Engine as _;
use pohunek_worker_protocol::WorkerInstanceId;
use protocol::{AgentActivity, BlockedKind, SubagentLifecycle};

use super::status::AttachStatusSnapshot;

/// `ESC ] 7501 ;`, the opener of a program-status report.
const REPORT_OPEN: &[u8] = b"\x1b]7501;";
/// `ESC \`, the string terminator of a program-status report.
const REPORT_ST: &[u8] = b"\x1b\\";
/// The `app` pair of every record: the emitting program.
const APP_PAIR: &str = "app=pohunek";
/// The custom pair that carries the runtime id on every record.
const RUNTIME_PAIR_KEY: &str = "runtime=";
/// Prefix of a subagent child record id.
const SUBAGENT_ID_PREFIX: &str = "sub/";
/// Longest `id` segment the protocol accepts.
const MAX_ID_SEGMENT_BYTES: usize = 32;
/// The body of a child report that removes the child.
const CLEAR_BODY: &str = "state=clear";

/// One subagent child record the snapshot carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SubagentStatus {
    /// Provider lifecycle of the subagent.
    pub(super) lifecycle: SubagentLifecycle,
    /// Coarse activity while the subagent is running.
    pub(super) activity: Option<AgentActivity>,
    /// Human label of the child: the provider type, else the provider name.
    pub(super) label: Option<String>,
    /// Provider revision of the state, for stale-event rejection.
    pub(super) revision: u64,
}

/// Where an attach stands for the emitter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Activity events emit records.
    Live,
    /// A session snapshot reports the lifecycle ended; a later snapshot of a
    /// live session (a resume that raced the stop) returns to `Live`.
    Ended,
    /// The attach lost the session for good: nothing returns it to `Live`.
    Lost,
    /// The user detached: the `clear` is the last record this attach writes.
    Detached,
}

/// Emitter state of one attach: the records written so far.
///
/// A reconnect of the same attach carries the emitter over, so a resumed
/// stream re-reports the mapped state instead of downgrading a `done` record
/// to `idle`.
#[derive(Debug)]
pub(super) struct ProgramStatus {
    enabled: bool,
    runtime_id: Option<String>,
    /// The attach saw a turn (`working` or `blocked`): a later idle maps to
    /// `done`, the first idle maps to `idle`.
    worked: bool,
    /// Where the attach stands: live, session ended or lost, or detached.
    phase: Phase,
    /// Last staged report body per record id (`""` is the root record).
    last: BTreeMap<String, String>,
    /// Report bodies staged but not written yet, newest per record id.
    pending: BTreeMap<String, String>,
    /// Last report body written to the terminal per record id: a pending
    /// body that returns to it is dropped instead of written twice.
    written: BTreeMap<String, String>,
    /// Parser state of the session output forwarded to the terminal.
    output: OutputParser,
}

impl ProgramStatus {
    pub(super) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            runtime_id: None,
            worked: false,
            phase: Phase::Live,
            last: BTreeMap::new(),
            pending: BTreeMap::new(),
            written: BTreeMap::new(),
            output: OutputParser::default(),
        }
    }

    /// Whether this attach emits program-status records at all.
    pub(super) fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Applies one status snapshot and returns the report bytes that may be
    /// queued now.
    ///
    /// The root record changes when the mapped state changed; subagent
    /// children follow the same change rule per id, and a child the snapshot
    /// no longer carries is cleared. While the forwarded output is inside a
    /// sequence the reports stay pending (see [`Self::forwarded`]).
    pub(super) fn observe(&mut self, status: &AttachStatusSnapshot) -> Vec<u8> {
        if !self.enabled || matches!(self.phase, Phase::Detached | Phase::Lost) {
            return Vec::new();
        }
        if let Some(runtime_id) = &status.runtime_id {
            self.runtime_id = WorkerInstanceId::new(runtime_id)
                .is_ok()
                .then(|| runtime_id.clone());
        }
        self.root_record(status);
        self.children(status);
        self.ready()
    }

    /// Tracks session output just queued for the terminal and returns the
    /// pending report bytes once that output is back at ground state.
    pub(super) fn forwarded(&mut self, bytes: &[u8]) -> Vec<u8> {
        if !self.enabled {
            return Vec::new();
        }
        self.output.feed(bytes);
        self.ready()
    }

    /// The report of a purposeful detach: clears the root record and every
    /// child. Pending reports are dropped: the clear supersedes them.
    pub(super) fn detach_report(&mut self) -> Vec<u8> {
        if !self.enabled {
            return Vec::new();
        }
        self.phase = Phase::Detached;
        self.last.clear();
        self.pending.clear();
        self.written.clear();
        let mut out = REPORT_OPEN.to_vec();
        out.extend_from_slice(CLEAR_BODY.as_bytes());
        out.extend_from_slice(REPORT_ST);
        out
    }

    /// The report of a session that exited or was lost for good: the root
    /// record turns to `error` unless it already shows it, every child record
    /// is cleared, and everything pending is written now, since the stream
    /// is over. After a detach the attach writes nothing more: an `error`
    /// would recreate the record the detach cleared.
    pub(super) fn lost_report(&mut self) -> Vec<u8> {
        if !self.enabled || self.phase == Phase::Detached {
            return Vec::new();
        }
        self.phase = Phase::Lost;
        let body = self.body("error", None);
        self.stage("", body);
        let children: Vec<String> = self
            .last
            .keys()
            .filter(|id| !id.is_empty())
            .cloned()
            .collect();
        for id in children {
            self.stage(&id, CLEAR_BODY.to_owned());
            self.last.remove(&id);
        }
        self.render_pending()
    }

    /// Stages the root record of `status` when its mapped state changed.
    fn root_record(&mut self, status: &AttachStatusSnapshot) {
        self.phase = if status.ended {
            Phase::Ended
        } else {
            Phase::Live
        };
        let body = if self.phase == Phase::Ended {
            self.body("error", None)
        } else if status.agent_error.is_some() {
            // The provider's record reported a failed turn: the forwarded root
            // status says so instead of reading the resting `idle` it leaves.
            self.worked = true;
            self.body("error", None)
        } else {
            let Some(activity) = status.activity_state else {
                return;
            };
            let (state, kind) = match activity {
                AgentActivity::Working => {
                    self.worked = true;
                    ("working", None)
                }
                AgentActivity::Blocked => {
                    self.worked = true;
                    let kind = status.blocked_kind.and_then(blocked_kind_value);
                    ("blocked", kind)
                }
                AgentActivity::Idle => {
                    if self.worked {
                        ("done", None)
                    } else {
                        ("idle", None)
                    }
                }
                // A value a newer daemon sent maps to no record until its
                // meaning is known.
                AgentActivity::Unknown => return,
            };
            self.body(state, kind)
        };
        self.stage("", body);
    }

    /// Stages the changed child records of `status` and clears dropped ones.
    fn children(&mut self, status: &AttachStatusSnapshot) {
        let mut seen: Vec<String> = Vec::new();
        for (raw_id, subagent) in &status.subagents {
            let Some(record_id) = subagent_record_id(raw_id) else {
                continue;
            };
            // Two raw ids that sanitise alike share one record: the first in
            // id order owns it, so the record does not flip between them.
            if seen.contains(&record_id) {
                continue;
            }
            // A cancelled subagent is gone by choice: leaving it unseen
            // clears its record below.
            if subagent.lifecycle == SubagentLifecycle::Cancelled {
                continue;
            }
            seen.push(record_id.clone());
            if let Some(body) = self.child_body(subagent) {
                self.stage(&record_id, body);
            }
        }
        // A child the snapshot dropped is gone: clear its record.
        let dropped: Vec<String> = self
            .last
            .keys()
            .filter(|id| !id.is_empty() && !seen.contains(id))
            .cloned()
            .collect();
        for id in dropped {
            self.stage(&id, CLEAR_BODY.to_owned());
            self.last.remove(&id);
        }
    }

    /// The report body of one child; `None` keeps the record as it is.
    fn child_body(&self, subagent: &SubagentStatus) -> Option<String> {
        let (state, kind) = match subagent.lifecycle {
            SubagentLifecycle::Running => match subagent.activity {
                Some(AgentActivity::Working | AgentActivity::Unknown) | None => ("working", None),
                Some(AgentActivity::Blocked) => ("blocked", None),
                Some(AgentActivity::Idle) => ("idle", None),
            },
            SubagentLifecycle::Completed => ("done", None),
            SubagentLifecycle::Failed | SubagentLifecycle::Lost => ("error", None),
            // `children` clears a cancelled subagent before it gets here; a
            // value a newer daemon sent keeps the record as it is until its
            // meaning is known.
            SubagentLifecycle::Cancelled | SubagentLifecycle::Unknown => return None,
        };
        let mut body = self.body(state, kind);
        if let Some(label) = subagent.label.as_deref() {
            body.push_str(":title=");
            body.push_str(&base64::engine::general_purpose::STANDARD.encode(label));
        }
        Some(body)
    }

    /// The report body of `state` with the identity pairs, without `id`.
    fn body(&self, state: &str, kind: Option<&str>) -> String {
        let mut body = format!("state={state}");
        if let Some(kind) = kind {
            body.push_str(":kind=");
            body.push_str(kind);
        }
        body.push(':');
        body.push_str(APP_PAIR);
        if let Some(runtime_id) = &self.runtime_id {
            body.push(':');
            body.push_str(RUNTIME_PAIR_KEY);
            body.push_str(runtime_id);
        }
        body
    }

    /// Stages `body` for `record_id` (`""` is the root) when it differs from
    /// the record's last staged body.
    fn stage(&mut self, record_id: &str, body: String) {
        if self.last.get(record_id) == Some(&body) {
            return;
        }
        self.last.insert(record_id.to_owned(), body.clone());
        self.pending.insert(record_id.to_owned(), body);
    }

    /// The pending reports when the forwarded output is at ground state.
    fn ready(&mut self) -> Vec<u8> {
        if !self.output.at_ground() {
            return Vec::new();
        }
        self.render_pending()
    }

    /// Writes out every pending report, the root record first; a body equal
    /// to the record's last written one is dropped.
    fn render_pending(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        for (record_id, body) in std::mem::take(&mut self.pending) {
            if self.written.get(&record_id) == Some(&body) {
                continue;
            }
            self.written.insert(record_id.clone(), body.clone());
            out.extend_from_slice(REPORT_OPEN);
            if !record_id.is_empty() {
                out.extend_from_slice(b"id=");
                out.extend_from_slice(record_id.as_bytes());
                out.push(b':');
            }
            out.extend_from_slice(body.as_bytes());
            out.extend_from_slice(REPORT_ST);
        }
        out
    }
}

/// The part of a terminal's input parser that decides whether a byte stream
/// sits between sequences: escape sequences (ESC, CSI, the string sequences
/// OSC, DCS, SOS, PM and APC) and UTF-8 characters.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum OutputParser {
    /// Between sequences: a record may be written here.
    #[default]
    Ground,
    /// After `ESC`.
    Escape,
    /// After `ESC` and an intermediate byte, before the final byte.
    EscapeIntermediate,
    /// Inside a CSI sequence, before its final byte.
    Csi,
    /// Inside a string sequence, before its terminator. `ST` ends every
    /// string; BEL ends only OSC and is data inside DCS, SOS, PM and APC.
    String {
        /// The string is an OSC, so BEL terminates it.
        bel_ends: bool,
    },
    /// Inside a string sequence, after an `ESC` that may start `ST`.
    StringEscape {
        /// The string is an OSC, so BEL terminates it.
        bel_ends: bool,
    },
    /// Inside a UTF-8 character, with this many continuation bytes to go.
    Utf8(u8),
}

impl OutputParser {
    fn at_ground(self) -> bool {
        self == Self::Ground
    }

    fn feed(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            *self = self.next(byte);
        }
    }

    fn next(self, byte: u8) -> Self {
        const ESC: u8 = 0x1b;
        const BEL: u8 = 0x07;
        // CAN and SUB abort any sequence in progress.
        if matches!(byte, 0x18 | 0x1a) {
            return Self::Ground;
        }
        match self {
            Self::Ground => Self::lead(byte),
            Self::Escape => match byte {
                b'[' => Self::Csi,
                b']' => Self::String { bel_ends: true },
                b'P' | b'X' | b'^' | b'_' => Self::String { bel_ends: false },
                0x20..=0x2f => Self::EscapeIntermediate,
                // A control byte inside a sequence is executed in place; a
                // second ESC starts the sequence over.
                0x00..=0x1f => Self::Escape,
                _ => Self::Ground,
            },
            Self::EscapeIntermediate => match byte {
                ESC => Self::Escape,
                0x00..=0x2f => Self::EscapeIntermediate,
                _ => Self::Ground,
            },
            Self::Csi => match byte {
                ESC => Self::Escape,
                0x40..=0x7e => Self::Ground,
                _ => Self::Csi,
            },
            Self::String { bel_ends } => match byte {
                BEL if bel_ends => Self::Ground,
                ESC => Self::StringEscape { bel_ends },
                _ => Self::String { bel_ends },
            },
            Self::StringEscape { .. } => match byte {
                b'\\' => Self::Ground,
                // Any other byte after ESC ends the string and starts a new
                // escape sequence with it.
                other => Self::Escape.next(other),
            },
            Self::Utf8(remaining) => match byte {
                0x80..=0xbf if remaining > 1 => Self::Utf8(remaining - 1),
                0x80..=0xbf => Self::Ground,
                // A broken character: the byte starts over at ground.
                other => Self::lead(other),
            },
        }
    }

    /// The state after `byte` at ground.
    fn lead(byte: u8) -> Self {
        match byte {
            0x1b => Self::Escape,
            0xc2..=0xdf => Self::Utf8(1),
            0xe0..=0xef => Self::Utf8(2),
            0xf0..=0xf4 => Self::Utf8(3),
            _ => Self::Ground,
        }
    }
}

/// The `kind` value the protocol accepts for a blocked state; `None` when the
/// daemon reported no kind or one the protocol does not know (`unspecified`,
/// an unknown value).
fn blocked_kind_value(kind: BlockedKind) -> Option<&'static str> {
    match kind {
        BlockedKind::Permission => Some("permission"),
        BlockedKind::Question => Some("question"),
        BlockedKind::Auth => Some("auth"),
        BlockedKind::Unspecified | BlockedKind::Unknown => None,
    }
}

/// The record id of a subagent: `sub/<sanitised id>`.
///
/// A provider-native id may hold bytes the protocol's `id` grammar refuses or
/// exceed the 32-byte segment cap, so every refused byte becomes `-` and the
/// segment is truncated; two ids that sanitise alike then share one record,
/// owned by the first in id order. An id with no acceptable byte in its first
/// 32 bytes yields `None` and the child is never reported.
fn subagent_record_id(raw_id: &str) -> Option<String> {
    let mut segment = String::new();
    let mut any_acceptable = false;
    for byte in raw_id.bytes().take(MAX_ID_SEGMENT_BYTES) {
        let acceptable = byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'+' | b'-' | b'_');
        any_acceptable |= acceptable;
        segment.push(if acceptable { byte as char } else { '-' });
    }
    if !any_acceptable {
        return None;
    }
    Some(format!("{SUBAGENT_ID_PREFIX}{segment}"))
}
