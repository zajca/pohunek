//! Starting a session here while the host that owns it does not answer.
//!
//! The newest state this host holds of it is used: a move of that host that was
//! staged completely and never committed, or else the checkpoint it sent ahead.
//! A staged move is committed as it stands. A checkpoint is an incoming move
//! without a source: its files are staged and committed as a move's are, at an
//! epoch above everything known. Either way the commit leaves the owner a notice
//! that it was superseded, and no other move of that host can commit any more.

// Rust guideline compliant 2026-12-23

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use protocol::{
    CustodyState, HandoverOutcome, HostRef, MoveStep, PreparedSession, ProtocolError, SessionId,
    SessionInfo,
};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use super::custody::checked_move_ids;
use super::move_source::gave_up;
use super::move_stream::{blocking, content_error, stored_manifest_in};
use super::{timestamp_now, SessionRegistry};
use crate::checkpoint::{ContentError, Staging};
use crate::store::{MoveOutcome, MoveRecord, MoveRequester, MoveRole};

/// What this host holds of a session and could start it from.
#[derive(Debug, Clone)]
pub(crate) struct Held {
    pub(crate) peer: HostRef,
    pub(crate) captured_at: String,
    pub(crate) name: Option<String>,
    from: From,
    /// Moves of `peer` that brought the session here and have no outcome.
    open: Vec<String>,
    epoch: u64,
    manifest_digest: String,
}

/// Where the state a take-over starts from lies.
#[derive(Debug, Clone, PartialEq, Eq)]
enum From {
    /// A checkpoint sent ahead.
    Checkpoint(String),
    /// A move that is staged and was never committed.
    Staged(String),
}

impl Held {
    /// Whether the owner has a move here that has no outcome.
    pub(crate) fn moving(&self) -> bool {
        !self.open.is_empty()
    }

    /// How old the state is by this host's clock.
    pub(crate) fn age_seconds(&self) -> u64 {
        OffsetDateTime::parse(&self.captured_at, &Rfc3339).map_or(0, |captured| {
            u64::try_from((OffsetDateTime::now_utc() - captured).whole_seconds()).unwrap_or(0)
        })
    }
}

fn refused(reason: &'static str) -> ProtocolError {
    ProtocolError::session_take_over_refused(reason)
}

/// This host as the take-over names it to the owner.
fn own_ref(host_id: &str, overlay: &str) -> HostRef {
    HostRef {
        host_id: host_id.to_owned(),
        overlay: overlay.to_owned(),
        peer_id: String::new(),
        label: host_id.to_owned(),
    }
}

/// Copies what a preparation holds into the directory of the move that uses it,
/// so that a failed take-over leaves the preparation as it was.
fn copy_files(from: &Path, into: &Path) -> Result<(), ContentError> {
    let listing = std::fs::read_dir(from).map_err(ContentError::io("list what is prepared"))?;
    for entry in listing {
        let entry = entry.map_err(ContentError::io("list what is prepared"))?;
        let regular = entry
            .file_type()
            .map_err(ContentError::io("list what is prepared"))?
            .is_file();
        if regular {
            std::fs::copy(entry.path(), into.join(entry.file_name()))
                .map_err(ContentError::io("copy a prepared part"))?;
        }
    }
    Ok(())
}

impl SessionRegistry {
    /// The newest state this host could start `id` from.
    ///
    /// # Errors
    ///
    /// Returns `session_take_over_refused` (`not_prepared`, `owned_here` or
    /// `move_running`), or a store or staging error.
    pub(crate) async fn take_over_plan(&self, id: &SessionId) -> Result<Held, ProtocolError> {
        let here = self
            .inner
            .sessions
            .read()
            .await
            .get(id)
            .is_some_and(|entry| !gave_up(entry.custody.as_deref()));
        if here {
            return Err(refused("owned_here"));
        }
        let incoming: Vec<MoveRecord> = self
            .load_moves()
            .await?
            .into_iter()
            .filter(|record| {
                record.session_id == id.0
                    && record.role == MoveRole::Target
                    && record.outcome.is_none()
                    && record.checkpoint_id.is_none()
            })
            .collect();
        let staged = self.staged_of(&incoming).await?;
        let sent_ahead = self.sent_ahead_of(id).await?;
        let mut held = match (staged, sent_ahead) {
            (Some(staged), Some(sent)) if sent.captured_at > staged.captured_at => sent,
            (Some(staged), _) => staged,
            (None, Some(sent)) => sent,
            (None, None) => return Err(refused("not_prepared")),
        };
        // Only the host that was asked and did not answer is given up on.
        if incoming
            .iter()
            .any(|record| record.peer.host_id != held.peer.host_id)
        {
            return Err(refused("move_running"));
        }
        held.open = incoming.into_iter().map(|record| record.move_id).collect();
        Ok(held)
    }

    /// The newest of `incoming` whose content is here and verified.
    async fn staged_of(&self, incoming: &[MoveRecord]) -> Result<Option<Held>, ProtocolError> {
        let Some((record, digest)) = incoming
            .iter()
            .filter(|record| record.step == MoveStep::Staged)
            .filter_map(|record| Some((record, record.manifest_digest.clone()?)))
            .max_by(|(one, _), (other, _)| one.created_at.cmp(&other.created_at))
        else {
            return Ok(None);
        };
        let directory = self.move_root()?.join(&record.move_id);
        let held = self
            .held_in(
                directory,
                digest,
                From::Staged(record.move_id.clone()),
                record.peer.clone(),
                record.epoch_from,
            )
            .await?;
        Ok(Some(held))
    }

    /// The newest complete checkpoint of `id`.
    async fn sent_ahead_of(&self, id: &SessionId) -> Result<Option<Held>, ProtocolError> {
        let Some((peer, slot)) = self
            .checkpoint_records()
            .await?
            .into_iter()
            .filter(|record| record.role == MoveRole::Target && record.session_id == id.0)
            .filter_map(|record| Some((record.peer, record.complete?)))
            .max_by(|(_, one), (_, other)| {
                (one.epoch, &one.captured_at).cmp(&(other.epoch, &other.captured_at))
            })
        else {
            return Ok(None);
        };
        let Some(digest) = slot.manifest_digest.clone() else {
            return Ok(None);
        };
        let directory = self.prepared_root()?.join(&slot.checkpoint_id);
        let mut held = self
            .held_in(
                directory,
                digest,
                From::Checkpoint(slot.checkpoint_id),
                peer,
                slot.epoch,
            )
            .await?;
        held.captured_at = slot.captured_at;
        Ok(Some(held))
    }

    async fn held_in(
        &self,
        directory: PathBuf,
        manifest_digest: String,
        from: From,
        peer: HostRef,
        epoch: u64,
    ) -> Result<Held, ProtocolError> {
        let digest = manifest_digest.clone();
        let manifest = blocking(move || stored_manifest_in(&directory, &digest)).await?;
        Ok(Held {
            peer,
            captured_at: manifest.created_at,
            name: manifest
                .record
                .get("name")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
            from,
            open: Vec::new(),
            epoch,
            manifest_digest,
        })
    }

    /// What this host could take over, by session id. A preparation that cannot
    /// be read is left out.
    ///
    /// # Errors
    ///
    /// Returns the store error.
    pub(crate) async fn prepared_sessions(&self) -> Result<Vec<PreparedSession>, ProtocolError> {
        let ids: BTreeSet<String> = self
            .checkpoint_records()
            .await?
            .into_iter()
            .filter(|record| record.role == MoveRole::Target && record.complete.is_some())
            .map(|record| record.session_id)
            .collect();
        let mut prepared = Vec::new();
        for id in ids.into_iter().map(SessionId) {
            match self.take_over_plan(&id).await {
                Ok(held) => prepared.push(PreparedSession {
                    age_seconds: held.age_seconds(),
                    session_id: id,
                    name: held.name,
                    peer: held.peer,
                    captured_at: held.captured_at,
                }),
                Err(error) if error.code == "session_take_over_refused" => {}
                Err(error) => {
                    tracing::warn!(session_id = %id.0, code = %error.code, "a preparation cannot be read");
                }
            }
        }
        Ok(prepared)
    }

    /// Starts `id` here from `held`. The work goes on when the caller's
    /// connection drops.
    ///
    /// # Errors
    ///
    /// Returns `session_take_over_refused`, the refusal of the import or the
    /// store error; the host is then as it was.
    pub(crate) async fn take_over(
        &self,
        id: &SessionId,
        held: Held,
        own_host_id: &str,
    ) -> Result<SessionInfo, ProtocolError> {
        let registry = self.clone();
        let (id, own) = (id.clone(), own_host_id.to_owned());
        tokio::spawn(async move { registry.run_take_over(&id, &held, &own).await })
            .await
            .map_err(|_joined| refused("failed"))?
    }

    async fn run_take_over(
        &self,
        id: &SessionId,
        held: &Held,
        own_host_id: &str,
    ) -> Result<SessionInfo, ProtocolError> {
        let source = held.peer.clone();
        let digest = held.manifest_digest.clone();
        let move_id = match &held.from {
            From::Staged(move_id) => {
                self.adopt_staged(id, held, move_id, own_host_id).await?;
                move_id.clone()
            }
            From::Checkpoint(checkpoint_id) => {
                let move_id = ulid::Ulid::new().to_string();
                self.open_take_over(id, held, checkpoint_id, &move_id, own_host_id)
                    .await?;
                move_id
            }
        };
        let made = async {
            if matches!(held.from, From::Checkpoint(_)) {
                self.stage_incoming_move(
                    id.clone(),
                    move_id.clone(),
                    digest.clone(),
                    source.clone(),
                )
                .await?;
            }
            self.commit_incoming_move(id.clone(), move_id.clone(), digest, source.clone())
                .await
        };
        match made.await {
            Ok(Some(HandoverOutcome::Committed)) => {
                // The owner is told as soon as it can be reached.
                self.inner.move_written.notify_one();
                self.start_moved_in(&move_id).await;
                // The owner may have been heard of in between.
                match self.entry_custody(id).await? {
                    Some(custody)
                        if matches!(
                            custody.state,
                            CustodyState::Conflict | CustodyState::Superseded
                        ) =>
                    {
                        let claimant = custody
                            .peer
                            .map_or_else(|| "unknown".to_owned(), |peer| peer.label);
                        Err(ProtocolError::session_take_over_conflict(
                            &id.0,
                            &claimant,
                            self.has_live_runtime(id).await,
                        ))
                    }
                    _ => self.inspect(id).await,
                }
            }
            Ok(None) => Err(refused("outcome_unknown")),
            Ok(Some(HandoverOutcome::Revoked)) => Err(refused("revoked")),
            Err(error) => {
                if let Err(left) = self.abandon_take_over(id, &move_id).await {
                    tracing::warn!(code = %left.code, "a failed take-over stays open");
                }
                Err(error)
            }
        }
    }

    /// Records the move that brings `held` in, with copies of its files.
    async fn open_take_over(
        &self,
        id: &SessionId,
        held: &Held,
        checkpoint_id: &str,
        move_id: &str,
        own_host_id: &str,
    ) -> Result<(), ProtocolError> {
        let root = self.move_root()?;
        self.end_open_moves(id, &held.open).await?;
        let _guard = self.lock_lifecycle(id).await;
        let now_held = self.take_over_plan(id).await?;
        if now_held.from != held.from {
            return Err(refused("preparation_changed"));
        }
        // A revocation that did not reach the disk ends nothing.
        if now_held.moving() {
            return Err(refused("move_running"));
        }
        let session_id = id.0.clone();
        let owned = self
            .with_store(move |store| store.highest_owned_epoch(&session_id))
            .await?;
        let custody = self
            .entry_custody(id)
            .await
            .ok()
            .flatten()
            .map_or(0, |custody| custody.epoch);
        // Also a move of the owner that was revoked here: it may still wait
        // there for an answer, under the epoch it was to have.
        let moved = self
            .load_moves()
            .await?
            .into_iter()
            .filter(|record| record.session_id == id.0 && record.role == MoveRole::Target)
            .map(|record| record.epoch_to)
            .max()
            .unwrap_or(0);
        let epoch_to = held
            .epoch
            .saturating_add(1)
            .max(moved)
            .max(owned.saturating_add(1))
            .max(custody.saturating_add(1));
        checked_move_ids(id, move_id, epoch_to)?;
        let from = self.prepared_root()?.join(checkpoint_id);
        let staging = Staging::open(&root, self.inner.config.move_limits)
            .map_err(|error| content_error(&error))?;
        let area_of = move_id.to_owned();
        blocking(move || copy_files(&from, staging.area(&area_of)?.path())).await?;
        let now = timestamp_now();
        let own = own_ref(own_host_id, &held.peer.overlay);
        self.write_incoming(MoveRecord {
            schema_version: crate::store::STORE_SCHEMA_VERSION,
            move_id: move_id.to_owned(),
            session_id: id.0.clone(),
            role: MoveRole::Target,
            epoch_from: held.epoch,
            epoch_to,
            peer: held.peer.clone(),
            step: MoveStep::Staging,
            manifest_digest: Some(held.manifest_digest.clone()),
            reason: None,
            requested_by: MoveRequester::Owner,
            outcome: None,
            restart_on_rollback: false,
            interrupted: false,
            request: None,
            sent: None,
            notice_epoch: None,
            notice_owner: Some(own),
            created_at: now.clone(),
            updated_at: now,
            peer_acknowledged: false,
            archived: false,
            post_create: None,
            forgotten: false,
            peer_newer_work: false,
            checkpoint_id: Some(checkpoint_id.to_owned()),
        })
        .await
    }

    /// Marks the staged move `move_id` as taken over: its commit then owes the
    /// owner the word that it was superseded.
    async fn adopt_staged(
        &self,
        id: &SessionId,
        held: &Held,
        move_id: &str,
        own_host_id: &str,
    ) -> Result<(), ProtocolError> {
        let others: Vec<String> = held
            .open
            .iter()
            .filter(|open| *open != move_id)
            .cloned()
            .collect();
        self.end_open_moves(id, &others).await?;
        let _guard = self.lock_lifecycle(id).await;
        if self.take_over_plan(id).await?.from != held.from {
            return Err(refused("preparation_changed"));
        }
        // The move may have waited for days: what the owner set since holds.
        self.refuse_sandboxed_staged(move_id).await?;
        let Some(mut record) = self.find_move(move_id).await? else {
            return Err(refused("preparation_changed"));
        };
        record.notice_owner = Some(own_ref(own_host_id, &held.peer.overlay));
        record.updated_at = timestamp_now();
        self.write_incoming(record).await
    }

    /// Ends the moves `open` of a host that does not answer: none of them can
    /// commit any more, and what they brought is removed.
    async fn end_open_moves(&self, id: &SessionId, open: &[String]) -> Result<(), ProtocolError> {
        // Also a take-over a daemon which ended left open would block this one.
        let stale = self.load_moves().await?.into_iter().filter(|record| {
            record.session_id == id.0
                && record.role == MoveRole::Target
                && record.outcome.is_none()
                && record.checkpoint_id.is_some()
        });
        let stale: Vec<String> = stale.map(|record| record.move_id).collect();
        for move_id in open.iter().chain(&stale) {
            self.abandon_take_over(id, move_id).await?;
        }
        Ok(())
    }

    /// Revokes the incoming move `move_id` that did not commit and removes
    /// what it staged.
    async fn abandon_take_over(&self, id: &SessionId, move_id: &str) -> Result<(), ProtocolError> {
        {
            let _guard = self.lock_lifecycle(id).await;
            let Some(record) = self.find_move(move_id).await? else {
                return Ok(());
            };
            let outcome = self
                .resolve_incoming_locked(
                    id,
                    move_id,
                    record.epoch_from,
                    record.epoch_to,
                    record.peer,
                )
                .await?;
            if outcome != Some(HandoverOutcome::Revoked) {
                return Ok(());
            }
        }
        debug_assert!(!matches!(
            self.find_move(move_id)
                .await?
                .and_then(|record| record.outcome),
            Some(MoveOutcome::Committed)
        ));
        self.discard_incoming(move_id).await
    }
}
