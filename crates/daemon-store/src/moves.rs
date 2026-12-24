//! The move record and the store writes that decide ownership.
//!
//! A move record is its own record kind, because its outcome outlives the
//! session record: a commit that arrives after the session was removed still
//! finds what was decided. `outcome` is written once and never changes.
//!
//! A write that changes ownership replaces the session record and the move
//! record in one rewrite of the store, so no reader sees one without the other.

// Rust guideline compliant 2026-06-26

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::PathBuf;

use protocol::{HostRef, MoveStep};
use serde::{Deserialize, Serialize};

use super::{
    Custody, Entry, MetadataWriteOutcome, Records, SessionRecord, Snapshot, Store, StoreMutation,
    WorktreeBinding,
};

/// Which end of a move this host is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MoveRole {
    /// The host that sends the session.
    Source,
    /// The host that receives it.
    Target,
}

/// Who asked for a move.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MoveRequester {
    /// The owner.
    Owner,
    /// The session being moved.
    Session,
    /// The lid-close helper.
    Lid,
}

/// The settled answer of a move.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MoveOutcome {
    /// The target owns the session.
    Committed,
    /// The move will never commit.
    Revoked,
}

/// When a move may stop the agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MoveWhen {
    /// Only while the agent is idle.
    Idle,
    /// After the running turn ends.
    WaitTurn,
    /// At once, interrupting the turn.
    Now,
}

/// What a move does about work the agent left running.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundPolicy {
    /// The move does not start.
    Refuse,
    /// The work ends and the arrival note names it.
    End,
}

/// What was asked of a move, on the source. Free text of the request is a file
/// in the move directory, never part of the store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveRequest {
    /// When the agent may be stopped.
    pub when: MoveWhen,
    /// What happens to work left running.
    pub on_background: BackgroundPolicy,
    /// The latest time the commit may be sent (RFC 3339).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_at: Option<String>,
}

/// Where the `post-create` of a worktree an import made stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PostCreate {
    /// It has not run.
    Pending,
    /// It was started; a daemon that finds this did not see it end.
    Started,
    /// A required hook did not succeed.
    Failed,
    /// It ran.
    Done,
}

/// What the source sent, kept for archiving the conversation and for a move
/// back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SentContent {
    /// Digest of the worktree's content as it was sent.
    pub tree_digest: String,
    /// The conversation file in the runtime's store.
    pub conversation: PathBuf,
    /// The directory of its companion files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub companions: Option<PathBuf>,
}

/// The persisted record of one move on one host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each is a fact of the move that is persisted on its own"
)]
pub struct MoveRecord {
    /// On-disk record schema.
    pub schema_version: u32,
    /// Id of the move, the idempotency key of every peer call.
    pub move_id: String,
    /// The session being moved.
    pub session_id: String,
    /// Which end this host is.
    pub role: MoveRole,
    /// Ownership epoch before the move.
    pub epoch_from: u64,
    /// Ownership epoch the commit establishes.
    pub epoch_to: u64,
    /// The other host.
    pub peer: HostRef,
    /// Where the move stands.
    pub step: MoveStep,
    /// SHA-256 of the manifest the commit names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_digest: Option<String>,
    /// Why the move stands where it does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Who asked for the move.
    pub requested_by: MoveRequester,
    /// The settled answer, written once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<MoveOutcome>,
    /// Whether a rollback still has to resume the agent the move stopped.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub restart_on_rollback: bool,
    /// Whether the move interrupted a running turn, so the agent needs to hear
    /// of it wherever it resumes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub interrupted: bool,
    /// What was asked of the move; absent on the target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<MoveRequest>,
    /// What the source sent, once captured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent: Option<SentContent>,
    /// The epoch a take-back gave this host, to tell the other host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice_epoch: Option<u64>,
    /// The host that owns the session at `notice_epoch`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice_owner: Option<HostRef>,
    /// When the record was created (RFC 3339).
    pub created_at: String,
    /// When the record last changed (RFC 3339).
    pub updated_at: String,
    /// Whether the other host acknowledged the outcome or the take-back notice.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub peer_acknowledged: bool,
    /// Whether the conversation the source sent left the runtime's store.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub archived: bool,
    /// The record of a session that moved away and is gone here, past its
    /// age: it is kept so that a request learns the session left, and the
    /// answer no longer names where to.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub forgotten: bool,
    /// On the target of a take-over: the source keeps work newer than what the
    /// session was taken over from.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub peer_newer_work: bool,
    /// On both ends of a take-over, the checkpoint the session was taken over
    /// from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_id: Option<String>,
    /// On a target whose import made a new worktree, where its `post-create`
    /// stands; absent when it has none to run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_create: Option<PostCreate>,
}

impl MoveRecord {
    /// A take-over whose copy was removed before the owner heard of it: the
    /// commit it recorded stands for nothing.
    #[must_use]
    pub fn withdrawn(&self) -> bool {
        self.role == MoveRole::Target
            && self.step == MoveStep::Revoked
            && self.outcome == Some(MoveOutcome::Committed)
    }

    /// The outcome this host answers for the move, `None` while it is open.
    #[must_use]
    pub fn answered(&self) -> Option<MoveOutcome> {
        if self.withdrawn() {
            Some(MoveOutcome::Revoked)
        } else {
            self.outcome
        }
    }
}

/// Result of [`Store::commit_move`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitResult {
    /// The session record and the outcome are durable.
    Committed,
    /// The write is visible but its durability is uncertain: the caller answers
    /// "not settled" and the source asks again.
    NotSettled,
    /// The move was settled before; nothing was changed.
    Settled(MoveOutcome),
    /// The commit is not admissible; nothing was changed.
    Refused(CommitRefusal),
}

/// Why a commit was not admissible.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitRefusal {
    /// The target has no such move.
    Unknown,
    /// The move is not a move to this host or is not staged.
    NotStaged,
    /// The manifest digest differs from the staged one.
    DigestMismatch,
    /// The epoch is not above every epoch this host holds for the session.
    StaleEpoch,
    /// The record to commit does not describe the move's session and epoch.
    RecordMismatch,
}

/// Result of [`Store::resolve_move`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveResult {
    /// The move's answer, durable.
    Settled(MoveOutcome),
    /// The answer could not be made durable: the source asks again.
    NotSettled,
}

impl Store {
    /// Takes the writer lock every mutation of the file holds.
    pub(super) fn lock_writes(&self) -> std::sync::MutexGuard<'_, ()> {
        self.write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Every move record.
    ///
    /// # Errors
    ///
    /// Returns the store read error.
    pub fn load_moves(&self) -> io::Result<Vec<MoveRecord>> {
        Ok(super::owned(&self.snapshot()?.records.moves))
    }

    /// The record of one move.
    ///
    /// # Errors
    ///
    /// Returns the store read error.
    pub fn load_move(&self, move_id: &str) -> io::Result<Option<MoveRecord>> {
        Ok(self
            .snapshot()?
            .records
            .moves
            .iter()
            .find(|entry| entry.record.move_id == move_id)
            .map(|entry| (*entry.record).clone()))
    }

    /// The highest epoch at which this host knows the session to be owned: the
    /// custody of its record, the epoch of every committed move and of every
    /// take-back.
    ///
    /// # Errors
    ///
    /// Returns an error when the store cannot be read, or holds a line no loader
    /// accepts that may name the session.
    pub fn highest_owned_epoch(&self, session_id: &str) -> io::Result<u64> {
        let snapshot = self.snapshot()?;
        refuse_unreadable(&snapshot, session_id)?;
        Ok(highest_epoch(&snapshot.records, session_id))
    }

    /// Upserts one move record.
    ///
    /// A settled outcome is kept: a write that would change or drop it returns
    /// `false` and leaves the store as it is.
    ///
    /// # Errors
    ///
    /// Returns the store read or write error.
    pub fn record_move(&self, record: &MoveRecord) -> io::Result<StoreMutation<bool>> {
        let _guard = self.lock_writes();
        let snapshot = self.snapshot()?;
        let mut records = snapshot.records.clone();
        if !upsert_move(&mut records, record) {
            return Ok(StoreMutation::Synced(false));
        }
        Ok(self.write_entries(records, &snapshot)?.with_value(true))
    }

    /// Writes a move record and the custody of its session in one rewrite.
    ///
    /// Only the custody of the existing session record changes. Returns `false`,
    /// writing nothing, when the session has no record or the move's settled
    /// outcome would change.
    ///
    /// # Errors
    ///
    /// Returns the store read or write error.
    pub fn record_custody(
        &self,
        custody: &Custody,
        record: &MoveRecord,
    ) -> io::Result<StoreMutation<bool>> {
        let _guard = self.lock_writes();
        let snapshot = self.snapshot()?;
        let mut records = snapshot.records.clone();
        let Some(session) = records
            .sessions
            .iter_mut()
            .find(|entry| entry.record.session_id == record.session_id)
        else {
            return Ok(StoreMutation::Synced(false));
        };
        session.edit().custody = Some(Box::new(custody.clone()));
        if !upsert_move(&mut records, record) {
            return Ok(StoreMutation::Synced(false));
        }
        Ok(self.write_entries(records, &snapshot)?.with_value(true))
    }

    /// Replaces the custody of one session's current record, leaving every
    /// other field as persisted.
    ///
    /// Returns `false`, writing nothing, when the session has no record.
    ///
    /// # Errors
    ///
    /// Returns the store read or write error.
    pub fn replace_custody(
        &self,
        session_id: &str,
        custody: &Custody,
    ) -> io::Result<StoreMutation<bool>> {
        let _guard = self.lock_writes();
        let snapshot = self.snapshot()?;
        let mut records = snapshot.records.clone();
        let Some(entry) = records
            .sessions
            .iter_mut()
            .find(|entry| entry.record.session_id == session_id)
        else {
            return Ok(StoreMutation::Synced(false));
        };
        entry.edit().custody = Some(Box::new(custody.clone()));
        Ok(self.write_entries(records, &snapshot)?.with_value(true))
    }

    /// Writes what a host knows about the ownership of one session in one
    /// rewrite: the custody of its record, when given and the record exists,
    /// and the move records that carry notices.
    ///
    /// A move record whose settled outcome would change is left as it is.
    ///
    /// # Errors
    ///
    /// Returns the store read or write error.
    pub fn record_ownership(
        &self,
        session_id: &str,
        custody: Option<&Custody>,
        moves: &[MoveRecord],
    ) -> io::Result<StoreMutation<bool>> {
        let _guard = self.lock_writes();
        let snapshot = self.snapshot()?;
        let mut records = snapshot.records.clone();
        if let Some(custody) = custody {
            if let Some(entry) = records
                .sessions
                .iter_mut()
                .find(|entry| entry.record.session_id == session_id)
            {
                entry.edit().custody = Some(Box::new(custody.clone()));
            }
        }
        for record in moves {
            upsert_move(&mut records, record);
        }
        Ok(self.write_entries(records, &snapshot)?.with_value(true))
    }

    /// The commit point of a move on the target: writes the session record with
    /// custody `owner` at the move's epoch, its worktree binding and
    /// `outcome = committed` in one rewrite.
    ///
    /// The caller holds the session's lifecycle lock and has checked that the
    /// peer may still send here.
    ///
    /// # Errors
    ///
    /// Returns an error when the store cannot be read or written, or holds a
    /// line no loader accepts that may name the session or the move.
    pub fn commit_move(
        &self,
        move_id: &str,
        manifest_digest: &str,
        session: &SessionRecord,
        worktree: &WorktreeBinding,
        now: &str,
    ) -> io::Result<CommitResult> {
        let _guard = self.lock_writes();
        let snapshot = self.snapshot()?;
        refuse_unreadable(&snapshot, move_id)?;
        refuse_unreadable(&snapshot, &session.session_id)?;
        let Some(current) = snapshot
            .records
            .moves
            .iter()
            .find(|entry| entry.record.move_id == move_id)
            .map(|entry| (*entry.record).clone())
        else {
            return Ok(CommitResult::Refused(CommitRefusal::Unknown));
        };
        if let Some(outcome) = current.answered() {
            return Ok(if self.resync(&snapshot)? {
                CommitResult::Settled(outcome)
            } else {
                CommitResult::NotSettled
            });
        }
        if current.role != MoveRole::Target || current.step != MoveStep::Staged {
            return Ok(CommitResult::Refused(CommitRefusal::NotStaged));
        }
        if current.manifest_digest.as_deref() != Some(manifest_digest) {
            return Ok(CommitResult::Refused(CommitRefusal::DigestMismatch));
        }
        let describes = session.session_id == current.session_id
            && worktree.session_id == current.session_id
            && session.custody.as_ref().is_some_and(|custody| {
                custody.state == protocol::CustodyState::Owner && custody.epoch == current.epoch_to
            });
        if !describes {
            return Ok(CommitResult::Refused(CommitRefusal::RecordMismatch));
        }
        if current.epoch_to <= highest_epoch(&snapshot.records, &current.session_id) {
            return Ok(CommitResult::Refused(CommitRefusal::StaleEpoch));
        }
        let mut records = snapshot.records.clone();
        // A copy with newer work that arrives again leaves that work where it
        // is: its checkout is released, not removed with the session later.
        let holds_newer_work = records.sessions.iter().any(|entry| {
            entry.record.session_id == session.session_id
                && entry
                    .record
                    .custody
                    .as_ref()
                    .is_some_and(|custody| custody.may_hold_newer_work)
        });
        if holds_newer_work {
            records.worktrees.retain(|entry| {
                entry.record.session_id != session.session_id || entry.record.path == worktree.path
            });
        }
        let mut committed = current;
        committed.outcome = Some(MoveOutcome::Committed);
        committed.step = MoveStep::Committed;
        // The host a session is taken over from does not know yet; the word it
        // is owed is part of the commit.
        if committed.checkpoint_id.is_some() || committed.notice_owner.is_some() {
            committed.notice_epoch = Some(committed.epoch_to);
            committed.peer_acknowledged = false;
        }
        now.clone_into(&mut committed.updated_at);
        upsert_move(&mut records, &committed);
        match records
            .sessions
            .iter_mut()
            .find(|entry| entry.record.session_id == session.session_id)
        {
            Some(entry) => entry.replace(super::stored_form(session)),
            None => records
                .sessions
                .push(Entry::new(super::stored_form(session))),
        }
        records
            .resume
            .retain(|entry| entry.record.session_id != session.session_id);
        // The committed binding precedes the session's other bindings, so a
        // lookup by session finds the worktree the session runs in.
        records.worktrees.retain(|entry| {
            entry.record.session_id != worktree.session_id
                || entry.record.repository != worktree.repository
                || entry.record.branch_slug != worktree.branch_slug
        });
        records.worktrees.insert(0, Entry::new(worktree.clone()));
        Ok(match self.write_entries(records, &snapshot)? {
            MetadataWriteOutcome::Synced => CommitResult::Committed,
            MetadataWriteOutcome::CommittedDurabilityUncertain(_) => CommitResult::NotSettled,
        })
    }

    /// Answers whether a move committed here, settling it as revoked when it
    /// has not: a delayed commit then finds `revoked` and is refused.
    ///
    /// `unseen` is the record written when this host never heard of the move.
    ///
    /// # Errors
    ///
    /// Returns an error when the store cannot be read or written, holds a line
    /// no loader accepts that may name the move, or `unseen` or the stored
    /// record is not the target end of the move.
    pub fn resolve_move(&self, unseen: &MoveRecord, now: &str) -> io::Result<ResolveResult> {
        let _guard = self.lock_writes();
        let snapshot = self.snapshot()?;
        refuse_unreadable(&snapshot, &unseen.move_id)?;
        let existing = snapshot
            .records
            .moves
            .iter()
            .find(|entry| entry.record.move_id == unseen.move_id)
            .map(|entry| (*entry.record).clone());
        let mut settled = existing.unwrap_or_else(|| unseen.clone());
        if settled.role != MoveRole::Target {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a move is resolved by its target only",
            ));
        }
        if let Some(outcome) = settled.answered() {
            return Ok(if self.resync(&snapshot)? {
                ResolveResult::Settled(outcome)
            } else {
                ResolveResult::NotSettled
            });
        }
        settled.outcome = Some(MoveOutcome::Revoked);
        settled.step = MoveStep::Revoked;
        now.clone_into(&mut settled.updated_at);
        let mut records = snapshot.records.clone();
        upsert_move(&mut records, &settled);
        Ok(match self.write_entries(records, &snapshot)? {
            MetadataWriteOutcome::Synced => ResolveResult::Settled(MoveOutcome::Revoked),
            MetadataWriteOutcome::CommittedDurabilityUncertain(_) => ResolveResult::NotSettled,
        })
    }

    /// Forgets, in one rewrite, the settled move records nothing needs any
    /// more, and returns their ids.
    ///
    /// A record goes once it is settled, the other host of the move is known to
    /// hold its outcome and `aged` says its last change is old enough. The
    /// record of a session that moved away and is gone here is not removed
    /// then: it is marked forgotten and keeps only that the session left. While
    /// more than `max_records` remain, the oldest of those whose loss changes
    /// no later answer go too, whatever their age: a revocation and an
    /// acknowledged rollback. Never gone: the move custody names, the latest
    /// move with each peer of a session that exists, a move with a notice still
    /// to deliver, and a move `keep` names.
    ///
    /// # Errors
    ///
    /// Returns the store read or write error.
    pub fn prune_moves(
        &self,
        aged: impl Fn(&str) -> bool,
        max_records: usize,
        keep: &BTreeSet<String>,
    ) -> io::Result<StoreMutation<Vec<String>>> {
        let _guard = self.lock_writes();
        let snapshot = self.snapshot()?;
        let prunable = prunable_moves(&snapshot.records, keep);
        let existing: BTreeSet<&str> = snapshot
            .records
            .sessions
            .iter()
            .map(|entry| entry.record.session_id.as_str())
            .collect();
        let departed = |record: &MoveRecord| {
            record.role == MoveRole::Source
                && record.step == MoveStep::Away
                && !existing.contains(record.session_id.as_str())
        };
        let mut gone: BTreeSet<String> = prunable
            .iter()
            .filter(|record| aged(&record.updated_at) && !departed(record))
            .map(|record| record.move_id.clone())
            .collect();
        let forget: BTreeSet<String> = prunable
            .iter()
            .filter(|record| aged(&record.updated_at) && departed(record) && !record.forgotten)
            .map(|record| record.move_id.clone())
            .collect();
        let mut over = (snapshot.records.moves.len() - gone.len()).saturating_sub(max_records);
        let mut early: Vec<&MoveRecord> = prunable
            .iter()
            .copied()
            .filter(|record| {
                !gone.contains(&record.move_id) && (same_answer_without(record) || record.forgotten)
            })
            .collect();
        early.sort_by(|left, right| left.updated_at.cmp(&right.updated_at));
        for record in early {
            if over == 0 {
                break;
            }
            gone.insert(record.move_id.clone());
            over -= 1;
        }
        // A line nothing can read may hold what protects a record.
        for record in &prunable {
            if gone.contains(&record.move_id)
                && (refuse_unreadable(&snapshot, &record.move_id).is_err()
                    || refuse_unreadable(&snapshot, &record.session_id).is_err())
            {
                gone.remove(&record.move_id);
            }
        }
        if gone.is_empty() && forget.is_empty() {
            return Ok(StoreMutation::Synced(Vec::new()));
        }
        let mut records = snapshot.records.clone();
        records
            .moves
            .retain(|entry| !gone.contains(&entry.record.move_id));
        let stripped: Vec<MoveRecord> = records
            .moves
            .iter()
            .filter(|entry| forget.contains(&entry.record.move_id))
            .map(|entry| {
                let mut record = (*entry.record).clone();
                record.forgotten = true;
                record.sent = None;
                record.request = None;
                record.manifest_digest = None;
                record.reason = None;
                record
            })
            .collect();
        for record in &stripped {
            upsert_move(&mut records, record);
        }
        Ok(self
            .write_entries(records, &snapshot)?
            .with_value(gone.into_iter().collect()))
    }

    /// Rewrites the store as it is, so a settled answer is durable before it is
    /// given: the write that settled it may not have reached the disk.
    fn resync(&self, snapshot: &Snapshot) -> io::Result<bool> {
        Ok(matches!(
            self.write_entries(snapshot.records.clone(), snapshot)?,
            MetadataWriteOutcome::Synced
        ))
    }
}

/// Inserts or replaces `record`, unless that would change a settled outcome.
fn upsert_move(records: &mut Records, record: &MoveRecord) -> bool {
    match records
        .moves
        .iter_mut()
        .find(|entry| entry.record.move_id == record.move_id)
    {
        Some(existing) => {
            if existing.record.outcome.is_some() && existing.record.outcome != record.outcome {
                return false;
            }
            existing.replace(record.clone());
        }
        None => records.moves.push(Entry::new(record.clone())),
    }
    true
}

fn highest_epoch(records: &Records, session_id: &str) -> u64 {
    let recorded = records
        .sessions
        .iter()
        .filter(|entry| entry.record.session_id == session_id)
        .filter_map(|entry| entry.record.custody.as_ref())
        .map(|custody| custody.epoch);
    let committed = records
        .moves
        .iter()
        .filter(|entry| {
            entry.record.session_id == session_id
                && entry.record.answered() == Some(MoveOutcome::Committed)
        })
        .map(|entry| entry.record.epoch_to);
    let taken_back = records
        .moves
        .iter()
        .filter(|entry| entry.record.session_id == session_id)
        .filter_map(|entry| entry.record.notice_epoch);
    recorded
        .chain(committed)
        .chain(taken_back)
        .max()
        .unwrap_or(0)
}

/// Fails when a line no loader accepts may be a record about `id`: what it says
/// is unknown, so it never counts as absent.
/// The records [`Store::prune_moves`] may forget once they are old.
fn prunable_moves<'a>(records: &'a Records, keep: &BTreeSet<String>) -> Vec<&'a MoveRecord> {
    let named: BTreeSet<&str> = records
        .sessions
        .iter()
        .filter_map(|entry| entry.record.custody.as_ref())
        .filter_map(|custody| custody.move_id.as_deref())
        .collect();
    let existing: BTreeSet<&str> = records
        .sessions
        .iter()
        .map(|entry| entry.record.session_id.as_str())
        .collect();
    let mut latest: BTreeMap<(&str, &str), &MoveRecord> = BTreeMap::new();
    for entry in &records.moves {
        let record: &MoveRecord = &entry.record;
        if !existing.contains(record.session_id.as_str()) {
            continue;
        }
        let kept = latest
            .entry((record.session_id.as_str(), record.peer.host_id.as_str()))
            .or_insert(record);
        if (record.epoch_to, &record.updated_at) > (kept.epoch_to, &kept.updated_at) {
            *kept = record;
        }
    }
    let latest: BTreeSet<&str> = latest
        .values()
        .map(|record| record.move_id.as_str())
        .collect();
    records
        .moves
        .iter()
        .map(|entry| &*entry.record)
        .filter(|record| {
            let id = record.move_id.as_str();
            is_forgettable(record)
                && !named.contains(id)
                && !latest.contains(id)
                && !keep.contains(id)
        })
        .collect()
}

/// Whether the move is over on this host and the other one is known to hold
/// its outcome, or would get the same answer without the record.
fn is_forgettable(record: &MoveRecord) -> bool {
    if record.notice_epoch.is_some() && !record.peer_acknowledged {
        return false;
    }
    match record.role {
        MoveRole::Source => match record.step {
            MoveStep::Away => record.peer_acknowledged,
            MoveStep::RolledBack => record.peer_acknowledged || record.sent.is_none(),
            MoveStep::TakenBack => true,
            _ => false,
        },
        MoveRole::Target => match record.outcome {
            // A target asked about a move it does not know revokes it.
            Some(MoveOutcome::Revoked) => true,
            // Forgotten before its source knows of the commit, this move
            // would be answered as revoked and run on both hosts.
            Some(MoveOutcome::Committed) => {
                record.peer_acknowledged
                    && record.notice_epoch.is_none()
                    && matches!(
                        record.step,
                        MoveStep::Running | MoveStep::NeedsAttention | MoveStep::StartFailed
                    )
            }
            None => false,
        },
    }
}

/// Whether every later question about the move is answered alike with and
/// without the record, so it may go before it is old.
fn same_answer_without(record: &MoveRecord) -> bool {
    match record.role {
        MoveRole::Source => record.step == MoveStep::RolledBack,
        MoveRole::Target => record.outcome == Some(MoveOutcome::Revoked),
    }
}

fn refuse_unreadable(snapshot: &Snapshot, id: &str) -> io::Result<()> {
    let unreadable = snapshot.rejected.iter().any(|line| {
        line.text.contains(id)
            || !serde_json::from_str::<serde_json::Value>(&line.text)
                .is_ok_and(|value| value.is_object())
    });
    if unreadable {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the metadata store holds an unreadable line that may name this session or move",
        ));
    }
    Ok(())
}
