//! The target side of a preparation: a capture another host sends ahead of any
//! move, so that a later move sends less.
//!
//! Its parts arrive like those of a move, below their own root and keyed by
//! the checkpoint id. A preparation changes nothing a person sees: the code
//! is kept as a pack without a ref and the conversation stays as files.
//!
//! The record names a checkpoint as `pending` before its first byte and as
//! `complete` once everything is kept, so a daemon that restarts in between
//! knows what to release. One `complete` checkpoint is held per session and
//! source; a new one replaces it.

// Rust guideline compliant 2026-12-23

use std::path::{Path, PathBuf};
use std::sync::PoisonError;

use protocol::{
    HandoverOpenResult, HandoverPrepareCompleteParams, HandoverPrepareCompleteResult,
    HandoverPrepareParams, HostRef, ProtocolError, SessionId,
};
use tokio::time::Instant;

use super::custody::same_host;
use super::move_stream::{
    blocking, check_part, content_error, stored_manifest_in, PendingStream, MANIFEST_PART,
};
use super::{timestamp_now, SessionRegistry};
use crate::checkpoint::{
    keep_bundle, release_kept, Area, ContentError, Manifest, Preparation, Staging, BUNDLE_PART,
    MAX_MANIFEST_BYTES,
};
use crate::store::{CheckpointRecord, CheckpointSlot, MoveRole, StoreMutation};

/// The directory beside the move data that holds preparations.
const PREPARED_ROOT: &str = "prepared";

fn refused(code: &'static str, message: impl Into<String>) -> ProtocolError {
    super::move_stream::stream_error(code, message)
}

fn superseded() -> ProtocolError {
    refused(
        "prepare_superseded",
        "a newer preparation of the session replaced this one",
    )
}

/// Refuses a manifest that describes another preparation, one above a limit or
/// one that links what this host has not prepared.
fn admit(
    staging: &Staging,
    area: &Area,
    pending: &PendingStream,
    epoch: u64,
    linkable: Option<&str>,
    max_part_bytes: u64,
) -> Result<Manifest, ContentError> {
    let manifest = stored_manifest_in(area.path(), pending.sha256())?;
    if manifest.session_id != pending.session_id.0
        || manifest.checkpoint_id != pending.move_id
        || manifest.source.host_id != pending.source.host_id
        || manifest.epoch != epoch
    {
        return Err(ContentError::refused(
            "invalid_manifest",
            "the manifest describes another preparation",
        ));
    }
    if manifest.largest_part() > max_part_bytes {
        return Err(ContentError::refused(
            "limit_exceeded",
            "a part the manifest names is above its limit",
        ));
    }
    if manifest.code.linked.is_some() && manifest.code.linked.as_deref() != linkable {
        return Err(ContentError::refused(
            "unexpected_link",
            "the manifest links a commit this host has not prepared",
        ));
    }
    staging.check_claim(
        &pending.move_id,
        manifest.parts_size().saturating_add(pending.size()),
    )?;
    Ok(manifest)
}

/// Every conversation part is here as the manifest names it. The bundle is
/// checked where it is taken in.
fn check_conversation_parts(area: &Area, manifest: &Manifest) -> Result<(), ContentError> {
    for (index, part) in manifest.conversation.parts.iter().enumerate() {
        area.part(&format!("conversation-{index}"), part.size, &part.sha256)?;
    }
    Ok(())
}

fn remove_directory(path: &Path) -> Result<(), ContentError> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(ContentError::io("remove a prepared checkpoint")(error)),
    }
}

impl SessionRegistry {
    /// Where the preparations this host holds are.
    pub(crate) fn prepared_root(&self) -> Result<PathBuf, ProtocolError> {
        Ok(self.move_root()?.with_file_name(PREPARED_ROOT))
    }

    /// Opens a part of a preparation the admitted `source` sends ahead.
    ///
    /// # Errors
    ///
    /// Returns `prepare_refused`, `prepare_superseded`, the refusal of a part
    /// the manifest does not name, or the store or staging error.
    pub(crate) async fn open_prepared_part(
        &self,
        params: &HandoverPrepareParams,
        source: HostRef,
    ) -> Result<HandoverOpenResult, ProtocolError> {
        check_part(&params.part, &params.sha256)?;
        for (id, what) in [
            (&params.checkpoint_id, "checkpoint id"),
            (&params.session_id.0, "session id"),
        ] {
            crate::checkpoint::validate_id(id, what).map_err(|error| content_error(&error))?;
        }
        let limits = self.inner.config.move_limits;
        let limit = if params.part == MANIFEST_PART {
            limits.max_part_bytes.min(MAX_MANIFEST_BYTES as u64)
        } else {
            limits.max_part_bytes
        };
        if params.size > limit {
            return Err(refused("limit_exceeded", "the part is above its limit"));
        }
        let root = self.prepared_root()?;
        let _guard = self.lock_lifecycle(&params.session_id).await;
        self.refuse_preparation(&params.session_id, params.epoch)
            .await?;
        let mut record = self
            .prepared_record(&params.session_id, &source)
            .await?
            .unwrap_or_else(|| CheckpointRecord {
                schema_version: crate::store::STORE_SCHEMA_VERSION,
                session_id: params.session_id.0.clone(),
                role: MoveRole::Target,
                peer: source.clone(),
                complete: None,
                pending: None,
                paused: None,
                updated_at: timestamp_now(),
            });
        if record
            .complete
            .as_ref()
            .is_some_and(|slot| slot.checkpoint_id == params.checkpoint_id)
        {
            // Everything of it is kept already.
            return Ok(HandoverOpenResult {
                stream_id: None,
                received: params.size,
                sha256: Some(params.sha256.clone()),
                complete: true,
            });
        }
        let pending_slot = record
            .pending
            .as_ref()
            .filter(|slot| slot.checkpoint_id == params.checkpoint_id);
        if pending_slot.is_none() {
            // Only a manifest starts a preparation.
            if params.part != MANIFEST_PART {
                return Err(superseded());
            }
            self.discard_pending(&mut record, &root).await?;
            record.pending = Some(CheckpointSlot {
                checkpoint_id: params.checkpoint_id.clone(),
                epoch: params.epoch,
                captured_at: timestamp_now(),
                manifest_digest: None,
                prepared_commit: None,
                repository: None,
                // Named before anything is kept, so that it can be released.
                kept: vec![params.checkpoint_id.clone()],
                bytes: 0,
                chain_bytes: 0,
            });
            self.write_prepared(record.clone()).await?;
        }
        let admitted = record
            .pending
            .as_ref()
            .and_then(|slot| slot.manifest_digest.clone());
        let pending = PendingStream::preparation(
            params,
            source,
            Instant::now() + self.inner.config.attach_token_ttl,
        );
        let received = self.received_part(&pending, admitted.clone(), root).await?;
        if let Some(received) = received.as_ref().filter(|received| received.complete) {
            if received.len != params.size || received.sha256 != params.sha256 {
                return Err(refused(
                    "digest_mismatch",
                    "the part is already here with other content",
                ));
            }
            // A manifest kept before the record learned of it.
            if params.part == MANIFEST_PART && admitted.is_none() {
                self.accept_prepared_manifest(&pending).await?;
            }
            return Ok(HandoverOpenResult {
                stream_id: None,
                received: received.len,
                sha256: Some(received.sha256.clone()),
                complete: true,
            });
        }
        self.mint_stream(pending, received, params.restart)
    }

    /// Why this host takes no preparation of `session_id` from a source that
    /// owns it at `epoch`.
    async fn refuse_preparation(
        &self,
        session_id: &SessionId,
        epoch: u64,
    ) -> Result<(), ProtocolError> {
        let id = session_id.0.clone();
        let owned = self
            .with_store(move |store| store.highest_owned_epoch(&id))
            .await?;
        let here = self
            .inner
            .sessions
            .read()
            .await
            .get(session_id)
            .is_some_and(|entry| entry.custody.is_none());
        let arriving = self.load_moves().await?.into_iter().any(|record| {
            record.session_id == session_id.0
                && record.role == MoveRole::Target
                && record.outcome.is_none()
        });
        let id = session_id.0.clone();
        let announced = self
            .with_store(crate::store::Store::load_checkpoints)
            .await?
            .iter()
            .filter(|record| record.session_id == id && record.role == MoveRole::Target)
            .flat_map(|record| record.complete.iter().chain(&record.pending))
            .any(|slot| slot.epoch > epoch);
        if epoch == 0 || owned >= epoch || here || arriving || announced {
            return Err(refused(
                "prepare_refused",
                "this host owns the session, has a newer copy of it or is receiving it",
            ));
        }
        Ok(())
    }

    /// The source a preparation of `session_id` records, when the caller is it.
    pub(crate) async fn prepared_peer(
        &self,
        session_id: &SessionId,
        host_id: &str,
        overlay: &str,
        peer_id: &str,
    ) -> Result<Option<HostRef>, ProtocolError> {
        let records = self
            .with_store(crate::store::Store::load_checkpoints)
            .await?;
        Ok(records
            .into_iter()
            .find(|record| {
                record.same_key(&session_id.0, MoveRole::Target, host_id)
                    && record.peer.overlay == overlay
                    && record.peer.peer_id == peer_id
            })
            .map(|record| record.peer))
    }

    /// What this host holds of `session_id` from `source`.
    async fn prepared_record(
        &self,
        session_id: &SessionId,
        source: &HostRef,
    ) -> Result<Option<CheckpointRecord>, ProtocolError> {
        let (id, host) = (session_id.0.clone(), source.host_id.clone());
        let record = self
            .with_store(move |store| {
                Ok(store
                    .load_checkpoints()?
                    .into_iter()
                    .find(|record| record.same_key(&id, MoveRole::Target, &host)))
            })
            .await?;
        match record {
            Some(record) if !same_host(&record.peer, source) => {
                Err(ProtocolError::move_peer_not_allowed("another_peer"))
            }
            record => Ok(record),
        }
    }

    async fn write_prepared(&self, mut record: CheckpointRecord) -> Result<(), ProtocolError> {
        record.updated_at = timestamp_now();
        let _persist = self.inner.persist_lock.lock().await;
        let written = self
            .with_store(move |store| store.record_checkpoint(&record))
            .await?;
        match written {
            StoreMutation::Synced(()) => Ok(()),
            StoreMutation::CommittedDurabilityUncertain { .. } => Err(refused(
                "prepare_record_not_durable",
                "the preparation could not be written durably; try again",
            )),
        }
    }

    /// Stops the stream of the pending checkpoint and drops what it brought.
    async fn discard_pending(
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
        self.release_prepared(&record.session_id, slot, slot.kept.clone())
            .await?;
        let directory = root.join(&slot.checkpoint_id);
        blocking(move || remove_directory(&directory)).await
    }

    /// Releases the kept packs of the checkpoints `released` in the repository
    /// of `slot`.
    async fn release_prepared(
        &self,
        session_id: &str,
        slot: &CheckpointSlot,
        released: Vec<String>,
    ) -> Result<(), ProtocolError> {
        // Nothing is kept before the repository is known.
        let Some(repository) = slot.repository.as_deref() else {
            return Ok(());
        };
        let project = self
            .project_of(repository)
            .await
            .map_err(|(code, detail)| refused(code, detail))?;
        let context = self.move_context().await;
        let root = self.prepared_root()?;
        let session_id = session_id.to_owned();
        blocking(move || {
            // The directory of the first preparation may be gone by now.
            std::fs::create_dir_all(&root).map_err(ContentError::io("open the preparations"))?;
            release_kept(&context, &project.repo_root, &root, &session_id, |id| {
                released.iter().any(|released| released == id)
            })
        })
        .await
    }

    /// Keeps a received preparation manifest, and records what it names; a
    /// refused one is removed. The caller holds the lifecycle lock.
    pub(super) async fn accept_prepared_manifest(
        &self,
        pending: &PendingStream,
    ) -> Result<(), ProtocolError> {
        let mut record = self
            .prepared_record(&pending.session_id, &pending.source)
            .await?
            .ok_or_else(superseded)?;
        let linkable = record
            .complete
            .as_ref()
            .and_then(|slot| slot.prepared_commit.clone());
        let slot = record
            .pending
            .as_mut()
            .filter(|slot| slot.checkpoint_id == pending.move_id)
            .ok_or_else(superseded)?;
        let root = self.prepared_root()?;
        let limits = self.inner.config.move_limits;
        let admission = self.move_admission();
        let checked = pending.clone();
        let epoch = slot.epoch;
        let manifest = blocking(move || {
            // The claim of one manifest is on disk before the next is checked.
            let _admission = admission.lock().unwrap_or_else(PoisonError::into_inner);
            let staging = Staging::open(&root, limits)?;
            let area = staging.area(&checked.move_id)?;
            let admitted = admit(
                &staging,
                &area,
                &checked,
                epoch,
                linkable.as_deref(),
                limits.max_part_bytes,
            );
            // A failure to read or measure says nothing about the manifest.
            if matches!(admitted, Err(ContentError::Refused { .. })) {
                std::fs::remove_file(area.path().join(MANIFEST_PART))
                    .map_err(ContentError::io("remove a refused manifest"))?;
            }
            admitted
        })
        .await?;
        // Without the repository nothing could be kept.
        self.project_of(&manifest.repository)
            .await
            .map_err(|(code, detail)| refused(code, detail))?;
        slot.manifest_digest = Some(pending.sha256().to_owned());
        slot.prepared_commit = Some(manifest.code.worktree_commit.clone());
        slot.repository = Some(manifest.repository.clone());
        slot.captured_at.clone_from(&manifest.created_at);
        slot.bytes = manifest.parts_size();
        self.write_prepared(record).await
    }

    /// Whether the pending checkpoint of the stream is still the one wanted.
    pub(super) async fn ensure_open_preparation(
        &self,
        pending: &PendingStream,
    ) -> Result<(), ProtocolError> {
        self.prepared_record(&pending.session_id, &pending.source)
            .await?
            .and_then(|record| record.pending)
            .filter(|slot| slot.checkpoint_id == pending.move_id)
            .map(drop)
            .ok_or_else(superseded)
    }

    /// Keeps the arrived checkpoint and makes it the one this host holds.
    ///
    /// # Errors
    ///
    /// Returns `prepare_superseded`, `digest_mismatch`, the refusal of the
    /// content or the store error.
    pub(crate) async fn complete_preparation(
        &self,
        params: HandoverPrepareCompleteParams,
        source: HostRef,
    ) -> Result<HandoverPrepareCompleteResult, ProtocolError> {
        // A caller that goes away must not stop this halfway.
        let registry = self.clone();
        tokio::spawn(async move { registry.complete_locked(&params, &source).await })
            .await
            .map_err(|_joined| refused("move_staging_failed", "the preparation task failed"))?
    }

    async fn complete_locked(
        &self,
        params: &HandoverPrepareCompleteParams,
        source: &HostRef,
    ) -> Result<HandoverPrepareCompleteResult, ProtocolError> {
        crate::checkpoint::validate_id(&params.checkpoint_id, "checkpoint id")
            .map_err(|error| content_error(&error))?;
        let root = self.prepared_root()?;
        let _guard = self.lock_lifecycle(&params.session_id).await;
        let (_cancel, _writer) = self.claim_writer(&params.checkpoint_id).await;
        let mut record = self
            .prepared_record(&params.session_id, source)
            .await?
            .ok_or_else(superseded)?;
        let named = |slot: &CheckpointSlot| {
            slot.checkpoint_id == params.checkpoint_id
                && slot.manifest_digest.as_deref() == Some(params.manifest_digest.as_str())
        };
        if let Some(held) = record.complete.as_ref().filter(|slot| named(slot)) {
            return Ok(HandoverPrepareCompleteResult {
                prepared_commit: held.prepared_commit.clone().unwrap_or_default(),
            });
        }
        let Some(mut slot) = record.pending.take_if(|slot| named(slot)) else {
            return Err(superseded());
        };
        self.refuse_preparation(&params.session_id, slot.epoch)
            .await?;
        let directory = root.join(&params.checkpoint_id);
        let manifest = {
            let (directory, digest) = (directory.clone(), params.manifest_digest.clone());
            blocking(move || stored_manifest_in(&directory, &digest)).await?
        };
        let project = self
            .project_of(&manifest.repository)
            .await
            .map_err(|(code, detail)| refused(code, detail))?;
        let context = self.move_context().await;
        let limits = self.inner.config.move_limits;
        let held = record.complete.clone();
        let linkable = held.as_ref().and_then(|slot| slot.prepared_commit.clone());
        let (keep_root, keep_session) = (root.clone(), params.session_id.0.clone());
        let checkpoint = params.checkpoint_id.clone();
        let kept = manifest.clone();
        blocking(move || {
            let area = Staging::open(&keep_root, limits)?.area(&checkpoint)?;
            check_conversation_parts(&area, &kept)?;
            keep_bundle(
                &context,
                &project.repo_root,
                Preparation {
                    session_id: &keep_session,
                    checkpoint_id: &checkpoint,
                },
                &kept.code,
                &area,
                linkable.as_deref(),
            )?;
            rustix::fs::sync();
            Ok(())
        })
        .await?;
        let linked = manifest.code.linked.is_some();
        slot.chain_bytes = slot.bytes.saturating_add(match &held {
            Some(held) if linked => held.chain_bytes,
            _ => 0,
        });
        // The replaced checkpoints stay named until they are released.
        let replaced = held.as_ref().map_or(Vec::new(), |held| held.kept.clone());
        slot.kept.extend(replaced.iter().cloned());
        let prepared_commit = manifest.code.worktree_commit.clone();
        record.complete = Some(slot.clone());
        self.write_prepared(record.clone()).await?;
        self.forget_writer(&params.checkpoint_id);
        // The code is in the repository now.
        let mut finished = vec![directory.join(BUNDLE_PART)];
        finished.extend(held.map(|held| root.join(held.checkpoint_id)));
        blocking(move || {
            for path in &finished {
                if path.is_dir() {
                    remove_directory(path)?;
                } else if let Err(error) = std::fs::remove_file(path) {
                    if error.kind() != std::io::ErrorKind::NotFound {
                        return Err(ContentError::io("remove a kept bundle")(error));
                    }
                }
            }
            Ok(())
        })
        .await?;
        // A full capture builds on no earlier one.
        if !linked && !replaced.is_empty() {
            self.release_prepared(&params.session_id.0, &slot, replaced)
                .await?;
            slot.kept = vec![params.checkpoint_id.clone()];
            record.complete = Some(slot);
            self.write_prepared(record).await?;
        }
        Ok(HandoverPrepareCompleteResult { prepared_commit })
    }

    /// Drops everything this host holds of `session_id` from `source`. Returns
    /// whether there was anything.
    ///
    /// # Errors
    ///
    /// Returns a store, repository or staging error; the record stays then.
    pub(crate) async fn drop_preparation(
        &self,
        session_id: &SessionId,
        source: &HostRef,
    ) -> Result<bool, ProtocolError> {
        let root = self.prepared_root()?;
        let _guard = self.lock_lifecycle(session_id).await;
        let Some(mut record) = self.prepared_record(session_id, source).await? else {
            return Ok(false);
        };
        self.discard_pending(&mut record, &root).await?;
        if let Some(held) = record.complete.take() {
            self.drop_checkpoint(&record, &held, &root).await?;
        }
        let (id, host) = (session_id.0.clone(), source.host_id.clone());
        let _persist = self.inner.persist_lock.lock().await;
        self.with_store(move |store| store.remove_checkpoint(&id, MoveRole::Target, &host))
            .await?;
        Ok(true)
    }
}
