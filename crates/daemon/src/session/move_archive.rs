//! The conversation of a session that moved away: kept out of the runtime's
//! store, so that the agent cannot continue it here by hand and a move back
//! installs the only copy, and put back when the owner takes the session back.
//!
//! The conversation leaves only while custody is `away` and names the move, and
//! once: a record that stays `away` after the session came back describes a
//! conversation that is live again. What is put away expires with the age of
//! staged move data; the record keeps saying that it was archived.

// Rust guideline compliant 2026-06-26

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use protocol::{CustodyState, MoveStep, ProtocolError, SessionId};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;
use tracing::warn;

use super::{runtime_error, timestamp_now, SessionRegistry};
use crate::store::{Custody, MoveRecord, MoveRole, SentContent};

/// The directory of the move data that holds what a move archived.
const ARCHIVE_PREFIX: &str = "archive-";
/// An archive on its way out: nothing restores from it, whatever is left.
const EXPIRED_PREFIX: &str = "expired-";
const COMPANIONS: &str = "companions";
/// A put-away conversation of a copy that may hold newer work: it is the only
/// place that work lies, so it does not expire.
const KEPT_PREFIX: &str = "kept-";

/// Where each file a move displaced was and where it was put.
pub(super) type PutAway = Vec<(PathBuf, PathBuf)>;

/// Where each of `held` goes below `archive`.
pub(super) fn put_away_plan(held: Vec<PathBuf>, archive: &Path) -> PutAway {
    held.into_iter()
        .enumerate()
        .filter_map(|(index, from)| {
            let to = archive.join(index.to_string()).join(from.file_name()?);
            Some((from, to))
        })
        .collect()
}

/// Puts away what `plan` names, on the disk before this returns.
pub(super) fn put_away(plan: &PutAway) -> io::Result<()> {
    for (from, to) in plan {
        carry(from, to)?;
    }
    rustix::fs::sync();
    Ok(())
}

/// Puts back what [`put_away`] took, also when it took only a part.
pub(super) fn bring_back(plan: &PutAway) -> io::Result<()> {
    for (from, to) in plan {
        // Still in place: what was copied from it is dropped.
        if from.try_exists()? {
            remove_any(to)?;
        } else {
            carry(to, from)?;
        }
        remove_emptied(to)?;
    }
    rustix::fs::sync();
    Ok(())
}

/// Removes the directories [`put_away_plan`] made for `to`, once they hold
/// nothing.
fn remove_emptied(to: &Path) -> io::Result<()> {
    for directory in to.ancestors().skip(1).take(2) {
        match std::fs::remove_dir(directory) {
            Ok(()) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
                ) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn remove_any(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(found) if found.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Whether the conversation `record` sent still has to leave the runtime's
/// store, under the custody its session has now.
pub(super) fn awaits_archive(custody: Option<&Custody>, record: &MoveRecord) -> bool {
    record.role == MoveRole::Source
        && record.step == MoveStep::Away
        && !record.archived
        && record.sent.is_some()
        && custody.is_some_and(|custody| {
            custody.state == CustodyState::Away
                && custody.move_id.as_deref() == Some(&record.move_id)
        })
}

impl SessionRegistry {
    /// The directory that receives what the incoming move `move_id` displaces.
    pub(super) fn displaced_directory(
        &self,
        move_id: &str,
        newer_work: bool,
    ) -> Result<PathBuf, ProtocolError> {
        let prefix = if newer_work {
            KEPT_PREFIX
        } else {
            ARCHIVE_PREFIX
        };
        Ok(self.move_root()?.join(format!("{prefix}{move_id}")))
    }

    /// Puts `held`, the conversation of a copy that was removed, away for as
    /// long as that of a copy that moved: the agent's store is free for a later
    /// move to this host.
    pub(super) async fn put_away_removed(&self, held: Vec<PathBuf>) -> Result<(), ProtocolError> {
        if held.is_empty() {
            return Ok(());
        }
        // No record names it, so its own age counts for the expiry.
        let archive = self.archive_directory(&ulid::Ulid::new().to_string())?;
        blocking(move || {
            create_private(&archive)?;
            put_away(&put_away_plan(held, &archive))
        })
        .await
    }

    /// Takes the conversation of the move `move_id` out of the runtime's store,
    /// when the move still calls for it. Asked again after a failure, it
    /// finishes what is left.
    ///
    /// # Errors
    ///
    /// Returns the store error or `move_archive_failed`.
    pub(super) async fn archive_sent_conversation(
        &self,
        move_id: &str,
    ) -> Result<(), ProtocolError> {
        let id = SessionId(self.load_move(move_id).await?.session_id);
        let _guard = self.lock_lifecycle(&id).await;
        let mut record = self.load_move(move_id).await?;
        let custody = self.entry_custody(&id).await?;
        if !awaits_archive(custody.as_ref(), &record) {
            return Ok(());
        }
        let Some(sent) = record.sent.clone() else {
            return Ok(());
        };
        let archive = self.archive_directory(move_id)?;
        blocking(move || {
            create_private(&archive)?;
            for (from, to) in archived_paths(&sent, &archive)? {
                carry(&from, &to)?;
            }
            Ok(())
        })
        .await?;
        record.archived = true;
        record.updated_at = timestamp_now();
        self.commit_move_step(None, &record).await
    }

    /// Puts the archived conversation of `record` back into the runtime's
    /// store. Whether it is there: an archive that expired is not. The caller
    /// holds the lifecycle lock.
    ///
    /// # Errors
    ///
    /// Returns `move_archive_failed`.
    pub(super) async fn restore_archived_conversation(
        &self,
        record: &MoveRecord,
    ) -> Result<bool, ProtocolError> {
        // Also after an archive that failed half way, which left no mark.
        let Some(sent) = record.sent.clone() else {
            return Ok(true);
        };
        let archive = self.archive_directory(&record.move_id)?;
        blocking(move || {
            for (to, from) in archived_paths(&sent, &archive)? {
                carry(&from, &to)?;
            }
            sent.conversation.try_exists()
        })
        .await
    }

    /// The moves whose conversation is still put away here.
    pub(super) async fn moves_with_an_archive(&self) -> BTreeSet<String> {
        let Ok(root) = self.move_root() else {
            return BTreeSet::new();
        };
        tokio::task::spawn_blocking(move || {
            std::fs::read_dir(root).map_or_else(
                |_unread| BTreeSet::new(),
                |entries| {
                    entries
                        .filter_map(Result::ok)
                        .filter_map(|entry| {
                            let name = entry.file_name().into_string().ok()?;
                            name.strip_prefix(ARCHIVE_PREFIX).map(str::to_owned)
                        })
                        .collect()
                },
            )
        })
        .await
        .unwrap_or_default()
    }

    /// Removes the archived conversations whose time is up, and what an
    /// earlier removal left.
    ///
    /// The caller holds no lock.
    pub(crate) async fn expire_archives(&self) {
        let Ok(root) = self.move_root() else {
            return;
        };
        for move_id in self.moves_with_an_archive().await {
            if let Err(error) = self.expire_archive(&move_id).await {
                warn!(move_id, code = %error.code, "an archive was not expired");
            }
        }
        if let Err(error) = blocking(move || remove_expired(&root)).await {
            warn!(code = %error.code, "an expired archive was not removed");
        }
    }

    /// Takes the archive of `move_id` out of reach when it is old enough: one
    /// rename, so a take-back gets the whole conversation or none of it.
    async fn expire_archive(&self, move_id: &str) -> Result<(), ProtocolError> {
        let age = self.inner.config.move_limits.max_age;
        let archive = self.archive_directory(move_id)?;
        let expired = self.move_root()?.join(format!("{EXPIRED_PREFIX}{move_id}"));
        let record = self.find_move(move_id).await?;
        // A take-back reads the archive under the same lock.
        let session = record.map(|record| SessionId(record.session_id));
        let _guard = match &session {
            Some(id) => Some(self.lock_lifecycle(id).await),
            None => None,
        };
        let changed = match self.find_move(move_id).await? {
            Some(record) => {
                // An import that is not over may still put it back.
                if record.role == MoveRole::Target && self.import_may_revert(&record)? {
                    return Ok(());
                }
                // Still being put away: the next attempt finishes it. A take-back
                // leaves the archive behind, without the mark. A removed session
                // has no custody.
                let id = SessionId(record.session_id.clone());
                let custody = self.entry_custody(&id).await.ok().flatten();
                if awaits_archive(custody.as_ref(), &record) {
                    return Ok(());
                }
                OffsetDateTime::parse(&record.updated_at, &Rfc3339)
                    .ok()
                    .map(SystemTime::from)
            }
            None => None,
        };
        blocking(move || {
            let changed = match changed {
                Some(changed) => changed,
                // Without a record the directory's own age counts.
                None => std::fs::symlink_metadata(&archive)?.modified()?,
            };
            if changed.elapsed().is_ok_and(|elapsed| elapsed > age) {
                std::fs::rename(&archive, &expired)?;
            }
            Ok(())
        })
        .await
    }

    fn archive_directory(&self, move_id: &str) -> Result<PathBuf, ProtocolError> {
        Ok(self.move_root()?.join(format!("{ARCHIVE_PREFIX}{move_id}")))
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T, ProtocolError> {
    let failed = |reason: String| {
        runtime_error(
            "move_archive_failed",
            format!("the conversation of a moved session was not carried: {reason}"),
        )
    };
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_joined| failed("the task failed".to_owned()))?
        .map_err(|error| failed(error.kind().to_string()))
}

/// Where each thing a move sent is kept: its place in the runtime's store and
/// its place in the archive.
fn archived_paths(sent: &SentContent, archive: &Path) -> io::Result<Vec<(PathBuf, PathBuf)>> {
    let name = sent
        .conversation
        .file_name()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let mut paths = vec![(sent.conversation.clone(), archive.join(name))];
    if let Some(companions) = &sent.companions {
        paths.push((companions.clone(), archive.join(COMPANIONS)));
    }
    Ok(paths)
}

fn remove_expired(root: &Path) -> io::Result<()> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(EXPIRED_PREFIX)
        {
            std::fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

fn create_private(directory: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)
}

/// Moves `from` to `to`, across file systems too. Nothing at `from` is nothing
/// to move: an earlier attempt took it.
fn carry(from: &Path, to: &Path) -> io::Result<()> {
    if !from.try_exists()? {
        return Ok(());
    }
    if let Some(parent) = to.parent() {
        create_private(parent)?;
    }
    match std::fs::rename(from, to) {
        Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {
            copy_tree(from, to)?;
            rustix::fs::sync();
            if from.is_dir() {
                std::fs::remove_dir_all(from)
            } else {
                std::fs::remove_file(from)
            }
        }
        other => other,
    }
}

/// Copies a file, or a directory of files and directories.
fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    let metadata = std::fs::symlink_metadata(from)?;
    if metadata.is_file() {
        std::fs::copy(from, to).map(drop)
    } else if metadata.is_dir() {
        create_private(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            copy_tree(&entry.path(), &to.join(entry.file_name()))?;
        }
        Ok(())
    } else {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}
