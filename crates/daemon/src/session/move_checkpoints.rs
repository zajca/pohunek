//! The records of preparations on both ends: what a host holds of a session,
//! what replaces it and when it is released.
//!
//! A record names a checkpoint as `pending` before its first byte and as
//! `complete` once everything is kept, so a daemon that restarts in between
//! knows what to release. One `complete` checkpoint is held per session and
//! other host; a new one replaces it.

// Rust guideline compliant 2026-12-23

use std::path::{Path, PathBuf};

use protocol::{HandoverTakenOver, HostRef, ProtocolError, SessionId, SessionPreparation};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use super::custody::same_host;
use super::move_departure::Departure;
use super::move_prepared::{new_record, new_slot, refused, remove_directory, superseded};
use super::move_source::{gave_up, owns};
use super::move_stream::blocking;
use super::{timestamp_now, SessionRegistry};
use crate::checkpoint::{release_kept, ContentError};
use crate::store::{
    CheckpointRecord, CheckpointSlot, MoveOutcome, MoveRole, SentCheckpoint, StoreMutation,
};

/// Prefix of the scratch directories of git runs.
const SCRATCH_PREFIX: &str = "scratch-";

/// The directories below `root` and when each last changed.
fn directories(root: &Path) -> Result<Vec<(String, std::time::SystemTime)>, ContentError> {
    let listing = match std::fs::read_dir(root) {
        Ok(listing) => listing,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(ContentError::io("list the preparations")(error)),
    };
    let mut found = Vec::new();
    for entry in listing {
        let entry = entry.map_err(ContentError::io("list the preparations"))?;
        let modified = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .map_err(ContentError::io("list the preparations"))?;
        if let Ok(name) = entry.file_name().into_string() {
            found.push((name, modified));
        }
    }
    Ok(found)
}

impl SessionRegistry {
    /// Shows clients what this host has sent ahead of `id`: of several hosts,
    /// the one it last dealt with.
    pub(crate) async fn show_preparation(&self, id: &SessionId) {
        let records = match self.checkpoint_records().await {
            Ok(records) => records,
            Err(error) => {
                tracing::warn!(code = %error.code, "preparations cannot be read");
                return;
            }
        };
        let view = records
            .into_iter()
            .filter(|record| record.role == MoveRole::Source && record.session_id == id.0)
            .filter(|record| {
                record.complete.is_some() || record.pending.is_some() || record.paused.is_some()
            })
            .max_by(|one, other| one.updated_at.cmp(&other.updated_at))
            .map(|record| {
                let (prepared_at, credential_files) =
                    record.complete.map_or((None, Vec::new()), |slot| {
                        (Some(slot.captured_at), slot.credential_files)
                    });
                Box::new(SessionPreparation {
                    prepared_at,
                    credential_files,
                    peer: record.peer,
                    paused: record.paused,
                })
            });
        let published = {
            let mut sessions = self.inner.sessions.write().await;
            sessions
                .get_mut(id)
                .filter(|entry| entry.info.preparation != view)
                .map(|entry| {
                    entry.info.preparation = view;
                    entry.published_info()
                })
        };
        if let Some(info) = published {
            self.emit(protocol::event::SESSION_UPDATED, &info);
        }
    }

    /// [`Self::show_preparation`] of every session that has one, after a start.
    pub(crate) async fn show_preparations(&self) {
        let Ok(records) = self.checkpoint_records().await else {
            return;
        };
        for record in records {
            if record.role == MoveRole::Source {
                self.show_preparation(&SessionId(record.session_id)).await;
            }
        }
    }

    /// What this host holds of `session_id` with `peer` in the given role.
    pub(crate) async fn prepared_record(
        &self,
        session_id: &SessionId,
        role: MoveRole,
        peer: &HostRef,
    ) -> Result<Option<CheckpointRecord>, ProtocolError> {
        let (id, host) = (session_id.0.clone(), peer.host_id.clone());
        let record = self
            .with_store(move |store| {
                Ok(store
                    .load_checkpoints()?
                    .into_iter()
                    .find(|record| record.same_key(&id, role, &host)))
            })
            .await?;
        match record {
            Some(record) if !same_host(&record.peer, peer) => {
                Err(ProtocolError::move_peer_not_allowed("another_peer"))
            }
            record => Ok(record),
        }
    }

    pub(super) async fn write_prepared(
        &self,
        mut record: CheckpointRecord,
    ) -> Result<(), ProtocolError> {
        record.updated_at = timestamp_now();
        let id = SessionId(record.session_id.clone());
        let persist = self.inner.persist_lock.lock().await;
        let written = self
            .with_store(move |store| store.record_checkpoint(&record))
            .await?;
        drop(persist);
        self.show_preparation(&id).await;
        match written {
            StoreMutation::Synced(()) => Ok(()),
            StoreMutation::CommittedDurabilityUncertain { .. } => Err(refused(
                "prepare_record_not_durable",
                "the preparation could not be written durably; try again",
            )),
        }
    }

    /// Stops the stream of the pending checkpoint and drops what it brought.
    pub(super) async fn discard_pending(
        &self,
        record: &mut CheckpointRecord,
        root: &Path,
    ) -> Result<(), ProtocolError> {
        let Some(slot) = record.pending.take() else {
            return Ok(());
        };
        let (_cancel, _writer) = self.claim_writer(&slot.checkpoint_id).await;
        self.drop_checkpoint(record, &slot, root).await?;
        self.forget_writer(&slot.checkpoint_id);
        Ok(())
    }

    /// Releases what `slot` keeps and removes its files.
    async fn drop_checkpoint(
        &self,
        record: &CheckpointRecord,
        slot: &CheckpointSlot,
        root: &Path,
    ) -> Result<(), ProtocolError> {
        self.release_prepared(record, slot, slot.kept.clone())
            .await?;
        let directory = root.join(&slot.checkpoint_id);
        blocking(move || remove_directory(&directory)).await
    }

    /// Releases the kept packs of the checkpoints `released` in the repository
    /// of `slot`. A repository that is gone took its packs with it.
    async fn release_prepared(
        &self,
        record: &CheckpointRecord,
        slot: &CheckpointSlot,
        released: Vec<String>,
    ) -> Result<(), ProtocolError> {
        let Some(repo) = slot.kept_in.as_deref().map(PathBuf::from) else {
            return Ok(());
        };
        if !repo.exists() {
            return Ok(());
        }
        let context = self.move_context().await;
        let root = self.prepared_root()?;
        let session_id = record.session_id.clone();
        blocking(move || {
            // The directory of the first preparation may be gone by now.
            std::fs::create_dir_all(&root).map_err(ContentError::io("open the preparations"))?;
            release_kept(&context, &repo, &root, &session_id, |id| {
                released.iter().any(|released| released == id)
            })
        })
        .await
    }

    /// Releases what was sent to this host of a session it now owns, or too
    /// long ago, and removes what no record names.
    pub(crate) async fn release_obsolete_preparations(&self) -> Result<(), ProtocolError> {
        for record in self.checkpoint_records().await? {
            if record.role != MoveRole::Target {
                continue;
            }
            let id = SessionId(record.session_id.clone());
            // A move that is arriving may build on it.
            let arriving = self.load_moves().await?.into_iter().any(|open| {
                open.session_id == id.0 && open.role == MoveRole::Target && open.outcome.is_none()
            });
            if arriving || !(self.owns_session(&id).await || self.expired(&record)) {
                continue;
            }
            if let Err(error) = self.drop_record(&id, record.role, &record.peer).await {
                tracing::warn!(
                    session_id = %id.0,
                    code = %error.code,
                    "an obsolete preparation stays kept"
                );
            }
        }
        self.sweep_prepared().await
    }

    /// Whether `record` has not changed for longer than a preparation is held.
    pub(crate) fn expired(&self, record: &CheckpointRecord) -> bool {
        let oldest = OffsetDateTime::now_utc() - self.inner.config.move_limits.prepared_max_age;
        OffsetDateTime::parse(&record.updated_at, &Rfc3339).is_ok_and(|written| written < oldest)
    }

    async fn owns_session(&self, id: &SessionId) -> bool {
        self.inner
            .sessions
            .read()
            .await
            .get(id)
            .is_some_and(|entry| owns(entry.custody.as_deref()))
    }

    /// Whether what was sent ahead of `id` can still serve a move from here.
    pub(crate) async fn may_send(&self, id: &SessionId) -> bool {
        self.inner
            .sessions
            .read()
            .await
            .get(id)
            .is_some_and(|entry| !gave_up(entry.custody.as_deref()))
    }

    /// Releases and forgets what this host sent of `session_id` to `peer`.
    pub(crate) async fn forget_sent_preparation(
        &self,
        session_id: &SessionId,
        peer: &HostRef,
    ) -> Result<(), ProtocolError> {
        self.drop_record(session_id, MoveRole::Source, peer)
            .await
            .map(drop)
    }

    /// Makes `slot` the checkpoint the record holds and releases what it
    /// replaces. `linked` says it builds on the one held before. The caller
    /// holds the lifecycle lock.
    pub(super) async fn promote(
        &self,
        mut record: CheckpointRecord,
        mut slot: CheckpointSlot,
        linked: bool,
    ) -> Result<(), ProtocolError> {
        let held = record.complete.take();
        record.pending = None;
        match &held {
            Some(held) if linked => {
                slot.chain_bytes = slot.chain_bytes.saturating_add(held.chain_bytes);
                slot.full_bytes = held.full_bytes;
            }
            _ => slot.full_bytes = slot.chain_bytes,
        }
        record.paused = None;
        // The replaced checkpoints stay named until they are released.
        let replaced = held.as_ref().map_or(Vec::new(), |held| held.kept.clone());
        slot.kept.extend(replaced.iter().cloned());
        record.complete = Some(slot.clone());
        self.write_prepared(record.clone()).await?;
        if let Some(held) = held {
            let directory = self.prepared_root()?.join(held.checkpoint_id);
            blocking(move || remove_directory(&directory)).await?;
        }
        // A full capture builds on no earlier one.
        if !linked && !replaced.is_empty() {
            self.release_prepared(&record, &slot, replaced).await?;
            slot.kept = vec![slot.checkpoint_id.clone()];
            record.complete = Some(slot);
            self.write_prepared(record).await?;
        }
        Ok(())
    }

    /// Records the capture `checkpoint_id` of `departure` this host is about to
    /// keep and send to `peer`, dropping one that never arrived. Returns the
    /// commit the capture may link to.
    pub(crate) async fn begin_sent_preparation(
        &self,
        departure: &Departure,
        peer: &HostRef,
        checkpoint_id: &str,
        epoch: u64,
    ) -> Result<Option<String>, ProtocolError> {
        let session_id = &departure.session_id;
        let root = self.prepared_root()?;
        let _guard = self.lock_lifecycle(session_id).await;
        let mut record = self
            .prepared_record(session_id, MoveRole::Source, peer)
            .await?
            .unwrap_or_else(|| new_record(session_id, MoveRole::Source, peer));
        self.discard_pending(&mut record, &root).await?;
        let mut slot = new_slot(checkpoint_id, epoch);
        slot.repository = Some(departure.repository.clone());
        slot.kept_in = Some(departure.worktree.repository.display().to_string());
        slot.credential_files.clone_from(&departure.credentials);
        record.pending = Some(slot);
        record.sent.push(SentCheckpoint {
            checkpoint_id: checkpoint_id.to_owned(),
            tree_digest: departure.state.digest(),
            conversation_bytes: departure.conversation_bytes,
        });
        // Once the later captures outweigh the one that holds everything, a
        // new full one costs less than what the chain drags along.
        let linkable = record
            .complete
            .as_ref()
            .filter(|slot| slot.chain_bytes <= slot.full_bytes.saturating_mul(2))
            .and_then(|slot| slot.prepared_commit.clone());
        self.write_prepared(record).await?;
        Ok(linkable)
    }

    /// The capture `checkpoint_id` arrived at `peer`: it becomes the one this
    /// host links the next capture to. Its files are not needed here.
    #[expect(
        clippy::too_many_arguments,
        reason = "the fields of one arrived capture"
    )]
    pub(crate) async fn finish_sent_preparation(
        &self,
        session_id: &SessionId,
        peer: &HostRef,
        checkpoint_id: &str,
        manifest_digest: String,
        prepared_commit: String,
        bytes: u64,
        bundle_bytes: u64,
        linked: bool,
    ) -> Result<(), ProtocolError> {
        let directory = self.prepared_root()?.join(checkpoint_id);
        let _guard = self.lock_lifecycle(session_id).await;
        let mut record = self
            .prepared_record(session_id, MoveRole::Source, peer)
            .await?
            .ok_or_else(superseded)?;
        let mut slot = record
            .pending
            .take_if(|slot| slot.checkpoint_id == checkpoint_id)
            .ok_or_else(superseded)?;
        slot.manifest_digest = Some(manifest_digest);
        slot.prepared_commit = Some(prepared_commit);
        slot.bytes = bytes;
        slot.chain_bytes = bundle_bytes;
        // The other host holds this one or a later one from now on.
        record
            .sent
            .retain(|sent| sent.checkpoint_id == checkpoint_id);
        self.promote(record, slot, linked).await?;
        blocking(move || remove_directory(&directory)).await
    }

    /// Releases a capture that did not arrive. `unsent` names it when the other
    /// host was never asked to keep it, so it cannot hold it.
    pub(crate) async fn abandon_sent_preparation(
        &self,
        session_id: &SessionId,
        peer: &HostRef,
        unsent: Option<&str>,
    ) -> Result<(), ProtocolError> {
        let root = self.prepared_root()?;
        let _guard = self.lock_lifecycle(session_id).await;
        let Some(mut record) = self
            .prepared_record(session_id, MoveRole::Source, peer)
            .await?
        else {
            return Ok(());
        };
        self.discard_pending(&mut record, &root).await?;
        record
            .sent
            .retain(|sent| Some(sent.checkpoint_id.as_str()) != unsent);
        self.write_prepared(record).await
    }

    /// Releases what this host keeps of the captures it sent `peer` of
    /// `session_id`, and keeps the trace of them: the other host has not said
    /// that it dropped them.
    pub(crate) async fn release_sent_preparation(
        &self,
        session_id: &SessionId,
        peer: &HostRef,
    ) -> Result<(), ProtocolError> {
        let root = self.prepared_root()?;
        let _guard = self.lock_lifecycle(session_id).await;
        let Some(mut record) = self
            .prepared_record(session_id, MoveRole::Source, peer)
            .await?
        else {
            return Ok(());
        };
        if record.pending.is_none() && record.complete.is_none() {
            return Ok(());
        }
        self.discard_pending(&mut record, &root).await?;
        if let Some(held) = record.complete.take() {
            self.drop_checkpoint(&record, &held, &root).await?;
        }
        record.paused = None;
        self.write_prepared(record).await
    }

    /// Whether this host has a session `id`.
    pub(crate) async fn has_session(&self, id: &SessionId) -> bool {
        self.inner.sessions.read().await.contains_key(id)
    }

    /// The commit this host last sent ahead of `session_id` to `peer`.
    pub(crate) async fn sent_preparation(
        &self,
        session_id: &SessionId,
        peer: &HostRef,
    ) -> Option<String> {
        self.prepared_record(session_id, MoveRole::Source, peer)
            .await
            .ok()
            .flatten()
            .and_then(|record| record.complete)
            .and_then(|slot| slot.prepared_commit)
    }

    /// Refuses `incoming` bytes that would take the preparations of this end
    /// above their limit.
    pub(crate) async fn check_prepared_cap(
        &self,
        record: &CheckpointRecord,
        incoming: u64,
        linked: bool,
    ) -> Result<(), ProtocolError> {
        let chain = record
            .complete
            .as_ref()
            .filter(|_| linked)
            .map_or(0, |held| held.chain_bytes);
        let held: u64 = self
            .checkpoint_records()
            .await?
            .iter()
            .filter(|other| {
                other.role == record.role
                    && !other.same_key(&record.session_id, record.role, &record.peer.host_id)
            })
            .filter_map(|other| other.complete.as_ref())
            .map(|slot| slot.bytes.saturating_add(slot.chain_bytes))
            .fold(0, u64::saturating_add);
        let total = held.saturating_add(chain).saturating_add(incoming);
        if total > self.inner.config.move_limits.max_prepared_bytes {
            return Err(refused(
                "prepare_limit",
                "what is prepared is at its limit ([move] max_prepared_bytes)",
            ));
        }
        Ok(())
    }

    /// Every preparation record.
    pub(crate) async fn checkpoint_records(&self) -> Result<Vec<CheckpointRecord>, ProtocolError> {
        self.with_store(crate::store::Store::load_checkpoints).await
    }

    /// Records why the preparation of `session_id` for `peer` stands still,
    /// also when nothing was ever sent.
    pub(crate) async fn pause_preparation(
        &self,
        session_id: &SessionId,
        peer: &HostRef,
        reason: &str,
    ) -> Result<(), ProtocolError> {
        let _guard = self.lock_lifecycle(session_id).await;
        let mut record = self
            .prepared_record(session_id, MoveRole::Source, peer)
            .await?
            .unwrap_or_else(|| new_record(session_id, MoveRole::Source, peer));
        if record.paused.as_deref() == Some(reason) {
            return Ok(());
        }
        record.paused = Some(reason.to_owned());
        self.write_prepared(record).await
    }

    /// Removes the directories no record names, such as those a daemon that
    /// ended under a capture left.
    pub(crate) async fn sweep_prepared(&self) -> Result<(), ProtocolError> {
        let root = self.prepared_root()?;
        let listed = {
            let root = root.clone();
            blocking(move || directories(&root)).await?
        };
        // Read after the listing: a record is written before its directory.
        let records = self.checkpoint_records().await?;
        let age = self.inner.config.move_limits.max_age;
        blocking(move || {
            for (name, modified) in listed {
                let named = records.iter().any(|record| {
                    record
                        .complete
                        .iter()
                        .chain(&record.pending)
                        .any(|slot| slot.checkpoint_id == name)
                });
                // A scratch directory is in use unless it is old.
                let in_use = name.starts_with(SCRATCH_PREFIX)
                    && modified.elapsed().is_ok_and(|idle| idle < age);
                if !named && !in_use {
                    remove_directory(&root.join(name))?;
                }
            }
            Ok(())
        })
        .await
    }

    /// Drops everything this host holds of `session_id` from `source`, once it
    /// has served. Returns whether there was anything.
    ///
    /// # Errors
    ///
    /// Returns a store, repository or staging error; the record stays then.
    pub(crate) async fn drop_preparation(
        &self,
        session_id: &SessionId,
        source: &HostRef,
    ) -> Result<bool, ProtocolError> {
        self.drop_record(session_id, MoveRole::Target, source).await
    }

    /// What this host answers `source` that asks it to drop what it sent of
    /// `session_id`: whether there was anything, or the take-over it must learn
    /// of first. Both are decided under one lock with the take-over.
    ///
    /// # Errors
    ///
    /// Returns `prepare_in_use` while a take-over runs, or a store, repository
    /// or staging error.
    pub(crate) async fn answer_prepare_drop(
        &self,
        session_id: &SessionId,
        source: &HostRef,
    ) -> Result<(bool, Option<HandoverTakenOver>), ProtocolError> {
        let _guard = self.lock_lifecycle(session_id).await;
        let moves = self.load_moves().await?;
        let taken = moves.iter().filter(|record| {
            record.session_id == session_id.0
                && record.role == MoveRole::Target
                && same_host(&record.peer, source)
        });
        for record in taken {
            let Some(checkpoint_id) = record.checkpoint_id.clone() else {
                continue;
            };
            match record.outcome {
                Some(MoveOutcome::Committed) if !record.peer_acknowledged => {
                    return Ok((
                        false,
                        Some(HandoverTakenOver {
                            move_id: record.move_id.clone(),
                            checkpoint_id,
                            epoch: record.epoch_to,
                        }),
                    ));
                }
                None => {
                    return Err(refused(
                        "prepare_in_use",
                        "the session is being taken over from it",
                    ));
                }
                Some(_) => {}
            }
        }
        let dropped = self
            .drop_record_locked(session_id, MoveRole::Target, source)
            .await?;
        Ok((dropped, None))
    }

    /// Releases and forgets what this host holds with `peer` in `role`.
    async fn drop_record(
        &self,
        session_id: &SessionId,
        role: MoveRole,
        peer: &HostRef,
    ) -> Result<bool, ProtocolError> {
        let _guard = self.lock_lifecycle(session_id).await;
        self.drop_record_locked(session_id, role, peer).await
    }

    /// [`Self::drop_record`] for a caller that holds the lifecycle lock.
    async fn drop_record_locked(
        &self,
        session_id: &SessionId,
        role: MoveRole,
        peer: &HostRef,
    ) -> Result<bool, ProtocolError> {
        let root = self.prepared_root()?;
        let Some(mut record) = self.prepared_record(session_id, role, peer).await? else {
            return Ok(false);
        };
        self.discard_pending(&mut record, &root).await?;
        if let Some(held) = record.complete.take() {
            self.drop_checkpoint(&record, &held, &root).await?;
        }
        let (id, host) = (session_id.0.clone(), peer.host_id.clone());
        let persist = self.inner.persist_lock.lock().await;
        self.with_store(move |store| store.remove_checkpoint(&id, role, &host))
            .await?;
        drop(persist);
        self.show_preparation(session_id).await;
        Ok(true)
    }
}
