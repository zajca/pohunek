//! Durable records of prepared sessions: what a host has ready so that a move
//! sends less, and so that the other host can take the session over.
//!
//! One record per session, end and other host. The bytes of a checkpoint are
//! files the daemon keeps; the record is what decides about them.

// Rust guideline compliant 2026-12-23

use std::io;

use protocol::HostRef;
use serde::{Deserialize, Serialize};

use super::{Entry, MoveRole, Store, StoreMutation};

/// One state of a session as it was captured for the other host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointSlot {
    /// Id of the checkpoint, a ULID.
    pub checkpoint_id: String,
    /// Ownership epoch of the source when it captured.
    pub epoch: u64,
    /// When the source captured (RFC 3339).
    pub captured_at: String,
    /// SHA-256 of the manifest, once it is written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_digest: Option<String>,
    /// The worktree commit of the capture, which a later one links to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepared_commit: Option<String>,
    /// Identity of the repository that holds its code, once it is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    /// Path of the repository its packs are kept in, on the host of the record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept_in: Option<String>,
    /// The checkpoint ids whose kept packs this one needs: its own, those it
    /// links to, and those it replaced that are not released yet.
    #[serde(default)]
    pub kept: Vec<String>,
    /// Bytes of the files it holds beside the code.
    pub bytes: u64,
    /// Bytes of the code bundles of its chain, its own included.
    pub chain_bytes: u64,
    /// Bytes of the bundle the chain started with, which holds everything.
    pub full_bytes: u64,
    /// Untracked files of the capture whose name is that of a credential.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub credential_files: Vec<String>,
}

/// A capture the source has sent, or was about to send, and that the other host
/// may therefore hold.
///
/// It is the only ground on which the source accepts a take-over from that
/// host, and it says what the session looked like then.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SentCheckpoint {
    /// Id of the checkpoint.
    pub checkpoint_id: String,
    /// Digest of the worktree's content as it was captured.
    pub tree_digest: String,
    /// Bytes of the conversation and its companion files then.
    pub conversation_bytes: u64,
}

/// What one host knows about the preparation of a session for another one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointRecord {
    /// On-disk record schema.
    pub schema_version: u32,
    /// The prepared session.
    pub session_id: String,
    /// Which end this host is.
    pub role: MoveRole,
    /// The other host.
    pub peer: HostRef,
    /// The last checkpoint that arrived whole.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub complete: Option<CheckpointSlot>,
    /// The checkpoint on its way; it replaces `complete` once it is whole.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<CheckpointSlot>,
    /// Why preparation is paused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused: Option<String>,
    /// Source only: every capture the other host may still hold, oldest first.
    /// Written before its first byte leaves and dropped only when a later one
    /// is confirmed there, or with the record.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sent: Vec<SentCheckpoint>,
    /// When the record last changed (RFC 3339).
    pub updated_at: String,
}

impl CheckpointRecord {
    /// Whether both records are about the same preparation.
    #[must_use]
    pub fn same_key(&self, session_id: &str, role: MoveRole, host_id: &str) -> bool {
        self.session_id == session_id && self.role == role && self.peer.host_id == host_id
    }
}

impl Store {
    /// Every checkpoint record.
    ///
    /// # Errors
    ///
    /// Returns the store read error.
    pub fn load_checkpoints(&self) -> io::Result<Vec<CheckpointRecord>> {
        Ok(super::owned(&self.snapshot()?.records.checkpoints))
    }

    /// Upserts one checkpoint record.
    ///
    /// # Errors
    ///
    /// Returns the store read or write error.
    pub fn record_checkpoint(&self, record: &CheckpointRecord) -> io::Result<StoreMutation<()>> {
        let _guard = self.lock_writes();
        let snapshot = self.snapshot()?;
        let mut records = snapshot.records.clone();
        match records.checkpoints.iter_mut().find(|entry| {
            entry
                .record
                .same_key(&record.session_id, record.role, &record.peer.host_id)
        }) {
            Some(entry) => entry.replace(record.clone()),
            None => records.checkpoints.push(Entry::new(record.clone())),
        }
        Ok(self.write_entries(records, &snapshot)?.with_value(()))
    }

    /// Removes the record of one preparation. Returns whether there was one.
    ///
    /// # Errors
    ///
    /// Returns the store read or write error.
    pub fn remove_checkpoint(
        &self,
        session_id: &str,
        role: MoveRole,
        host_id: &str,
    ) -> io::Result<StoreMutation<bool>> {
        let _guard = self.lock_writes();
        let snapshot = self.snapshot()?;
        let mut records = snapshot.records.clone();
        let before = records.checkpoints.len();
        records
            .checkpoints
            .retain(|entry| !entry.record.same_key(session_id, role, host_id));
        if records.checkpoints.len() == before {
            return Ok(StoreMutation::Synced(false));
        }
        Ok(self.write_entries(records, &snapshot)?.with_value(true))
    }
}
