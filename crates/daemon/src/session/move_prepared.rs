//! The target side of a preparation: a capture another host sends ahead of any
//! move, so that a later move sends less.
//!
//! Its parts arrive like those of a move, below their own root and keyed by
//! the checkpoint id. A preparation changes nothing a person sees: the code is
//! kept as a pack without a ref and the conversation stays as files.

// Rust guideline compliant 2026-12-23

use std::path::{Path, PathBuf};
use std::sync::PoisonError;

use protocol::{
    HandoverOpenResult, HandoverPrepareCompleteParams, HandoverPrepareCompleteResult,
    HandoverPrepareParams, HostRef, ProtocolError, SessionId,
};
use tokio::time::Instant;

use super::move_source::gave_up;
use super::move_stream::{
    blocking, check_part, content_error, stored_manifest_in, PendingStream, MANIFEST_PART,
};
use super::{timestamp_now, SessionRegistry};
use crate::checkpoint::{
    hash_reader, holds_commit, keep_bundle, Area, ContentError, Manifest, Preparation, Staging,
    BUNDLE_PART, MAX_MANIFEST_BYTES,
};
use crate::store::{CheckpointRecord, CheckpointSlot, MoveRole};

/// Prefix of the parts a conversation is sent in.
const CONVERSATION_PREFIX: &str = "conversation-";
/// The directory beside the move data that holds preparations.
const PREPARED_ROOT: &str = "prepared";

pub(super) fn refused(code: &'static str, message: impl Into<String>) -> ProtocolError {
    super::move_stream::stream_error(code, message)
}

pub(super) fn superseded() -> ProtocolError {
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

/// The record of a preparation that holds nothing yet.
pub(super) fn new_record(
    session_id: &SessionId,
    role: MoveRole,
    peer: &HostRef,
) -> CheckpointRecord {
    CheckpointRecord {
        schema_version: crate::store::STORE_SCHEMA_VERSION,
        session_id: session_id.0.clone(),
        role,
        peer: peer.clone(),
        complete: None,
        pending: None,
        paused: None,
        sent: Vec::new(),
        updated_at: timestamp_now(),
    }
}

/// A checkpoint that has brought nothing yet. It names its own pack before
/// anything is kept, so that a release after a crash finds it.
pub(super) fn new_slot(checkpoint_id: &str, epoch: u64) -> CheckpointSlot {
    CheckpointSlot {
        checkpoint_id: checkpoint_id.to_owned(),
        epoch,
        captured_at: timestamp_now(),
        manifest_digest: None,
        prepared_commit: None,
        repository: None,
        kept_in: None,
        kept: vec![checkpoint_id.to_owned()],
        bytes: 0,
        chain_bytes: 0,
        full_bytes: 0,
        credential_files: Vec::new(),
    }
}

/// Starts the part `name` in `into` from the same part of an earlier capture in
/// `held`, when that one is not longer. A conversation only grows, so the
/// source then sends what was added; it checks the prefix and starts over when
/// it differs.
fn seed_part(
    held: &Path,
    into: &Path,
    name: &str,
    size: u64,
    sha256: &str,
) -> Result<(), ContentError> {
    let (from, complete) = (held.join(name), into.join(name));
    let partial = into.join(format!("{name}.partial"));
    let Ok(metadata) = std::fs::metadata(&from) else {
        return Ok(());
    };
    if complete.exists() || partial.exists() || metadata.len() > size {
        return Ok(());
    }
    if metadata.len() == size {
        let file = std::fs::File::open(&from).map_err(ContentError::io("read a held part"))?;
        let (_, actual) = hash_reader(file).map_err(ContentError::io("read a held part"))?;
        if actual == sha256 {
            std::fs::copy(&from, &complete).map_err(ContentError::io("reuse a held part"))?;
        }
        return Ok(());
    }
    std::fs::copy(&from, &partial).map_err(ContentError::io("reuse a held part"))?;
    Ok(())
}

/// Every conversation part is here as the manifest names it. The bundle is
/// checked where it is taken in.
fn check_conversation_parts(area: &Area, manifest: &Manifest) -> Result<(), ContentError> {
    for (index, part) in manifest.conversation.parts.iter().enumerate() {
        area.part(&format!("conversation-{index}"), part.size, &part.sha256)?;
    }
    Ok(())
}

pub(super) fn remove_directory(path: &Path) -> Result<(), ContentError> {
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
            .prepared_record(&params.session_id, MoveRole::Target, &source)
            .await?
            .unwrap_or_else(|| new_record(&params.session_id, MoveRole::Target, &source));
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
            record.pending = Some(new_slot(&params.checkpoint_id, params.epoch));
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
        let mut received = self
            .received_part(&pending, admitted.clone(), root.clone())
            .await?;
        // What was sent ahead before need not come again.
        if let (None, Some(held)) = (&received, record.complete.as_ref()) {
            self.seed_from(held, &root, &pending).await?;
            received = self.received_part(&pending, admitted.clone(), root).await?;
        }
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

    /// Starts a conversation part of `pending`, below `root`, from the one of
    /// the checkpoint `held`.
    pub(super) async fn seed_from(
        &self,
        held: &CheckpointSlot,
        root: &Path,
        pending: &PendingStream,
    ) -> Result<(), ProtocolError> {
        if !pending.part().starts_with(CONVERSATION_PREFIX) {
            return Ok(());
        }
        let from = self.prepared_root()?.join(&held.checkpoint_id);
        let staging = Staging::open(root, self.inner.config.move_limits)
            .map_err(|error| content_error(&error))?;
        let pending = pending.clone();
        blocking(move || {
            seed_part(
                &from,
                staging.area(&pending.move_id)?.path(),
                pending.part(),
                pending.size(),
                pending.sha256(),
            )
        })
        .await
    }

    /// Why this host takes no preparation of `session_id` from a source that
    /// owns it at `epoch`.
    pub(super) async fn refuse_preparation(
        &self,
        session_id: &SessionId,
        epoch: u64,
    ) -> Result<(), ProtocolError> {
        let id = session_id.0.clone();
        let owned = self
            .with_store(move |store| store.highest_owned_epoch(&id))
            .await?;
        // Only a copy this host gave up leaves it free to be prepared.
        let here = self
            .inner
            .sessions
            .read()
            .await
            .get(session_id)
            .is_some_and(|entry| !gave_up(entry.custody.as_deref()));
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
        if owned > epoch || here || arriving || announced {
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

    /// Keeps a received preparation manifest, and records what it names; a
    /// refused one is removed. The caller holds the lifecycle lock.
    pub(super) async fn accept_prepared_manifest(
        &self,
        pending: &PendingStream,
    ) -> Result<(), ProtocolError> {
        let mut record = self
            .prepared_record(&pending.session_id, MoveRole::Target, &pending.source)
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
        let project = self
            .project_of(&manifest.repository)
            .await
            .map_err(|(code, detail)| refused(code, detail))?;
        slot.manifest_digest = Some(pending.sha256().to_owned());
        slot.prepared_commit = Some(manifest.code.worktree_commit.clone());
        slot.repository = Some(manifest.repository.clone());
        slot.kept_in = Some(project.repo_root.display().to_string());
        slot.captured_at.clone_from(&manifest.created_at);
        slot.bytes = manifest.parts_size() - manifest.code.bundle.size;
        slot.chain_bytes = manifest.code.bundle.size;
        let full = self
            .check_prepared_cap(
                &record,
                manifest.parts_size(),
                manifest.code.linked.is_some(),
            )
            .await;
        if let Err(full) = full {
            // Nothing of it will be taken, so nothing of it stays.
            record.pending = None;
            self.write_prepared(record).await?;
            let directory = self.prepared_root()?.join(&pending.move_id);
            blocking(move || remove_directory(&directory)).await?;
            return Err(full);
        }
        self.write_prepared(record).await
    }

    /// Whether the pending checkpoint of the stream is still the one wanted.
    pub(super) async fn ensure_open_preparation(
        &self,
        pending: &PendingStream,
    ) -> Result<(), ProtocolError> {
        self.prepared_record(&pending.session_id, MoveRole::Target, &pending.source)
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
            .prepared_record(&params.session_id, MoveRole::Target, source)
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
        let Some(slot) = record.pending.take_if(|slot| named(slot)) else {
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
        let prepared_commit = manifest.code.worktree_commit.clone();
        let linked = manifest.code.linked.is_some();
        self.promote(record, slot, linked).await?;
        self.forget_writer(&params.checkpoint_id);
        // The code is in the repository now.
        let bundle = directory.join(BUNDLE_PART);
        blocking(move || match std::fs::remove_file(bundle) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(ContentError::io("remove a kept bundle")(error))
            }
            _ => Ok(()),
        })
        .await?;
        Ok(HandoverPrepareCompleteResult { prepared_commit })
    }

    /// The commit `source` may link a capture of `session_id` to: the one this
    /// host holds, with everything it builds on still here. What cannot be read
    /// is not linked to.
    pub(crate) async fn held_preparation(
        &self,
        session_id: &SessionId,
        source_host_id: &str,
    ) -> Option<String> {
        match self.read_held(session_id, source_host_id).await {
            Ok(held) => held,
            Err(error) => {
                tracing::warn!(code = %error.code, "what is prepared cannot be read");
                None
            }
        }
    }

    async fn read_held(
        &self,
        session_id: &SessionId,
        source_host_id: &str,
    ) -> Result<Option<String>, ProtocolError> {
        let (id, host) = (session_id.0.clone(), source_host_id.to_owned());
        let slot = self
            .with_store(move |store| {
                Ok(store
                    .load_checkpoints()?
                    .into_iter()
                    .find(|record| record.same_key(&id, MoveRole::Target, &host))
                    .and_then(|record| record.complete))
            })
            .await?;
        let Some((repo, commit)) =
            slot.and_then(|slot| Some((PathBuf::from(slot.kept_in?), slot.prepared_commit?)))
        else {
            return Ok(None);
        };
        let context = self.move_context().await;
        let root = self.prepared_root()?;
        blocking(move || {
            std::fs::create_dir_all(&root).map_err(ContentError::io("open the preparations"))?;
            Ok(holds_commit(&context, &repo, &root, &commit)?.then_some(commit))
        })
        .await
    }

    /// What a move of `session_id` from `source` may build on here. A move
    /// never fails over it: what cannot be read is not used.
    pub(super) async fn held_for_move(
        &self,
        session_id: &SessionId,
        source: &HostRef,
    ) -> Option<CheckpointSlot> {
        match self
            .prepared_record(session_id, MoveRole::Target, source)
            .await
        {
            Ok(record) => record.and_then(|record| record.complete),
            Err(error) => {
                tracing::warn!(code = %error.code, "a move goes on without what was sent ahead");
                None
            }
        }
    }
}
