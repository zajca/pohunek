//! What an agent is told when it first starts after a move: that it runs on
//! another host, or that the move did not happen, and what ended with it.
//!
//! The facts stay in the move's directory until the note is written to an
//! agent, so a start that fails or a daemon restart loses none of them. The
//! note is delivered like the crash-recovery note and follows its mode and
//! opt-out. Names of files and background work reach the agent only, never a
//! log.

// Rust guideline compliant 2026-06-26

use std::path::{Path, PathBuf};

use protocol::{BackgroundKind, ProtocolError, SessionId};
use serde::{Deserialize, Serialize};

use crate::checkpoint::LeftBehind;
use crate::store::{MoveRecord, MoveRequester, PostCreate};

use super::move_import::{read_file, write_durable};
use super::SessionRegistry;

/// The facts of a note that is still owed.
const NOTE_FILE: &str = "note.json";
/// The background work the source ended with the agent.
const ENDED_FILE: &str = "ended";
/// How many names of one kind a note lists.
const LISTED: usize = 5;
/// How long one listed name may be.
const NAME_CHARS: usize = 80;
/// How long a path or branch the agent has to use may be: the longest path of
/// the systems a session runs on.
const PATH_CHARS: usize = 4096;

/// A note owed to the agent of a moved session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum MoveNote {
    /// The session runs on the target of its move.
    Arrived {
        /// The source, as this host names it.
        from: String,
        /// Where the worktree was on the source.
        old_worktree: String,
        /// What did not travel.
        left: Left,
        /// Whether the session asked for the move itself.
        asked: bool,
    },
    /// The move stopped the agent and then did not happen.
    Stayed {
        /// The target, as this host names it.
        to: String,
        /// Background work the stop ended.
        ended: Vec<String>,
    },
}

/// What stayed on the source.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Left {
    ignored_count: u64,
    ignored: Vec<String>,
    submodules: Vec<String>,
    lfs: Vec<String>,
    ended: Vec<String>,
    #[serde(default)]
    stashes: u64,
    #[serde(default)]
    branches: Vec<String>,
    #[serde(default)]
    submodule_commits: Vec<String>,
}

impl From<&LeftBehind> for Left {
    fn from(left: &LeftBehind) -> Self {
        Self {
            ignored_count: left.ignored_count,
            ignored: left.ignored.clone(),
            submodules: left.submodules.clone(),
            lfs: left.lfs.clone(),
            ended: left.background.clone(),
            stashes: left.stashes,
            branches: left.branches.clone(),
            submodule_commits: left.submodule_commits.clone(),
        }
    }
}

/// A name as one line of a prompt may hold it.
fn plain(name: &str) -> String {
    one_line(name, NAME_CHARS)
}

/// A path or branch as one line of a prompt may hold it, whole.
fn path(path: &str) -> String {
    one_line(path, PATH_CHARS)
}

/// `text` without control characters, at most `limit` characters long, marked
/// where it is cut.
fn one_line(text: &str, limit: usize) -> String {
    let mut line: String = text
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .take(limit)
        .collect();
    if text.chars().count() > limit {
        line.push_str("...");
    }
    line
}

/// The first of `names` and how many more of `count` there are.
fn listed(names: &[String], count: u64) -> String {
    let shown: Vec<String> = names.iter().take(LISTED).map(|name| plain(name)).collect();
    let more = count.saturating_sub(shown.len() as u64);
    if more == 0 {
        shown.join(", ")
    } else {
        format!("{} and {more} more", shown.join(", "))
    }
}

impl MoveNote {
    /// The note as one line: a runtime without bracketed paste takes no line
    /// break in a prefilled prompt.
    pub(super) fn text(&self, cwd: &str, branch: &str, post_create_ran: bool) -> String {
        match self {
            Self::Arrived {
                from,
                old_worktree,
                left,
                asked,
            } => {
                let mut text = format!(
                    "Pohunek moved this session from host {}. You now run on another machine, \
                     in {} on branch {}; before the move the worktree was {}. Saved tool \
                     outputs and the memory folder still name the old paths.",
                    plain(from),
                    path(cwd),
                    path(branch),
                    path(old_worktree),
                );
                let kinds = [
                    (
                        "Ignored files that stayed there",
                        &left.ignored,
                        left.ignored_count,
                    ),
                    (
                        "Submodules not carried over",
                        &left.submodules,
                        left.submodules.len() as u64,
                    ),
                    (
                        "LFS files not carried over",
                        &left.lfs,
                        left.lfs.len() as u64,
                    ),
                    (
                        "Other branches with unpushed commits that stayed there",
                        &left.branches,
                        left.branches.len() as u64,
                    ),
                    (
                        "Submodules whose local commits stayed there",
                        &left.submodule_commits,
                        left.submodule_commits.len() as u64,
                    ),
                    (
                        "Ended by the move and not started again",
                        &left.ended,
                        left.ended.len() as u64,
                    ),
                ];
                for (what, names, count) in kinds {
                    if count > 0 {
                        text = format!("{text} {what}: {}.", listed(names, count));
                    }
                }
                if left.stashes > 0 {
                    text = format!("{text} {} stashes stayed there.", left.stashes);
                }
                if post_create_ran {
                    text.push_str(" The post-create hooks this host allows for the repository, if it has any, ran \
                         in this worktree.");
                }
                text.push_str(if *asked {
                    " You asked for this move and have arrived: continue if work remains."
                } else {
                    " Tell the user this briefly, then wait for their instruction."
                });
                text
            }
            Self::Stayed { to, ended } => {
                let mut text = format!(
                    "Pohunek did not move this session to {}: it runs here again, and its agent \
                     was restarted.",
                    plain(to)
                );
                if !ended.is_empty() {
                    text = format!(
                        "{text} Ended when it was stopped and not started again: {}.",
                        listed(ended, ended.len() as u64)
                    );
                }
                text.push_str(" Tell the user this briefly, then wait for their instruction.");
                text
            }
        }
    }
}

/// A note that is owed, as the start that delivers it needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OwedNote {
    /// What the agent is told.
    pub(super) text: String,
    /// Removed once the note reached the agent.
    pub(super) file: PathBuf,
}

/// Removes what the move in `directory` staged, keeping a note still owed.
pub(super) fn clear_move_directory(directory: &Path) -> std::io::Result<()> {
    let mut kept = false;
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        if entry.file_name() == NOTE_FILE {
            kept = true;
        } else if entry.file_type()?.is_dir() {
            std::fs::remove_dir_all(entry.path())?;
        } else {
            std::fs::remove_file(entry.path())?;
        }
    }
    if kept {
        Ok(())
    } else {
        std::fs::remove_dir(directory)
    }
}

/// The background work recorded in the move directory `directory`.
pub(super) fn ended_work(directory: &Path) -> Vec<String> {
    read_file(directory, ENDED_FILE)
        .ok()
        .flatten()
        .unwrap_or_default()
}

/// Keeps `note` in the move directory `directory`.
pub(super) fn keep_note(
    directory: &Path,
    note: &MoveNote,
) -> Result<(), crate::checkpoint::ContentError> {
    write_durable(directory, NOTE_FILE, note)
}

fn kind_word(kind: BackgroundKind) -> &'static str {
    match kind {
        BackgroundKind::Subagent => "subagent",
        BackgroundKind::Workflow => "workflow",
        BackgroundKind::Shell => "shell command",
        BackgroundKind::Monitor => "watch",
        BackgroundKind::McpTask => "MCP task",
        BackgroundKind::Teammate => "teammate",
        _ => "background task",
    }
}

impl SessionRegistry {
    /// Records the background work the stop of the move is about to end, which
    /// the session no longer reports once stopped.
    ///
    /// # Errors
    ///
    /// Returns the content refusal in wire form.
    pub(crate) async fn keep_ended_work(
        &self,
        move_id: &str,
        id: &SessionId,
    ) -> Result<(), ProtocolError> {
        let ended: Vec<String> = self
            .inner
            .sessions
            .read()
            .await
            .get(id)
            .and_then(|entry| entry.info.background.as_ref())
            .map(|background| {
                background
                    .items
                    .iter()
                    .map(|item| {
                        let kind = kind_word(item.kind);
                        item.label
                            .as_deref()
                            .map_or_else(|| kind.to_owned(), |label| format!("{kind} `{label}`"))
                    })
                    .map(|line| plain(&line))
                    .take(LISTED * 4)
                    .collect()
            })
            .unwrap_or_default();
        if ended.is_empty() {
            return Ok(());
        }
        let area = self.move_area(move_id)?;
        write_durable(&area, ENDED_FILE, &ended)
            .map_err(|error| super::move_stream::content_error(&error))
    }

    /// The note the latest move of `id` still owes its agent.
    pub(super) async fn owed_move_note(&self, id: &SessionId, cwd: &Path) -> Option<OwedNote> {
        let root = self.move_root().ok()?;
        let moves = self.load_moves().await.ok()?;
        let latest: &MoveRecord = moves
            .iter()
            .filter(|record| record.session_id == id.0)
            .max_by_key(|record| record.created_at.as_str())?;
        let directory = root.join(&latest.move_id);
        let note: MoveNote = read_file(&directory, NOTE_FILE).ok().flatten()?;
        let post_create_ran = latest.post_create == Some(PostCreate::Done);
        let owned = id.0.clone();
        let branch = self
            .with_store(move |store| store.find_worktree_for_session(&owned))
            .await
            .ok()
            .flatten()
            .map_or_else(|| "(none)".to_owned(), |binding| binding.branch);
        Some(OwedNote {
            text: note.text(&cwd.display().to_string(), &branch, post_create_ran),
            file: directory.join(NOTE_FILE),
        })
    }

    /// Records that the agent of a rolled back move has to hear of it. Kept
    /// before the agent is resumed.
    pub(super) fn keep_stayed_note(&self, record: &MoveRecord) {
        let Ok(area) = self.move_area(&record.move_id) else {
            return;
        };
        let note = MoveNote::Stayed {
            to: record.peer.label.clone(),
            ended: ended_work(&area),
        };
        if let Err(error) = keep_note(&area, &note) {
            tracing::warn!(error = %error, "the note of a rolled back move was not kept");
        }
    }

    /// The directory of `move_id`, made when absent.
    fn move_area(&self, move_id: &str) -> Result<PathBuf, ProtocolError> {
        let root = self.move_root()?;
        crate::checkpoint::Staging::open(&root, self.inner.config.move_limits)
            .and_then(|staging| staging.area(move_id))
            .map(|area| area.path().to_path_buf())
            .map_err(|error| super::move_stream::content_error(&error))
    }
}

/// Whether the move `record` was asked by its own session.
pub(super) fn asked_by_session(record: &MoveRecord) -> bool {
    record.requested_by == MoveRequester::Session
}
